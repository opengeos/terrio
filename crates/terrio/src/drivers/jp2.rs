// SPDX-FileCopyrightText: Copyright (c) 2005, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2010-2015, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2015, European Union Satellite Centre
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     gcore/gdaljp2metadata.cpp

//! JPEG 2000 (`.jp2`, `.j2k`), coded with `openjp2`, a pure-Rust port of OpenJPEG (the codec
//! behind GDAL's JP2OpenJPEG driver), so decoded pixels match GDAL's, signed samples included, in
//! native and WebAssembly builds alike.
//!
//! Files are read in place by window and resolution level, as GDAL's driver reads them: the
//! resolution levels are the overviews (each halving the size, down to about 128 pixels), and a
//! window decodes only the tiles, precincts and code blocks it covers, the tiles in parallel
//! (OpenJPEG's decode area and reduce factor), from local files, HTTP range requests or bytes.
//!
//! Georeferencing is read from the GeoJP2 box (a small GeoTIFF) or, failing that, from the GML
//! (GMLJP2) box, as GDAL reads them; it is written as a GeoJP2 box. A 1-bit alpha channel of 8-bit
//! colours is promoted to 0 and 255, as GDAL does. Nodata goes to a `.aux.xml` sidecar, where GDAL
//! keeps it for JPEG 2000. Output defaults to lossless (reversible 5/3). QUALITY percentages
//! select increasing rate-limited layers; REVERSIBLE selects the 5/3 or irreversible 9/7 filter.
//! With no options, output retains Terrio's lossless default. The options otherwise follow GDAL 3.13.3.
//!
//! The port is also built as a C library, whose C allocator calls `wasm32-unknown-unknown` has no
//! libc to answer: terrio defines them there (`wasm_libc`). The port releases null pointers with
//! Rust's allocator too, which [`crate::NullSafeAllocator`] tolerates.

use super::common;
use crate::formats::RasterDriver;
use crate::{Error, RasterDataset, Result};
use codec::{Component, encode};
use std::path::Path;
use wbraster::raster::RasterData;
use wbraster::{CrsInfo, DataType, Raster};

/// The UUID of the GeoJP2 box.
const GEOJP2_UUID: [u8; 16] = [0xb1, 0x4b, 0xf8, 0xbd, 0x08, 0x3d, 0x4b, 0x43, 0xa5, 0xae, 0x8c, 0xd7, 0xd5, 0xa6, 0xce, 0x03];

/// GDAL 3.13.3 QUALITY percentages map to OpenJPEG's compression ratios, not PSNR.
#[derive(Debug)]
struct EncodingOptions {
    qualities: Vec<f64>,
    reversible: bool,
}

impl EncodingOptions {
    fn from_creation_options(options: &[(String, String)]) -> Result<Self> {
        let get = |key: &str| options.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
        let reversible = get("REVERSIBLE")
            .map(|value| {
                if ["YES", "TRUE", "ON", "1"].iter().any(|v| value.eq_ignore_ascii_case(v)) {
                    Ok(true)
                } else if ["NO", "FALSE", "OFF", "0"].iter().any(|v| value.eq_ignore_ascii_case(v)) {
                    Ok(false)
                } else {
                    Err(Error::InvalidArgument(format!("REVERSIBLE={value} is not a legal value.")))
                }
            })
            .transpose()?;
        let qualities = match get("QUALITY") {
            Some(value) => {
                let values: Vec<f64> = value.split(',').map(|v| v.trim().parse::<f64>().unwrap_or(f64::NAN)).collect();
                if values.len() > 100
                    || values.iter().any(|v| !v.is_finite() || *v <= 0.0 || *v > 100.0)
                    || values.windows(2).any(|p| p[0] >= p[1])
                {
                    return Err(Error::InvalidArgument(format!(
                        "QUALITY={value} must contain 1 to 100 strictly increasing percentages greater than 0 and at most 100."
                    )));
                }
                // OpenJPEG multiplies the f32 rate by 8 before computing the byte budget.
                // Reject overflow there as well: infinity would turn the budget into zero.
                if values.iter().any(|quality| !((100.0 / quality) as f32 * 8.0).is_finite()) {
                    return Err(Error::InvalidArgument(format!("QUALITY={value} is too small for the JPEG 2000 codec's rate arithmetic.")));
                }
                values
            }
            None => vec![if reversible == Some(false) { 25.0 } else { 100.0 }],
        };
        let reversible = reversible.unwrap_or(qualities.last() == Some(&100.0));
        Ok(Self { qualities, reversible })
    }

    fn lossless(&self) -> bool {
        self.reversible && self.qualities.last() == Some(&100.0)
    }
}

/// The codec: OpenJPEG's Rust port, driven through its C-style API over in-memory streams.
mod codec {
    use crate::{Error, Result};
    use core::ffi::c_void;
    use openjp2::openjpeg::*;
    use wbraster::raster::RasterData;

    unsafe extern "C" {
        /// C's allocator, which OpenJPEG's port releases its parameters' strings with (terrio
        /// supplies it in WebAssembly).
        fn malloc(size: usize) -> *mut c_void;
    }

    /// An in-memory buffer that OpenJPEG streams write to.
    struct Buffer {
        data: Vec<u8>,
        pos: usize,
    }

    /// A seekable byte stream OpenJPEG streams read from: a file, a remote file read by range
    /// requests, or bytes in memory.
    pub(crate) trait ReadSeek: std::io::Read + std::io::Seek + Send + Sync {}
    impl<T: std::io::Read + std::io::Seek + Send + Sync> ReadSeek for T {}

    /// What OpenJPEG streams read from.
    struct Source<'a> {
        r: &'a mut dyn ReadSeek,
        /// The first read error, reported once OpenJPEG is done (it takes errors for the end of
        /// a truncated stream, and decodes what it read).
        error: Option<std::io::Error>,
    }

    unsafe extern "C" fn read_fn(dst: *mut c_void, n: usize, user: *mut c_void) -> usize {
        // SAFETY: `user` is the `Source` registered with the stream, alive while the stream is.
        let s = unsafe { &mut *(user as *mut Source) };
        if dst.is_null() {
            return usize::MAX;
        }
        // SAFETY: OpenJPEG passes a buffer of at least `n` bytes.
        let buf = unsafe { std::slice::from_raw_parts_mut(dst as *mut u8, n) };
        let mut k = 0;
        while k < n {
            match s.r.read(&mut buf[k..]) {
                Ok(0) => break,
                Ok(m) => k += m,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    s.error.get_or_insert(e);
                    break;
                }
            }
        }
        if k == 0 { usize::MAX } else { k } // `usize::MAX`: end of stream
    }

    unsafe extern "C" fn read_skip_fn(n: i64, user: *mut c_void) -> i64 {
        // SAFETY: as in `read_fn`.
        let s = unsafe { &mut *(user as *mut Source) };
        match s.r.seek(std::io::SeekFrom::Current(n)) {
            Ok(_) => n,
            Err(e) => {
                s.error.get_or_insert(e);
                -1
            }
        }
    }

    unsafe extern "C" fn read_seek_fn(n: i64, user: *mut c_void) -> i32 {
        // SAFETY: as in `read_fn`.
        let s = unsafe { &mut *(user as *mut Source) };
        match s.r.seek(std::io::SeekFrom::Start(n.max(0) as u64)) {
            Ok(_) => 1,
            Err(e) => {
                s.error.get_or_insert(e);
                0
            }
        }
    }

    unsafe extern "C" fn write_fn(src: *mut c_void, n: usize, user: *mut c_void) -> usize {
        // SAFETY: `user` is the `Buffer` registered with the stream, alive while the stream is;
        // `src` holds `n` bytes.
        let b = unsafe { &mut *(user as *mut Buffer) };
        let bytes = unsafe { std::slice::from_raw_parts(src as *const u8, n) };
        let end = b.pos + n;
        if b.data.len() < end {
            b.data.resize(end, 0);
        }
        b.data[b.pos..end].copy_from_slice(bytes);
        b.pos = end;
        n
    }

    unsafe extern "C" fn skip_fn(n: i64, user: *mut c_void) -> i64 {
        // SAFETY: as in `write_fn`.
        let b = unsafe { &mut *(user as *mut Buffer) };
        let new = (b.pos as i64 + n).max(0) as usize;
        b.pos = new;
        n
    }

    unsafe extern "C" fn seek_fn(n: i64, user: *mut c_void) -> i32 {
        // SAFETY: as in `write_fn`.
        let b = unsafe { &mut *(user as *mut Buffer) };
        b.pos = n.max(0) as usize;
        1
    }

    /// One component to encode.
    pub(super) struct Component {
        pub precision: u32,
        pub signed: bool,
        pub data: Vec<i32>,
    }

    /// Copies the components into one buffer, band after band, of the type their precision and
    /// signedness need.
    fn collect(comps: &[&[i32]], precision: u32, signed: bool) -> Result<RasterData> {
        fn gather<T>(comps: &[&[i32]], f: impl Fn(i32) -> T) -> Result<Vec<T>> {
            let mut out = Vec::new();
            crate::dataset::fallible::reserve(&mut out, comps.iter().map(|c| c.len()).sum(), "a JPEG 2000 image")?;
            for c in comps {
                out.extend(c.iter().map(|&v| f(v)));
            }
            Ok(out)
        }
        Ok(match (precision, signed) {
            (0..=8, false) => RasterData::U8(gather(comps, |v| v as u8)?),
            (0..=8, true) => RasterData::I8(gather(comps, |v| v as i8)?),
            (9..=16, false) => RasterData::U16(gather(comps, |v| v as u16)?),
            (9..=16, true) => RasterData::I16(gather(comps, |v| v as i16)?),
            (_, false) => RasterData::U32(gather(comps, |v| v as u32)?),
            (_, true) => RasterData::I32(gather(comps, |v| v)?),
        })
    }

    /// What a codestream's main header tells: the image area on the reference grid, the
    /// components, the tiling and the number of resolution levels.
    #[derive(Debug, Clone)]
    pub(super) struct Header {
        /// The image area `(x0, y0, x1, y1)` on the reference grid.
        pub area: [u32; 4],
        /// The precision (bits) of each component.
        pub precisions: Vec<u32>,
        /// Whether the samples are signed.
        pub signed: bool,
        /// Whether a component is subsampled.
        pub subsampled: bool,
        /// The tile size.
        pub tile: (u32, u32),
        /// The origin of the tile grid on the reference grid.
        pub tile_origin: (u32, u32),
        /// The number of tiles `(tw, th)` across the image.
        pub tiles: (u32, u32),
        /// The number of resolution levels of the first component (of the default tile).
        pub resolutions: u32,
    }

    /// Opens a codec over a stream positioned at the file's start and reads the main header,
    /// then runs `f` with the codec, stream and image, and releases them.
    ///
    /// # Safety
    /// `f` must not keep the pointers it is given.
    unsafe fn with_codec<T>(
        r: &mut dyn ReadSeek,
        len: u64,
        j2k: bool,
        preserve_band_order: bool,
        f: impl FnOnce(*mut opj_codec_t, *mut opj_stream_t, *mut opj_image_t) -> Result<T>,
    ) -> Result<T> {
        r.seek(std::io::SeekFrom::Start(0))?;
        let format = if j2k { OPJ_CODEC_J2K } else { OPJ_CODEC_JP2 };
        let mut source = Source { r, error: None };
        // SAFETY: the stream, codec and image are created, used and destroyed here; the source
        // outlives the stream.
        unsafe {
            // A small buffer: a window's decoding reads the header of every tile part before
            // its own (skipping their data), and remote files fetch what the buffer asks for.
            let stream = opj_stream_create(16 * 1024, 1);
            if stream.is_null() {
                return Err(Error::InvalidData("cannot create the JPEG 2000 stream".into()));
            }
            opj_stream_set_read_function(stream, Some(read_fn));
            opj_stream_set_skip_function(stream, Some(read_skip_fn));
            opj_stream_set_seek_function(stream, Some(read_seek_fn));
            opj_stream_set_user_data_length(stream, len);
            opj_stream_set_user_data(stream, &mut source as *mut Source as *mut c_void, None);
            let codec = opj_create_decompress(format);
            let mut params = opj_dparameters_t::default();
            if preserve_band_order {
                // GDAL 3.13.3 reads component samples without applying channel-definition
                // permutations. Metadata describes the stored band order separately.
                params.flags |= OPJ_DPARAMETERS_IGNORE_PCLR_CMAP_CDEF_FLAG;
            }
            let mut image: *mut opj_image_t = std::ptr::null_mut();
            let ok = !codec.is_null() && opj_setup_decoder(codec, &mut params) != 0 && opj_read_header(stream, codec, &mut image) != 0;
            let result = if ok && !image.is_null() {
                f(codec, stream, image)
            } else {
                Err(Error::InvalidData("cannot read the JPEG 2000 codestream header".into()))
            };
            if !image.is_null() {
                opj_image_destroy(image);
            }
            if !codec.is_null() {
                opj_destroy_codec(codec);
            }
            opj_stream_destroy(stream);
            match source.error.take() {
                Some(e) => Err(e.into()),
                None => result,
            }
        }
    }

    /// Reads the main header of a JP2 file or a J2K codestream (`j2k`).
    pub(super) fn read_header(r: &mut dyn ReadSeek, len: u64, j2k: bool, preserve_band_order: bool) -> Result<Header> {
        // SAFETY: the pointers are those `with_codec` passes, valid during the call.
        unsafe {
            with_codec(r, len, j2k, preserve_band_order, |codec, _, image| {
                let img = &*image;
                if img.comps.is_null() || img.numcomps == 0 {
                    return Err(Error::InvalidData("JPEG 2000 image without components".into()));
                }
                let comps = std::slice::from_raw_parts(img.comps, img.numcomps as usize);
                let mut info = opj_get_cstr_info(codec);
                let (tile, tile_origin, tiles, resolutions) = if info.is_null() {
                    ((img.x1 - img.x0, img.y1 - img.y0), (img.x0, img.y0), (1, 1), 1)
                } else {
                    let i = &*info;
                    let tccp = i.m_default_tile_info.tccp_info;
                    let res = if tccp.is_null() { 1 } else { (*tccp).numresolutions };
                    let out = ((i.tdx, i.tdy), (i.tx0, i.ty0), (i.tw, i.th), res);
                    opj_destroy_cstr_info(&mut info);
                    out
                };
                Ok(Header {
                    area: [img.x0, img.y0, img.x1, img.y1],
                    precisions: comps.iter().map(|c| c.prec).collect(),
                    signed: comps[0].sgnd != 0,
                    subsampled: comps.iter().any(|c| c.dx != 1 || c.dy != 1),
                    tile,
                    tile_origin,
                    tiles,
                    resolutions,
                })
            })
        }
    }

    /// Decodes an area of an image from a stream, at a resolution level: `area` is `(x0, y0, x1,
    /// y1)` on the reference grid (the full-resolution image, offset by the image origin), `None`
    /// for the whole image; `reduce` the number of resolution levels dropped (each halving the
    /// size). Only the tiles, precincts and code blocks the area needs are decoded.
    pub(super) fn decode_area(
        r: &mut dyn ReadSeek,
        len: u64,
        j2k: bool,
        area: Option<[u32; 4]>,
        reduce: u32,
        alpha: Option<usize>,
        preserve_band_order: bool,
    ) -> Result<(usize, usize, RasterData)> {
        // SAFETY: the pointers are those `with_codec` passes, valid during the call.
        unsafe {
            with_codec(r, len, j2k, preserve_band_order, |codec, stream, image| {
                if reduce > 0 && opj_set_decoded_resolution_factor(codec, reduce) == 0 {
                    return Err(Error::InvalidData(format!("cannot decode JPEG 2000 resolution level {reduce}")));
                }
                if let Some([x0, y0, x1, y1]) = area {
                    // The decode area is on the reference grid; the image's components must
                    // know the resolution factor first (as GDAL sets them).
                    let img = &mut *image;
                    if img.comps.is_null() || img.numcomps == 0 {
                        return Err(Error::InvalidData("JPEG 2000 image without components".into()));
                    }
                    for c in std::slice::from_raw_parts_mut(img.comps, img.numcomps as usize) {
                        c.factor = reduce;
                    }
                    if opj_set_decode_area(codec, image, x0 as i32, y0 as i32, x1 as i32, y1 as i32) == 0 {
                        return Err(Error::InvalidArgument("invalid JPEG 2000 decode area".into()));
                    }
                }
                if opj_decode(codec, stream, image) == 0 || opj_end_decompress(codec, stream) == 0 {
                    return Err(Error::InvalidData("cannot decode the JPEG 2000 codestream".into()));
                }
                let img = &*image;
                if img.comps.is_null() || img.numcomps == 0 {
                    return Err(Error::InvalidData("JPEG 2000 image without components".into()));
                }
                let comps = std::slice::from_raw_parts(img.comps, img.numcomps as usize);
                let (w, h) = (comps[0].w as usize, comps[0].h as usize);
                let plane_len = w.checked_mul(h).ok_or_else(|| Error::InvalidData("JPEG 2000 component dimensions overflow".into()))?;
                if comps.iter().any(|c| c.w as usize != w || c.h as usize != h || c.data.is_null()) {
                    return Err(Error::Unsupported("JPEG 2000 components with different sizes are not supported".into()));
                }
                let mut planes: Vec<&[i32]> = comps.iter().map(|c| std::slice::from_raw_parts(c.data, plane_len)).collect();
                let mut precisions: Vec<u32> = comps.iter().map(|c| c.prec).collect();
                let promoted: Vec<i32>;
                if let Some(a) = alpha.filter(|&a| a < comps.len()) {
                    let colour = if a == 0 && comps.len() > 1 { 1 } else { 0 };
                    if precisions[a] == 1 && precisions[colour] == 8 {
                        promoted = planes[a].iter().map(|v| v * 255).collect();
                        planes[a] = &promoted;
                        precisions[a] = 8;
                    }
                }
                let precision = precisions.iter().copied().max().unwrap_or(8);
                let signed = comps[0].sgnd != 0;
                Ok((w, h, collect(&planes, precision, signed)?))
            })
        }
    }

    /// The data type `collect` gives components of these precisions, the alpha one promoted as
    /// `decode_area` promotes it.
    pub(super) fn data_type(precisions: &[u32], signed: bool, alpha: Option<usize>) -> wbraster::DataType {
        let mut p = precisions.to_vec();
        if let Some(a) = alpha.filter(|&a| a < p.len()) {
            let colour = if a == 0 && p.len() > 1 { 1 } else { 0 };
            if p[a] == 1 && p[colour] == 8 {
                p[a] = 8;
            }
        }
        match (p.iter().copied().max().unwrap_or(8), signed) {
            (0..=8, false) => wbraster::DataType::U8,
            (0..=8, true) => wbraster::DataType::I8,
            (9..=16, false) => wbraster::DataType::U16,
            (9..=16, true) => wbraster::DataType::I16,
            (_, false) => wbraster::DataType::U32,
            (_, true) => wbraster::DataType::I32,
        }
    }

    /// Encodes components as a J2K codestream with explicit wavelet and quality layers.
    pub(super) fn encode(w: usize, h: usize, comps: &[Component], rgb: bool, options: &super::EncodingOptions) -> Result<Vec<u8>> {
        let tile = (w > 1024 || h > 1024).then_some((1024, 1024));
        encode_with_tiling(w, h, comps, rgb, options, tile, None)
    }

    pub(super) fn encode_with_tiling(
        w: usize,
        h: usize,
        comps: &[Component],
        rgb: bool,
        options: &super::EncodingOptions,
        tile: Option<(i32, i32)>,
        tp_flag: Option<u8>,
    ) -> Result<Vec<u8>> {
        let mut parms: Vec<openjp2::opj_image_comptparm> = comps
            .iter()
            .map(|c| openjp2::opj_image_comptparm {
                dx: 1,
                dy: 1,
                w: w as u32,
                h: h as u32,
                x0: 0,
                y0: 0,
                prec: c.precision,
                bpp: c.precision,
                sgnd: c.signed as u32,
            })
            .collect();
        let color = if comps.len() == 3 || comps.len() == 4 { OPJ_CLRSPC_SRGB } else { OPJ_CLRSPC_GRAY };
        let buffer = Box::into_raw(Box::new(Buffer { data: Vec::new(), pos: 0 }));
        // SAFETY: as in `decode`.
        unsafe {
            let image = opj_image_create(parms.len() as u32, parms.as_mut_ptr(), color);
            if image.is_null() {
                drop(Box::from_raw(buffer));
                return Err(Error::InvalidData("cannot create the JPEG 2000 image".into()));
            }
            let img = &mut *image;
            img.x0 = 0;
            img.y0 = 0;
            img.x1 = w as u32;
            img.y1 = h as u32;
            for (dst, src) in std::slice::from_raw_parts_mut(img.comps, img.numcomps as usize).iter_mut().zip(comps) {
                std::slice::from_raw_parts_mut(dst.data, w * h).copy_from_slice(&src.data);
            }
            let mut params = opj_cparameters_t::default();
            opj_set_default_encoder_parameters(&mut params);
            params.tcp_numlayers = options.qualities.len() as i32;
            for (rate, quality) in params.tcp_rates.iter_mut().zip(&options.qualities) {
                *rate = if *quality == 100.0 { 0.0 } else { (100.0 / quality) as f32 };
            }
            params.cp_disto_alloc = 1;
            params.irreversible = i32::from(!options.reversible);
            // GDAL's comment. The parameters own it and release it with C's `free`. (Without one,
            // the port makes its own with Rust's allocator and releases it with C's, which traps
            // in WebAssembly.)
            let settings = if options.lossless() { "LOSSLESS" } else { "LOSSY" };
            let comment = format!("Created by OpenJPEG version {OPJ_VERSION}. {settings} settings used\0");
            let copy = malloc(comment.len()) as *mut u8;
            if !copy.is_null() {
                std::ptr::copy_nonoverlapping(comment.as_ptr(), copy, comment.len());
                params.cp_comment = copy as *mut core::ffi::c_char;
            }
            // As many resolution levels as the image allows, up to OpenJPEG's default of 6.
            let mut levels = 6;
            while levels > 1 && (w.min(h) >> (levels - 1)) == 0 {
                levels -= 1;
            }
            params.numresolution = levels;
            params.tcp_mct = (rgb && comps.len() >= 3 && comps[..3].iter().all(|c| c.precision == comps[0].precision)) as core::ffi::c_char;
            if let Some((tdx, tdy)) = tile {
                params.tile_size_on = 1;
                params.cp_tdx = tdx;
                params.cp_tdy = tdy;
            }
            if let Some(flag) = tp_flag {
                params.tp_on = 1;
                params.tp_flag = flag as core::ffi::c_char;
                if flag == b'R' {
                    params.prog_order = OPJ_RLCP;
                }
            }
            let codec = opj_create_compress(OPJ_CODEC_J2K);
            let stream = opj_stream_default_create(0);
            let ok = if !stream.is_null() {
                opj_stream_set_write_function(stream, Some(write_fn));
                opj_stream_set_skip_function(stream, Some(skip_fn));
                opj_stream_set_seek_function(stream, Some(seek_fn));
                opj_stream_set_user_data(stream, buffer as *mut c_void, None);
                !codec.is_null()
                    && opj_setup_encoder(codec, &mut params, image) != 0
                    && opj_start_compress(codec, image, stream) != 0
                    && opj_encode(codec, stream) != 0
                    && opj_end_compress(codec, stream) != 0
            } else {
                false
            };
            if !codec.is_null() {
                opj_destroy_codec(codec);
            }
            if !stream.is_null() {
                opj_stream_destroy(stream);
            }
            opj_image_destroy(image);
            let data = Box::from_raw(buffer).data;
            if ok { Ok(data) } else { Err(Error::InvalidData("JPEG 2000 encoding failed".into())) }
        }
    }
}

/// The C library functions OpenJPEG's port calls that `wasm32-unknown-unknown` has no libc to
/// supply: the allocator (`malloc`, `calloc`, `realloc`, `free`), served by Rust's allocator with
/// each block led by a header holding its size, and `strcpy`. (The compiler's builtins supply
/// `memcpy`, `memset` and the maths functions.)
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod wasm_libc {
    use core::ffi::c_void;
    use std::alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc as re_alloc};

    /// The header size and the alignment of every block, as C's `max_align_t`.
    const HEADER: usize = 16;

    fn layout(size: usize) -> Option<Layout> {
        Layout::from_size_align(size.checked_add(HEADER)?, HEADER).ok()
    }

    /// Records the size in the header of a fresh block and returns the caller's pointer.
    ///
    /// # Safety
    /// `base` is null or a block of at least `HEADER + size` bytes.
    unsafe fn finish(base: *mut u8, size: usize) -> *mut c_void {
        if base.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: the block starts with `HEADER` bytes, aligned for a `usize`.
        unsafe {
            (base as *mut usize).write(size);
            base.add(HEADER) as *mut c_void
        }
    }

    /// The block start and size of a pointer returned by `malloc`.
    ///
    /// # Safety
    /// `ptr` came from this allocator and was not freed.
    unsafe fn block(ptr: *mut c_void) -> (*mut u8, usize) {
        // SAFETY: as documented.
        unsafe {
            let base = (ptr as *mut u8).sub(HEADER);
            (base, (base as *const usize).read())
        }
    }

    #[unsafe(no_mangle)]
    extern "C" fn malloc(size: usize) -> *mut c_void {
        // SAFETY: the layout is not zero-sized, and the block holds the header and `size` bytes.
        layout(size).map_or(std::ptr::null_mut(), |l| unsafe { finish(alloc(l), size) })
    }

    #[unsafe(no_mangle)]
    extern "C" fn calloc(n: usize, size: usize) -> *mut c_void {
        let Some(total) = n.checked_mul(size) else { return std::ptr::null_mut() };
        // SAFETY: as in `malloc`.
        layout(total).map_or(std::ptr::null_mut(), |l| unsafe { finish(alloc_zeroed(l), total) })
    }

    /// # Safety
    /// `ptr` is null or came from this allocator and was not freed.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
        if ptr.is_null() {
            return malloc(size);
        }
        let Some(new) = layout(size) else { return std::ptr::null_mut() };
        // SAFETY: `ptr` is a live block of this allocator, with its layout rebuilt from the header.
        unsafe {
            let (base, old) = block(ptr);
            let Some(l) = layout(old) else { return std::ptr::null_mut() };
            finish(re_alloc(base, l, new.size()), size)
        }
    }

    /// # Safety
    /// `ptr` is null or came from this allocator and was not freed.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn free(ptr: *mut c_void) {
        if ptr.is_null() {
            return;
        }
        // SAFETY: as in `realloc`.
        unsafe {
            let (base, size) = block(ptr);
            if let Some(l) = layout(size) {
                dealloc(base, l);
            }
        }
    }

    /// # Safety
    /// `src` is a NUL-terminated string and `dst` holds at least as many bytes.
    #[unsafe(no_mangle)]
    unsafe extern "C" fn strcpy(dst: *mut core::ffi::c_char, src: *const core::ffi::c_char) -> *mut core::ffi::c_char {
        // SAFETY: as documented.
        unsafe {
            let n = core::ffi::CStr::from_ptr(src).to_bytes_with_nul().len();
            std::ptr::copy_nonoverlapping(src, dst, n);
        }
        dst
    }
}

/// The top-level boxes of a JP2 file: `(type, payload)`.
fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let len = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
        let typ = [b[i + 4], b[i + 5], b[i + 6], b[i + 7]];
        let (header, total) = match len {
            0 => (8, b.len() - i),
            1 if i + 16 <= b.len() => (16, u64::from_be_bytes(b[i + 8..i + 16].try_into().unwrap_or_default()) as usize),
            _ => (8, len),
        };
        if total < header || i.checked_add(total).is_none_or(|end| end > b.len()) {
            break;
        }
        out.push((typ, &b[i + header..i + total]));
        i += total;
    }
    out
}

/// The index of the alpha component, from the channel definition box (`jp2h/cdef`).
fn alpha_channel(b: &[u8]) -> Option<usize> {
    let header = boxes(b).into_iter().find(|(t, _)| t == b"jp2h")?.1;
    let cdef = boxes(header).into_iter().find(|(t, _)| t == b"cdef")?.1;
    let n = u16::from_be_bytes([*cdef.first()?, *cdef.get(1)?]) as usize;
    (0..n).find_map(|i| {
        let e = cdef.get(2 + i * 6..2 + i * 6 + 6)?;
        (u16::from_be_bytes([e[2], e[3]]) == 1).then_some(u16::from_be_bytes([e[0], e[1]]) as usize)
    })
}

/// The geotransform and CRS from the GeoJP2 box, or the GMLJP2 box.
fn georeferencing(b: &[u8]) -> (Option<[f64; 6]>, Option<CrsInfo>) {
    let top = boxes(b);
    if let Some((_, payload)) = top.iter().find(|(t, p)| t == b"uuid" && p.starts_with(&GEOJP2_UUID))
        && let Some(tags) = crate::geotiff::read_geo_tags_from(std::io::Cursor::new(&payload[16..]))
    {
        let crs = tags.crs_info();
        let crs = (crs.epsg.is_some() || crs.wkt.is_some() || crs.proj4.is_some()).then_some(crs);
        let gt = tags
            .geo_transform
            .map(|gt| if tags.pixel_is_point { [gt[0] - gt[1] / 2.0, gt[1], gt[2], gt[3] - gt[5] / 2.0, gt[4], gt[5]] } else { gt });
        if gt.is_some() || crs.is_some() {
            return (gt, crs);
        }
    }
    // GMLJP2: the XML inside the association boxes.
    let xml = top
        .iter()
        .filter(|(t, _)| t == b"asoc")
        .flat_map(|(_, p)| p.windows(5).position(|w| w == b"<?xml" || w == b"<gml:").map(|i| String::from_utf8_lossy(&p[i..]).into_owned()))
        .find(|x| x.contains("RectifiedGrid"));
    xml.map(|x| gml_georeferencing(&x)).unwrap_or((None, None))
}

/// Parses a GMLJP2 `RectifiedGrid` as GDAL does (`GDALJP2Metadata::ParseGMLCoverageDesc`): the
/// origin (a pixel centre) and offset vectors, the axes swapped when the CRS is named by URN or
/// URL and EPSG orders it latitude or northing first, unless the grid names its axes east and
/// north. Rotated grids give no geotransform.
fn gml_georeferencing(xml: &str) -> (Option<[f64; 6]>, Option<CrsInfo>) {
    let grid = &xml[xml.find("RectifiedGrid").unwrap_or(0)..];
    let attr = |s: &str| s.split("srsName=\"").nth(1).and_then(|s| s.split('"').next()).map(str::to_string);
    // The origin point's CRS, or the first one named.
    let origin_xml = grid.find("<gml:origin").map(|i| &grid[i..]).unwrap_or(grid);
    let srs = origin_xml.find("</gml:origin>").and_then(|end| attr(&origin_xml[..end])).or_else(|| attr(grid)).or_else(|| attr(xml));
    let epsg = srs.as_deref().and_then(|s| s.rsplit([':', '/']).next()).and_then(|c| c.parse::<u32>().ok());
    let numbers = |tag: &str| -> Vec<Vec<f64>> {
        grid.split(&format!("<gml:{tag}"))
            .skip(1)
            .filter_map(|s| s.split_once('>').map(|(_, rest)| rest.split('<').next().unwrap_or_default()))
            .map(|t| t.split([' ', ',', '\n', '\t']).filter_map(|v| v.trim().parse().ok()).collect())
            .collect()
    };
    let crs = epsg.map(crate::crs::epsg_crs_info);
    let origin = numbers("pos").into_iter().next().or_else(|| numbers("coordinates").into_iter().next());
    let vectors = numbers("offsetVector");
    let (Some(o), [v1, v2, ..]) = (origin, vectors.as_slice()) else {
        return (None, crs);
    };
    if o.len() < 2 || v1.len() < 2 || v2.len() < 2 {
        return (None, crs);
    }
    // GDAL's arithmetic, in its order.
    let mut gt = [o[0], v1[0], v2[0], o[1], v1[1], v2[1]];
    gt[0] -= gt[1] * 0.5;
    gt[0] -= gt[2] * 0.5;
    gt[3] -= gt[4] * 0.5;
    gt[3] -= gt[5] * 0.5;
    let by_urn = srs.as_deref().is_some_and(|s| {
        let lower = s.to_ascii_lowercase();
        (lower.starts_with("urn:") && lower.contains(":def:")) || lower.starts_with("http://www.opengis.net/def/crs/")
    });
    let axis_names: Vec<String> = element_texts(grid, "axisName");
    let east_north = axis_names.len() >= 2
        && ["EAST", "LONG"].iter().any(|p| axis_names[0].to_ascii_uppercase().starts_with(p))
        && ["NORTH", "LAT"].iter().any(|p| axis_names[1].to_ascii_uppercase().starts_with(p));
    if by_urn && epsg.is_some_and(northing_first) && !east_north {
        gt.swap(0, 3);
        if xml.contains("GDAL_JP2K_ALT_OFFSETVECTOR_ORDER=TRUE") {
            gt.swap(1, 5);
            gt.swap(2, 4);
        } else {
            gt.swap(1, 4);
            gt.swap(2, 5);
        }
    }
    if gt[2] != 0.0 || gt[4] != 0.0 {
        return (None, crs);
    }
    (Some(gt), crs)
}

/// The text of each `<gml:{tag}>` element.
fn element_texts(xml: &str, tag: &str) -> Vec<String> {
    xml.split(&format!("<gml:{tag}"))
        .skip(1)
        .filter_map(|s| s.split_once('>').map(|(_, rest)| rest.split('<').next().unwrap_or_default().trim().to_string()))
        .collect()
}

/// Whether EPSG orders the axes of a CRS latitude or northing first (GDAL's
/// `EPSGTreatsAsLatLong` and `EPSGTreatsAsNorthingEasting`): its first axis points north or south.
fn northing_first(code: u32) -> bool {
    let Some(wkt) = crate::crs::epsg_wkt(code) else { return false };
    // The CRS's own axes are the last two.
    let axes: Vec<&str> = wkt.match_indices("AXIS[").map(|(i, _)| &wkt[i..]).collect();
    let [.., first, _] = axes.as_slice() else { return false };
    let direction = first.split(']').next().and_then(|a| a.rsplit(',').next()).unwrap_or_default().trim().to_ascii_uppercase();
    direction == "NORTH" || direction == "SOUTH"
}

/// Whether the bytes start as a JP2 file or a J2K codestream does.
pub(crate) fn is_jpeg2000(b: &[u8]) -> bool {
    b.starts_with(&[0, 0, 0, 0x0c, b'j', b'P', b' ', b' ', 0x0d, 0x0a, 0x87, 0x0a]) || b.starts_with(openjp2::J2K_CODESTREAM_MAGIC)
}

/// Boxes before `jp2c` and the `(start, end)` byte span of the `jp2c` payload.
struct HeaderBoxes {
    bytes: Vec<u8>,
    codestream_span: Option<(u64, u64)>,
}

/// Reads the boxes of a JP2 file before its codestream (`jp2c`), as a buffer of boxes that
/// [`boxes`] parses, together with the `(start, end)` byte range of the `jp2c` payload, without
/// reading the codestream.
fn header_boxes(r: &mut dyn codec::ReadSeek, len: u64) -> Result<HeaderBoxes> {
    use std::io::SeekFrom;
    let mut pos = 0u64;
    let mut out = Vec::new();
    let mut jp2c = None;
    while pos + 8 <= len {
        r.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        r.read_exact(&mut h[..8])?;
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let (header, total) = match size {
            0 => (8, len - pos),
            1 if pos + 16 <= len => {
                r.read_exact(&mut h[8..16])?;
                (16, u64::from_be_bytes(h[8..16].try_into().unwrap_or_default()))
            }
            1 => break,
            n => (8, n),
        };
        let Some(end) = pos.checked_add(total) else { break };
        if total < header || end > len {
            break;
        }
        if &h[4..8] == b"jp2c" {
            jp2c = Some((pos + header, end));
            break;
        }
        // Metadata boxes are small; a box larger than this is not one terrio reads.
        if total <= 64 << 20 {
            let mut b = vec![0u8; total as usize];
            r.seek(SeekFrom::Start(pos))?;
            r.read_exact(&mut b)?;
            out.extend(b);
        }
        pos = end;
    }
    Ok(HeaderBoxes { bytes: out, codestream_span: jp2c })
}

/// On-demand JPEG 2000 tile-part indexing (ISO/IEC 15444-1) and virtual tile-subset streaming.
///
/// `openjp2`'s area decoder (`opj_decode`) walks every tile-part's `SOT` header up to `EOC`
/// (and ignores `TLM` markers) even when decoding only the first tile. To avoid O(tiles) range
/// requests on remote stores, we parse `TLM` markers from the main header when present, or scan
/// `SOT` headers only until every tile intersecting the requested window is complete (`TNsot`),
/// cache the discovered byte offsets, and feed `openjp2` a virtual stream containing only the
/// header and the requested tile's tile-parts followed by `EOC`.
mod tile_index {
    use super::codec;
    use crate::Result;
    use std::collections::HashMap;
    use std::io::{self, Read, Seek, SeekFrom};

    const MARKER_SOC: u8 = 0x4f;
    const MARKER_COD: u8 = 0x52;
    const MARKER_TLM: u8 = 0x55;
    const MARKER_PLM: u8 = 0x57;
    const MARKER_PPM: u8 = 0x60;
    const MARKER_COM: u8 = 0x64;
    const MARKER_SOT: u8 = 0x90;
    const MARKER_SOD: u8 = 0x93;
    const MARKER_EOC: u8 = 0xd9;

    /// Matches the initial 16 KiB range request (`http::FIRST_READ`) so header inspection stays
    /// inside the first cached block whenever the header fits in it.
    const FIRST_READ_WINDOW: u64 = 16_384;
    /// Maximum main header bytes cached in memory for virtual tile-subset streams.
    const MAX_MAIN_HEADER_BYTES: usize = 16 << 20;
    /// Maximum bytes inspected into the first tile-part header for reversibility metadata.
    const MAX_REVERSIBILITY_BYTES: usize = 1 << 20;

    /// One tile-part in the original codestream.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct TilePart {
        /// File offset where the tile-part's `SOT` marker (`0xFF 0x90`) starts.
        pub offset: u64,
        /// Byte length of the tile-part (`Psot`, or `codestream_end - offset` when `Psot == 0`).
        pub len: u64,
        /// True when the tile-part declared `Psot == 0` and extends to `codestream_end`
        /// (so it already covers the codestream tail/EOC and no synthetic `EOC` should follow).
        pub ends_at_codestream_end: bool,
    }

    #[derive(Debug, Clone, Default)]
    pub(super) struct TileEntry {
        /// Discovered tile-parts in codestream order (`TPsot = 0, 1, ...`).
        pub(super) parts: Vec<TilePart>,
        /// Total number of tile-parts for this tile (`TNsot`), once known (`> 0`).
        expected_parts: Option<u8>,
        /// Whether every `TilePart` in `parts` has been verified against its on-disk `SOT` header.
        verified: bool,
    }

    impl TileEntry {
        fn is_complete(&self, eof: bool) -> bool {
            if eof { true } else { self.expected_parts.is_some_and(|n| n > 0 && self.parts.len() == n as usize) }
        }
    }

    /// Cached header prefix and codestream bounds used to build virtual single-tile streams.
    #[derive(Debug, Clone)]
    pub(super) struct CodestreamLayout {
        /// Minimal JP2 boxes before `jp2c` that `openjp2` consumes; empty for raw J2K.
        pub jp2_prefix: Vec<u8>,
        /// Main header (`SOC` .. first `SOT`) with optional index markers (`TLM`, `PLM`) stripped.
        pub main_header: Vec<u8>,
        /// File offset of the first `SOT` marker.
        pub first_sot: u64,
        /// Exclusive file offset of the codestream end (`jp2c` end for JP2, file len for J2K).
        pub codestream_end: u64,
        /// Total tile count (`tw * th`).
        pub num_tiles: u32,
    }

    /// What a single pass over the codestream's header markers reveals.
    #[derive(Debug, Default)]
    pub(super) struct InspectedCodestream {
        /// Main header (`SOC` .. first `SOT`) without `TLM`/`PLM`, when cleanly parsed.
        pub stripped_main_header: Option<Vec<u8>>,
        /// File offset of the first `SOT` marker, when found.
        pub first_sot: Option<u64>,
        /// Whether the main header holds a `PPM` marker (packed packet headers across tiles).
        pub has_ppm: bool,
        /// Bodies of `TLM` marker segments (bytes after `Ltlm`: `[Ztlm, Stlm, entries...]`).
        pub tlm_segments: Vec<Vec<u8>>,
        /// Compression reversibility string (GDAL's `GDALGetJPEG2000Reversibility`).
        pub reversibility: Option<&'static str>,
    }

    /// Mutable tile-part index cached on a [`super::Jp2Window`].
    pub(super) struct TileIndex {
        tiles: HashMap<u32, TileEntry>,
        scan_pos: u64,
        from_tlm: bool,
        eof: bool,
        disabled: bool,
    }

    /// Result of resolving a set of tiles from [`TileIndex`].
    pub(super) struct ResolvedTiles {
        /// Tile-parts for each requested tile, aligned with the requested `tile_ids`.
        pub per_tile: Vec<Vec<TilePart>>,
        /// Indices into `per_tile` whose `TLM`-derived offsets still need `SOT` verification.
        pub unverified: Vec<usize>,
    }

    impl TileIndex {
        /// Builds the initial tile-part index from any `TLM` markers parsed from the main header,
        /// or an empty on-demand `SOT` scanner starting at `layout.first_sot`.
        pub(super) fn new(layout: &CodestreamLayout, tlm_segments: &[Vec<u8>]) -> Self {
            if let Some(tiles) = parse_tlm_segments(tlm_segments, layout.first_sot, layout.codestream_end, layout.num_tiles) {
                Self { tiles, scan_pos: layout.codestream_end, from_tlm: true, eof: true, disabled: false }
            } else {
                Self { tiles: HashMap::new(), scan_pos: layout.first_sot, from_tlm: false, eof: false, disabled: false }
            }
        }

        pub(super) fn disable(&mut self) {
            self.disabled = true;
        }

        /// Discards a `TLM`-derived index and resets to on-demand `SOT` scanning from `first_sot`.
        pub(super) fn invalidate_tlm(&mut self, first_sot: u64) {
            if self.from_tlm {
                self.tiles.clear();
                self.scan_pos = first_sot;
                self.from_tlm = false;
                self.eof = false;
            }
        }

        /// Marks tiles verified (and updates any `ends_at_codestream_end` flags discovered from
        /// `Psot == 0` headers) if the index is still backed by `TLM`.
        pub(super) fn mark_verified(&mut self, verified_tiles: &[(u32, Vec<TilePart>)]) {
            if !self.from_tlm {
                return;
            }
            for (tile_id, parts) in verified_tiles {
                if let Some(entry) = self.tiles.get_mut(tile_id)
                    && entry.parts.len() == parts.len()
                {
                    entry.parts.clone_from(parts);
                    entry.verified = true;
                }
            }
        }

        /// Resolves the tile-part spans for every tile in `tile_ids`, scanning `SOT` markers on
        /// `open_stream` only as far as needed to complete those tiles.
        pub(super) fn resolve(
            &mut self,
            tile_ids: &[u32],
            layout: &CodestreamLayout,
            open_stream: impl FnOnce() -> Result<Box<dyn codec::ReadSeek>>,
        ) -> Result<Option<ResolvedTiles>> {
            if self.disabled || tile_ids.is_empty() {
                return Ok(None);
            }
            if tile_ids.iter().any(|&id| id >= layout.num_tiles) {
                return Ok(None);
            }
            // If TLM is active but omits a requested tile, fall back to SOT scanning.
            if self.from_tlm && tile_ids.iter().any(|id| self.tiles.get(id).is_none_or(|e| e.parts.is_empty())) {
                self.invalidate_tlm(layout.first_sot);
            }
            let all_ready =
                |tiles: &HashMap<u32, TileEntry>, eof: bool| tile_ids.iter().all(|id| tiles.get(id).is_some_and(|e| e.is_complete(eof)));
            if !self.eof && !all_ready(&self.tiles, false) {
                let mut stream = open_stream()?;
                self.scan_until(stream.as_mut(), tile_ids, layout)?;
                if self.disabled {
                    return Ok(None);
                }
            }
            let mut per_tile = Vec::with_capacity(tile_ids.len());
            let mut unverified = Vec::new();
            for (idx, tile_id) in tile_ids.iter().enumerate() {
                let Some(entry) = self.tiles.get(tile_id) else {
                    return Ok(None);
                };
                if entry.parts.is_empty() {
                    return Ok(None);
                }
                if !entry.verified {
                    unverified.push(idx);
                }
                per_tile.push(entry.parts.clone());
            }
            Ok(Some(ResolvedTiles { per_tile, unverified }))
        }

        /// Scans `SOT` markers sequentially from `self.scan_pos` until every tile in `tile_ids`
        /// is complete or `EOC` / `codestream_end` is reached.
        fn scan_until(&mut self, r: &mut dyn codec::ReadSeek, tile_ids: &[u32], layout: &CodestreamLayout) -> Result<()> {
            while !self.eof {
                if tile_ids.iter().all(|id| self.tiles.get(id).is_some_and(|e| e.is_complete(false))) {
                    break;
                }
                let avail = layout.codestream_end.saturating_sub(self.scan_pos);
                if avail < 2 {
                    self.eof = true;
                    break;
                }
                let want = avail.min(12) as usize;
                let mut buf = [0u8; 12];
                r.seek(SeekFrom::Start(self.scan_pos))?;
                r.read_exact(&mut buf[..want])?;
                if buf[0] != 0xff {
                    self.disabled = true;
                    return Ok(());
                }
                if buf[1] == MARKER_EOC {
                    self.eof = true;
                    break;
                }
                if buf[1] != MARKER_SOT || want < 12 {
                    self.disabled = true;
                    return Ok(());
                }
                let lsot = u16::from_be_bytes([buf[2], buf[3]]);
                let isot = u16::from_be_bytes([buf[4], buf[5]]) as u32;
                let psot = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as u64;
                let tpsot = buf[10];
                let tnsot = buf[11];
                if lsot != 10 || isot >= layout.num_tiles {
                    self.disabled = true;
                    return Ok(());
                }
                let entry = self.tiles.entry(isot).or_insert_with(|| TileEntry { parts: Vec::new(), expected_parts: None, verified: true });
                if entry.parts.len() != tpsot as usize {
                    self.disabled = true;
                    return Ok(());
                }
                if tnsot > 0 {
                    if tpsot >= tnsot || entry.expected_parts.is_some_and(|prev| prev != tnsot) {
                        self.disabled = true;
                        return Ok(());
                    }
                    entry.expected_parts = Some(tnsot);
                } else if entry.expected_parts.is_some_and(|prev| tpsot >= prev) {
                    self.disabled = true;
                    return Ok(());
                }
                if psot == 0 {
                    // ISO/IEC 15444-1 A.4.2: Psot == 0 marks the last tile-part of the codestream.
                    let part_len = layout.codestream_end.saturating_sub(self.scan_pos);
                    if part_len < 12 {
                        self.disabled = true;
                        return Ok(());
                    }
                    entry.parts.push(TilePart { offset: self.scan_pos, len: part_len, ends_at_codestream_end: true });
                    self.scan_pos = layout.codestream_end;
                    self.eof = true;
                    break;
                }
                if psot < 12 {
                    self.disabled = true;
                    return Ok(());
                }
                let Some(next_pos) = self.scan_pos.checked_add(psot) else {
                    self.disabled = true;
                    return Ok(());
                };
                if next_pos > layout.codestream_end {
                    self.disabled = true;
                    return Ok(());
                }
                entry.parts.push(TilePart { offset: self.scan_pos, len: psot, ends_at_codestream_end: false });
                self.scan_pos = next_pos;
            }
            Ok(())
        }
    }

    /// Keeps only the top-level JP2 boxes before `jp2c` that `openjp2` parses (`jP  `, `ftyp`,
    /// `jp2h`, and any top-level image header boxes), omitting metadata boxes such as `uuid` or
    /// `xml ` from the in-memory prefix used by [`TileSubsetStream`].
    pub(super) fn jp2_codec_prefix(boxes_bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 8 <= boxes_bytes.len() {
            let len = u32::from_be_bytes([boxes_bytes[i], boxes_bytes[i + 1], boxes_bytes[i + 2], boxes_bytes[i + 3]]) as usize;
            let typ = [boxes_bytes[i + 4], boxes_bytes[i + 5], boxes_bytes[i + 6], boxes_bytes[i + 7]];
            let (header, total) = match len {
                0 => (8, boxes_bytes.len() - i),
                1 if i + 16 <= boxes_bytes.len() => {
                    (16, u64::from_be_bytes(boxes_bytes[i + 8..i + 16].try_into().unwrap_or_default()) as usize)
                }
                _ => (8, len),
            };
            if total < header || i.checked_add(total).is_none_or(|end| end > boxes_bytes.len()) {
                break;
            }
            if matches!(&typ, b"jP  " | b"ftyp" | b"jp2h" | b"ihdr" | b"colr" | b"bpcc" | b"pclr" | b"cmap" | b"cdef") {
                out.extend_from_slice(&boxes_bytes[i..i + total]);
            }
            i += total;
        }
        out
    }

    /// Inspects the codestream main header (and first tile-part header up to `SOD`) in one pass.
    ///
    /// Keeps the initial read inside the first 16 KiB block when `start < 16_384`, so opening a
    /// remote JP2 whose header fits in the first block triggers no extra range request.
    pub(super) fn inspect_codestream_header(r: &mut dyn codec::ReadSeek, start: u64, end: u64) -> Result<InspectedCodestream> {
        let available = end.saturating_sub(start);
        if available < 2 {
            return Ok(InspectedCodestream::default());
        }
        let most = available.min(MAX_MAIN_HEADER_BYTES as u64) as usize;
        let first_window = if start < FIRST_READ_WINDOW { (FIRST_READ_WINDOW - start) as usize } else { FIRST_READ_WINDOW as usize };
        let mut n = most.min(first_window.max(1));
        let mut cs: Vec<u8> = Vec::new();
        loop {
            let held = cs.len();
            cs.resize(n, 0);
            r.seek(SeekFrom::Start(start + held as u64))?;
            r.read_exact(&mut cs[held..])?;

            let mut transformation: Option<u8> = None;
            let mut comment: Option<String> = None;
            let mut has_ppm = false;
            let mut tlm_segments: Vec<Vec<u8>> = Vec::new();
            let mut stripped_main_header: Option<Vec<u8>> = None;
            let mut first_sot: Option<u64> = None;
            let mut need_at_least: Option<usize> = None;
            let mut ended = false;

            if cs.len() >= 2 && cs[0] == 0xff && cs[1] == MARKER_SOC {
                let mut main_buf = vec![0xff, MARKER_SOC];
                let mut in_main_header = true;
                let mut pos = 2usize;
                while pos + 2 <= cs.len() && cs[pos] == 0xff {
                    let marker = cs[pos + 1];
                    if marker == MARKER_SOD || marker == MARKER_EOC {
                        ended = true;
                        break;
                    }
                    if in_main_header && marker == MARKER_SOT {
                        first_sot = Some(start + pos as u64);
                        stripped_main_header = Some(std::mem::take(&mut main_buf));
                        in_main_header = false;
                    }
                    if matches!(marker, 0x30..=0x3f) {
                        if in_main_header {
                            main_buf.extend_from_slice(&cs[pos..pos + 2]);
                        }
                        pos += 2;
                        continue;
                    }
                    if pos + 4 > cs.len() {
                        need_at_least = Some(pos + 4);
                        break;
                    }
                    let seg = u16::from_be_bytes([cs[pos + 2], cs[pos + 3]]) as usize;
                    if seg < 2 {
                        ended = true;
                        break;
                    }
                    let seg_end = pos + 2 + seg;
                    if seg_end > cs.len() {
                        if !in_main_header && pos >= MAX_REVERSIBILITY_BYTES {
                            ended = true;
                        } else if n < most {
                            need_at_least = Some(seg_end);
                        } else {
                            if in_main_header {
                                stripped_main_header = None;
                            }
                            ended = true;
                        }
                        break;
                    }
                    let body = &cs[pos + 4..seg_end];
                    match marker {
                        MARKER_COD => transformation = body.get(9).copied(),
                        MARKER_COM => comment = body.get(2..).map(|t| String::from_utf8_lossy(t).into_owned()),
                        MARKER_PPM if in_main_header => has_ppm = true,
                        MARKER_TLM if in_main_header => tlm_segments.push(body.to_vec()),
                        _ => {}
                    }
                    if in_main_header && marker != MARKER_TLM && marker != MARKER_PLM {
                        main_buf.extend_from_slice(&cs[pos..seg_end]);
                    }
                    pos = seg_end;
                    if !in_main_header && pos >= MAX_REVERSIBILITY_BYTES {
                        ended = true;
                        break;
                    }
                }
                if !ended && pos + 2 > cs.len() && need_at_least.is_none() {
                    need_at_least = Some(pos + 2);
                }
                ended |= pos < cs.len() && cs[pos] != 0xff;
            } else {
                ended = true;
            }

            if ended || n == most {
                return Ok(InspectedCodestream {
                    stripped_main_header,
                    first_sot,
                    has_ppm,
                    tlm_segments,
                    reversibility: reversibility_from_markers(transformation, comment.as_deref()),
                });
            }
            let grown = (n.max(FIRST_READ_WINDOW as usize)).saturating_mul(4);
            let target = need_at_least.map_or(grown, |need| need.max(grown));
            let target_end = start.saturating_add(target as u64).next_multiple_of(FIRST_READ_WINDOW);
            let aligned = target_end.saturating_sub(start).min(most as u64) as usize;
            n = aligned.max(n + 1).min(most);
        }
    }

    fn reversibility_from_markers(transformation: Option<u8>, comment: Option<&str>) -> Option<&'static str> {
        match transformation {
            Some(0) => Some("LOSSY"),
            Some(1) => Some(match comment {
                Some(c) if c.starts_with("Kdu-Layer-Info: log_2{Delta-D(squared-error)/Delta-L(bytes)}, L(bytes)") => {
                    if c.contains("-192.0,") { "LOSSLESS" } else { "LOSSY" }
                }
                Some(c) if c.starts_with("Kdu-Layer-Info: log_2{Delta-D(MSE)/[2^16*Delta-L(bytes)]}, L(bytes)") => {
                    if c.contains("-256.0,") { "LOSSLESS" } else { "LOSSY" }
                }
                Some(c) if c.starts_with("Created by OpenJPEG") && c.contains("LOSSLESS settings used") => "LOSSLESS",
                Some(c) if c.starts_with("Created by OpenJPEG") && c.contains("LOSSY settings used") => "LOSSY",
                _ => "LOSSLESS (possibly)",
            }),
            _ => None,
        }
    }

    /// Parses one or more `TLM` marker bodies (bytes following `Ltlm`: `[Ztlm, Stlm, entries...]`)
    /// per ISO/IEC 15444-1 section A.7.1, returning `None` if malformed or out of bounds.
    pub(super) fn parse_tlm_segments(
        segments: &[Vec<u8>],
        first_sot: u64,
        codestream_end: u64,
        num_tiles: u32,
    ) -> Option<HashMap<u32, TileEntry>> {
        if segments.is_empty() || num_tiles == 0 {
            return None;
        }
        let mut ordered: Vec<(u8, &[u8])> = Vec::with_capacity(segments.len());
        for seg in segments {
            if seg.len() < 2 {
                return None;
            }
            ordered.push((seg[0], seg.as_slice()));
        }
        ordered.sort_by_key(|(z, _)| *z);
        if ordered.windows(2).any(|w| w[0].0 == w[1].0) {
            return None;
        }

        let mut tiles: HashMap<u32, TileEntry> = HashMap::new();
        let mut cursor = first_sot;
        let mut implicit_tile: u32 = 0;
        let mut total_parts: usize = 0;
        let mut saw_zero_padding = false;

        for (_, seg) in ordered {
            let stlm = seg[1];
            let st = (stlm >> 4) & 0x03;
            let sp = (stlm >> 6) & 0x01;
            // ISO/IEC 15444-1 Table A.33: ST == 3 and bits 7, 3..=0 are reserved.
            if st == 3 || (stlm & 0x8f) != 0 {
                return None;
            }
            let st_bytes = st as usize;
            let sp_bytes = if sp == 0 { 2usize } else { 4usize };
            let entry_size = st_bytes + sp_bytes;
            let body = &seg[2..];
            if body.len() % entry_size != 0 {
                return None;
            }
            for chunk in body.chunks_exact(entry_size) {
                let ptlm = if sp == 0 {
                    u16::from_be_bytes([chunk[st_bytes], chunk[st_bytes + 1]]) as u64
                } else {
                    u32::from_be_bytes([chunk[st_bytes], chunk[st_bytes + 1], chunk[st_bytes + 2], chunk[st_bytes + 3]]) as u64
                };
                if ptlm == 0 {
                    saw_zero_padding = true;
                    continue;
                }
                if saw_zero_padding || ptlm < 12 {
                    return None;
                }
                let tile_idx = match st {
                    0 => {
                        let idx = implicit_tile;
                        implicit_tile = implicit_tile.checked_add(1)?;
                        idx
                    }
                    1 => chunk[0] as u32,
                    2 => u16::from_be_bytes([chunk[0], chunk[1]]) as u32,
                    _ => unreachable!(),
                };
                if tile_idx >= num_tiles {
                    return None;
                }
                let next = cursor.checked_add(ptlm)?;
                if next > codestream_end {
                    return None;
                }
                let entry = tiles.entry(tile_idx).or_default();
                if entry.parts.len() >= u8::MAX as usize {
                    return None;
                }
                entry.parts.push(TilePart { offset: cursor, len: ptlm, ends_at_codestream_end: false });
                cursor = next;
                total_parts += 1;
            }
        }

        if total_parts == 0 {
            return None;
        }
        if saw_zero_padding && cursor.saturating_add(2) < codestream_end {
            return None;
        }
        for entry in tiles.values_mut() {
            entry.expected_parts = Some(entry.parts.len() as u8);
            entry.verified = false;
        }
        Some(tiles)
    }

    /// Checks that each `TLM`-derived [`TilePart`] of `tile_idx` starts with a matching `SOT`
    /// marker header (`Isot`, `Psot`, `TPsot`, `TNsot`). Returns `Ok(false)` on any mismatch so
    /// the caller can invalidate a corrupt `TLM` and fall back to `SOT` scanning.
    pub(super) fn verify_tlm_tile(r: &mut dyn codec::ReadSeek, tile_idx: u32, parts: &mut [TilePart], codestream_end: u64) -> Result<bool> {
        let total_parts = parts.len();
        for (part_i, part) in parts.iter_mut().enumerate() {
            if part.len < 12 || part.offset.checked_add(part.len).is_none_or(|e| e > codestream_end) {
                return Ok(false);
            }
            r.seek(SeekFrom::Start(part.offset))?;
            let mut buf = [0u8; 12];
            r.read_exact(&mut buf)?;
            if buf[0] != 0xff || buf[1] != MARKER_SOT {
                return Ok(false);
            }
            let lsot = u16::from_be_bytes([buf[2], buf[3]]);
            let isot = u16::from_be_bytes([buf[4], buf[5]]) as u32;
            let psot = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as u64;
            let tpsot = buf[10] as usize;
            let tnsot = buf[11] as usize;
            if lsot != 10 || isot != tile_idx || tpsot != part_i {
                return Ok(false);
            }
            if tnsot != 0 && tnsot != total_parts {
                return Ok(false);
            }
            if psot == 0 {
                let end = part.offset + part.len;
                if end == codestream_end {
                    part.ends_at_codestream_end = true;
                } else if end + 2 == codestream_end {
                    part.ends_at_codestream_end = false;
                } else {
                    return Ok(false);
                }
            } else if psot != part.len {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A seekable virtual JPEG 2000 stream containing only the header prefix, the tile-parts of
    /// one selected tile (read directly from the underlying stream without copying), and `EOC`.
    pub(super) struct TileSubsetStream<'a> {
        r: &'a mut dyn codec::ReadSeek,
        prefix: Vec<u8>,
        segments: Vec<(u64, u64)>,
        suffix: &'static [u8],
        total_len: u64,
        pos: u64,
        inner_pos: Option<u64>,
    }

    impl<'a> TileSubsetStream<'a> {
        pub(super) fn new(r: &'a mut dyn codec::ReadSeek, j2k: bool, layout: &CodestreamLayout, parts: &[TilePart]) -> Option<Self> {
            if parts.is_empty() {
                return None;
            }
            let append_eoc = !parts.last().is_some_and(|p| p.ends_at_codestream_end);
            let suffix: &'static [u8] = if append_eoc { &[0xff, MARKER_EOC] } else { &[] };
            let mut parts_len = 0u64;
            let mut segments = Vec::with_capacity(parts.len());
            for p in parts {
                parts_len = parts_len.checked_add(p.len)?;
                segments.push((p.offset, p.len));
            }
            let prefix = if j2k {
                layout.main_header.clone()
            } else {
                let jp2c_payload = (layout.main_header.len() as u64).checked_add(parts_len)?.checked_add(suffix.len() as u64)?;
                let jp2c_total = jp2c_payload.checked_add(8)?;
                let jp2c_total_u32 = u32::try_from(jp2c_total).ok()?;
                let mut buf = Vec::with_capacity(layout.jp2_prefix.len() + 8 + layout.main_header.len());
                buf.extend_from_slice(&layout.jp2_prefix);
                buf.extend_from_slice(&jp2c_total_u32.to_be_bytes());
                buf.extend_from_slice(b"jp2c");
                buf.extend_from_slice(&layout.main_header);
                buf
            };
            let total_len = (prefix.len() as u64).checked_add(parts_len)?.checked_add(suffix.len() as u64)?;
            Some(Self { r, prefix, segments, suffix, total_len, pos: 0, inner_pos: None })
        }

        pub(super) fn total_len(&self) -> u64 {
            self.total_len
        }
    }

    impl Read for TileSubsetStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.pos >= self.total_len {
                return Ok(0);
            }
            let prefix_len = self.prefix.len() as u64;
            if self.pos < prefix_len {
                let start = self.pos as usize;
                let n = buf.len().min(self.prefix.len() - start);
                buf[..n].copy_from_slice(&self.prefix[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            let mut cursor = prefix_len;
            for &(file_off, seg_len) in &self.segments {
                let seg_end = cursor + seg_len;
                if self.pos < seg_end {
                    let rel = self.pos - cursor;
                    let file_pos = file_off + rel;
                    let avail = (seg_end - self.pos).min(buf.len() as u64) as usize;
                    if self.inner_pos != Some(file_pos) {
                        self.r.seek(SeekFrom::Start(file_pos))?;
                    }
                    let n = self.r.read(&mut buf[..avail])?;
                    self.inner_pos = Some(file_pos + n as u64);
                    self.pos += n as u64;
                    return Ok(n);
                }
                cursor = seg_end;
            }
            if self.pos < self.total_len {
                let start = (self.pos - cursor) as usize;
                let n = buf.len().min(self.suffix.len() - start);
                buf[..n].copy_from_slice(&self.suffix[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            Ok(0)
        }
    }

    impl Seek for TileSubsetStream<'_> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.pos = crate::sparse::seek_position(self.pos, self.total_len, pos)?;
            Ok(self.pos)
        }
    }
}

/// Where a JPEG 2000 file's bytes are: each read opens its own stream, so that tiles are decoded
/// in parallel.
enum StreamSource {
    File(std::path::PathBuf),
    Bytes(std::sync::Arc<[u8]>),
    #[cfg(remote)]
    Http(crate::http::RangeReader),
}

impl StreamSource {
    fn open(&self) -> Result<Box<dyn codec::ReadSeek>> {
        Ok(match self {
            // Small: a window read visits each tile part's header, a few bytes far from the last,
            // and a read of a tile's data, larger than this, goes straight to the file.
            Self::File(p) => Box::new(crate::vfs::NearSeek::with_capacity(1 << 12, std::fs::File::open(p)?)),
            Self::Bytes(b) => Box::new(std::io::Cursor::new(b.clone())),
            #[cfg(remote)]
            Self::Http(r) => Box::new(r.clone()),
        })
    }
}

/// A JPEG 2000 file read by window and resolution level, as GDAL's JP2OpenJPEG driver reads it:
/// the resolution levels as overviews, a window decoding only the tiles, precincts and code blocks
/// it covers (the tiles in parallel).
struct Jp2Window {
    referenced: bool,
    source: StreamSource,
    len: u64,
    j2k: bool,
    header: codec::Header,
    alpha: Option<usize>,
    preserve_band_order: bool,
    overviews: Vec<(usize, usize)>,
    block: (usize, usize),
    /// Parsed header layout for building per-tile virtual streams on tiled images.
    layout: Option<tile_index::CodestreamLayout>,
    /// Cached tile-part byte offsets (populated from `TLM` or scanned lazily from `SOT` markers).
    tile_index: Option<std::sync::Mutex<tile_index::TileIndex>>,
}

impl Jp2Window {
    /// Opens a JP2 file or a J2K codestream: its boxes, georeferencing and main header. Returns
    /// the reader and the dataset header (without pixels).
    fn open(source: StreamSource) -> Result<(Self, RasterDataset)> {
        use std::io::SeekFrom;
        let mut stream = source.open()?;
        let len = stream.seek(SeekFrom::End(0))?;
        stream.seek(SeekFrom::Start(0))?;
        let mut magic = [0u8; 12];
        stream.read_exact(&mut magic[..len.min(12) as usize])?;
        let j2k = magic.starts_with(openjp2::J2K_CODESTREAM_MAGIC);
        let HeaderBoxes { bytes: boxes_bytes, codestream_span } =
            if j2k { HeaderBoxes { bytes: Vec::new(), codestream_span: Some((0, len)) } } else { header_boxes(stream.as_mut(), len)? };
        let (gt, crs) = georeferencing(&boxes_bytes);
        let alpha = alpha_channel(&boxes_bytes);
        let palette =
            boxes(&boxes_bytes).into_iter().find(|(t, _)| t == b"jp2h").is_some_and(|(_, p)| boxes(p).iter().any(|(t, _)| t == b"pclr"));
        let header = codec::read_header(stream.as_mut(), len, j2k, !palette)?;
        if header.subsampled {
            return Err(Error::Unsupported("JPEG 2000 components with different sizes are not supported".into()));
        }
        let [x0, y0, x1, y1] = header.area;
        let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
        // A palette expands its stored index component to the columns described by PCLR.
        // Refuse its output declaration before the one-pixel probe can allocate tile metadata.
        let palette_shape = boxes(&boxes_bytes).into_iter().find(|(t, _)| t == b"jp2h").and_then(|(_, p)| {
            let children = boxes(p);
            let (_, pclr) = children.iter().find(|(t, _)| *t == *b"pclr")?;
            let channels = usize::from(*pclr.get(2)?);
            let columns = pclr.get(3..3 + channels)?;
            let (_, cmap) = children.iter().find(|(t, _)| *t == *b"cmap")?;
            if channels == 0 || cmap.len() != channels * 4 {
                return None;
            }
            let precisions: Vec<u32> = columns.iter().map(|v| u32::from(v & 0x7f) + 1).collect();
            Some((channels, codec::data_type(&precisions, columns[0] & 0x80 != 0, alpha)))
        });
        let (declared_bands, declared_type) =
            palette_shape.unwrap_or_else(|| (header.precisions.len(), codec::data_type(&header.precisions, header.signed, alpha)));
        crate::declared::check(w, h, declared_bands, declared_type, false)?;
        let inspected = match codestream_span {
            Some((start, end)) => tile_index::inspect_codestream_header(stream.as_mut(), start, end).unwrap_or_default(),
            None => tile_index::InspectedCodestream::default(),
        };
        let num_tiles = header.tiles.0.checked_mul(header.tiles.1).unwrap_or(0);
        let jp2_prefix = if j2k { Vec::new() } else { tile_index::jp2_codec_prefix(&boxes_bytes) };
        let layout = if num_tiles > 1
            && !inspected.has_ppm
            && (j2k || !jp2_prefix.is_empty())
            && let (Some((_, codestream_end)), Some(main_header), Some(first_sot)) =
                (codestream_span, inspected.stripped_main_header, inspected.first_sot)
        {
            Some(tile_index::CodestreamLayout { jp2_prefix, main_header, first_sot, codestream_end, num_tiles })
        } else {
            None
        };
        let tile_index = layout.as_ref().map(|l| std::sync::Mutex::new(tile_index::TileIndex::new(l, &inspected.tlm_segments)));
        let mut header = header;
        let mut reader = Self {
            referenced: gt.is_some(),
            source,
            len,
            j2k,
            header: header.clone(),
            alpha,
            preserve_band_order: !palette,
            overviews: Vec::new(),
            block: (1, 1),
            layout,
            tile_index,
        };
        let (bands, data_type) = if palette {
            // OpenJPEG applies the palette when decoding: the bands and type are those of a
            // decoded pixel. Use the tile index so probing tile 0 does not scan later tiles.
            let (tw, th) = (header.tile.0.max(1), header.tile.1.max(1));
            let (tx0, ty0) = header.tile_origin;
            let probe_tile = ((y0 - ty0.min(y0)) / th).saturating_mul(header.tiles.0).saturating_add((x0 - tx0.min(x0)) / tw);
            let planned = reader.prepare_tiles(&[probe_tile])?;
            let (_, _, px) = reader.decode([x0, y0, x0 + 1, y0 + 1], 0, planned.as_ref().map(|p| p[0].as_slice()))?;
            let n = px.len().max(1);
            header.precisions = vec![header.precisions[0]; n];
            reader.header.precisions = header.precisions.clone();
            (n, px.data_type())
        } else {
            (header.precisions.len(), codec::data_type(&header.precisions, header.signed, alpha))
        };
        let (overviews, block) = levels(w, h, header.tile, if palette { 0 } else { header.resolutions });
        reader.overviews = overviews;
        reader.block = block;
        let raster = Raster {
            cols: w,
            rows: h,
            bands,
            x_min: 0.0,
            y_min: 0.0,
            cell_size_x: 1.0,
            cell_size_y: 1.0,
            nodata: -9999.0,
            data_type,
            crs: crs.unwrap_or_default(),
            metadata: Vec::new(),
            data: RasterData::new_filled(data_type, 0, 0.0),
        };
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::JP2, false);
        // Without georeferencing, unit pixels with the image's bottom at y = 0, as terrio's other
        // readers do.
        ds.set_geo_transform(gt.unwrap_or([0.0, 1.0, 0.0, h as f64, 0.0, -1.0]));
        ds.geotransform_present = Some(gt.is_some());
        ds.metadata_domains = image_structure(&header.precisions, alpha, inspected.reversibility);
        if !palette {
            let associations = color_associations(&boxes_bytes, bands);
            ds.band_metadata = color_interpretation(&boxes_bytes, bands)
                .into_iter()
                .zip(associations)
                .map(|(c, association)| crate::BandMetadata {
                    color_interp: Some(c.to_string()),
                    color_association: association,
                    ..Default::default()
                })
                .collect();
        }
        Ok((reader, ds))
    }

    fn disable_tile_index(&self) {
        if let Some(mutex) = &self.tile_index {
            mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner).disable();
        }
    }

    /// Resolves tile-part byte spans for every tile in `tile_ids`, prefetches them on HTTP
    /// sources, and verifies any newly used `TLM`-derived entries against their `SOT` headers.
    /// Returns `Ok(None)` when full-stream decoding should be used instead.
    fn prepare_tiles(&self, tile_ids: &[u32]) -> Result<Option<Vec<Vec<tile_index::TilePart>>>> {
        let (Some(layout), Some(mutex)) = (&self.layout, &self.tile_index) else {
            return Ok(None);
        };
        for _ in 0..2 {
            let resolved = {
                let mut index = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                index.resolve(tile_ids, layout, || self.source.open())?
            };
            let Some(mut resolved) = resolved else {
                return Ok(None);
            };
            #[cfg(remote)]
            if let StreamSource::Http(reader) = &self.source {
                let ranges: Vec<(u64, u64)> = resolved.per_tile.iter().flat_map(|parts| parts.iter().map(|p| (p.offset, p.len))).collect();
                reader.prefetch(&ranges)?;
            }
            if resolved.unverified.is_empty() {
                return Ok(Some(resolved.per_tile));
            }
            // Verify TLM-derived offsets against the tile-parts' actual SOT headers (already in
            // the HTTP block cache after `prefetch`, so this costs no extra requests).
            let mut stream = self.source.open()?;
            let mut all_valid = true;
            let mut verified_updates = Vec::with_capacity(resolved.unverified.len());
            for &idx in &resolved.unverified {
                let tile_id = tile_ids[idx];
                if !tile_index::verify_tlm_tile(stream.as_mut(), tile_id, &mut resolved.per_tile[idx], layout.codestream_end)? {
                    all_valid = false;
                    break;
                }
                verified_updates.push((tile_id, resolved.per_tile[idx].clone()));
            }
            if all_valid {
                mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner).mark_verified(&verified_updates);
                return Ok(Some(resolved.per_tile));
            }
            // Corrupt/inconsistent TLM: discard it and fall back to SOT scanning on the next loop.
            mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner).invalidate_tlm(layout.first_sot);
        }
        Ok(None)
    }

    /// Decodes an area of the reference grid at a resolution level, on a stream of its own.
    fn decode(&self, area: [u32; 4], reduce: u32, tile_parts: Option<&[tile_index::TilePart]>) -> Result<(usize, usize, RasterData)> {
        if let (Some(layout), Some(parts)) = (&self.layout, tile_parts) {
            let mut stream = self.source.open()?;
            if let Some(mut subset) = tile_index::TileSubsetStream::new(stream.as_mut(), self.j2k, layout, parts) {
                let subset_len = subset.total_len();
                match codec::decode_area(&mut subset, subset_len, self.j2k, Some(area), reduce, self.alpha, self.preserve_band_order) {
                    Ok(decoded) => return Ok(decoded),
                    Err(Error::InvalidData(_)) => {
                        // Fall back to unfiltered decoding for non-conformant codestreams (such as
                        // TPsot == TNsot files that OpenJPEG corrects by scanning ahead).
                        self.disable_tile_index();
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let mut stream = self.source.open()?;
        codec::decode_area(stream.as_mut(), self.len, self.j2k, Some(area), reduce, self.alpha, self.preserve_band_order)
    }
}

/// Stored colour associations, independent of GDAL's normalized interpretation names.
fn color_associations(b: &[u8], bands: usize) -> Vec<Option<u16>> {
    let mut associations = vec![None; bands];
    let header = boxes(b).into_iter().find(|(t, _)| t == b"jp2h").map(|(_, p)| boxes(p)).unwrap_or_default();
    if let Some((_, c)) = header.iter().find(|(t, _)| t == b"cdef") {
        for e in c.get(2..).unwrap_or_default().as_chunks::<6>().0 {
            let band = u16::from_be_bytes([e[0], e[1]]) as usize;
            if let Some(association) = associations.get_mut(band) {
                // Only colour channels can select the Y component; opacity may also be
                // associated with a particular colour, but must not replace it.
                if u16::from_be_bytes([e[2], e[3]]) == 0 {
                    *association = Some(u16::from_be_bytes([e[4], e[5]]));
                }
            }
        }
    }
    associations
}

/// The colour interpretation GDAL gives each band (`JP2OPJLikeRasterBand::GetColorInterpretation`):
/// the alpha channel of the `cdef` box; gray for one or two bands in the greyscale colour space;
/// red, green and blue (the `cdef` box's, else the first three) in the sRGB and sYCC spaces
/// (`colr` box enumerations 16, 18, 20 and 21; 17 is greyscale); undefined otherwise, codestreams
/// without a JP2 header included.
fn color_interpretation(b: &[u8], bands: usize) -> Vec<&'static str> {
    #[derive(PartialEq)]
    enum Space {
        Gray,
        Rgb,
        Other,
    }
    let header = boxes(b).into_iter().find(|(t, _)| t == b"jp2h").map(|(_, p)| boxes(p)).unwrap_or_default();
    let space = header
        .iter()
        .find(|(t, _)| t == b"colr")
        .and_then(|(_, c)| (c.first() == Some(&1) && c.len() >= 7).then(|| u32::from_be_bytes([c[3], c[4], c[5], c[6]])))
        .map_or(Space::Other, |e| match e {
            17 => Space::Gray,
            16 | 18 | 20 | 21 => Space::Rgb,
            _ => Space::Other,
        });
    let (mut rgb, mut alpha) = ([Some(0usize), Some(1), Some(2)], None);
    if let Some((_, c)) = header.iter().find(|(t, _)| t == b"cdef")
        && c.len() == 2 + bands * 6
        && u16::from_be_bytes([c[0], c[1]]) as usize == bands
    {
        rgb = [None; 3];
        for e in c[2..].as_chunks::<6>().0.iter() {
            let (cn, typ, asoc) =
                (u16::from_be_bytes([e[0], e[1]]) as usize, u16::from_be_bytes([e[2], e[3]]), u16::from_be_bytes([e[4], e[5]]));
            if cn >= bands {
                break;
            }
            match (typ, asoc) {
                (0, 1..=3) => rgb[asoc as usize - 1] = Some(cn),
                (1, _) => alpha = Some(cn),
                _ => {}
            }
        }
    }
    (0..bands)
        .map(|i| {
            if alpha == Some(i) {
                "Alpha"
            } else if bands <= 2 && space == Space::Gray {
                "Gray"
            } else if space == Space::Rgb && rgb.contains(&Some(i)) {
                ["Red", "Green", "Blue"][rgb.iter().position(|&c| c == Some(i)).unwrap_or(0)]
            } else {
                "Undefined"
            }
        })
        .collect()
}

/// GDAL's `IMAGE_STRUCTURE` metadata of a JPEG 2000 dataset and of its bands: the pixel
/// interleave of several bands and the compression's reversibility
/// (`GDALJP2AbstractDataset::GetMetadata`), each band's compression and its bit depth when not a
/// whole number of bytes, a 1-bit alpha band of 8-bit colours counting as 8 bits
/// (`JP2OPJLikeRasterBand`).
fn image_structure(precisions: &[u32], alpha: Option<usize>, reversibility: Option<&'static str>) -> Vec<crate::dataset::MetadataDomain> {
    let domain = || "IMAGE_STRUCTURE".to_string();
    let mut dataset = Vec::new();
    if precisions.len() > 1 {
        dataset.push(("INTERLEAVE".to_string(), "PIXEL".to_string()));
    }
    if let Some(r) = reversibility {
        dataset.push(("COMPRESSION_REVERSIBILITY".to_string(), r.to_string()));
    }
    let mut out = Vec::new();
    if !dataset.is_empty() {
        out.push((None, domain(), dataset));
    }
    let colour = |a: usize| if a == 0 && precisions.len() > 1 { 1 } else { 0 };
    for (b, &p) in precisions.iter().enumerate() {
        let promoted = alpha == Some(b) && p == 1 && precisions.get(colour(b)) == Some(&8);
        let mut items = Vec::new();
        if p % 8 != 0 && !promoted {
            items.push(("NBITS".to_string(), p.to_string()));
        }
        items.push(("COMPRESSION".to_string(), "JPEG2000".to_string()));
        out.push((Some(b), domain(), items));
    }
    out
}

/// The reversibility GDAL reports for a JPEG 2000 codestream (`GDALGetJPEG2000Reversibility`):
/// from the wavelet of the last COD marker before the first tile's data (9-7 lossy, 5-3 lossless
/// "possibly"), and for the 5-3 wavelet, from the last COM marker of Kakadu's or GDAL's
/// OpenJPEG writer. `None` without a COD marker.
#[cfg(test)]
fn reversibility(r: &mut dyn codec::ReadSeek, len: u64, j2k: bool) -> Result<Option<&'static str>> {
    let span = if j2k { Some((0, len)) } else { header_boxes(r, len)?.codestream_span };
    let Some((start, end)) = span else { return Ok(None) };
    Ok(tile_index::inspect_codestream_header(r, start, end)?.reversibility)
}

/// `ceil(a / 2^r)`, as JPEG 2000 maps reference grid coordinates to a resolution level.
fn ceil_shift(a: u32, r: u32) -> usize {
    (((a as u64) + (1u64 << r) - 1) >> r) as usize
}

/// The overview sizes and block size GDAL's JP2OpenJPEG driver gives an image of `w` x `h` pixels
/// in tiles of `tile` with `resolutions` resolution levels: each level halves the size (rounding
/// up), down to about 128 pixels, and needs either a decode area or even tile sizes.
fn levels(w: usize, h: usize, tile: (u32, u32), resolutions: u32) -> (Vec<(usize, usize)>, (usize, usize)) {
    let (mut tw, mut th) = (tile.0 as usize, tile.1 as usize);
    let single = w == tw && h == th;
    // The tile is the block (`JP2OPJLikeDataset::Open`), unless one of the cases below applies.
    let mut block = (tw, th);
    let decode_area = if w <= 1024 && h <= 1024 && tw < 32 && th < 32 {
        block = (w, h);
        true
    } else if w < tw && h < th {
        block = (w.min(2048), h.min(2048));
        true
    } else {
        let area = single && (w > 1024 || h > 1024);
        if area && !(th == 1 && tw < 20 * 1024 * 1024) {
            block = (block.0.min(1024), block.1.min(1024));
        }
        area
    };
    let mut out = Vec::new();
    let (mut ow, mut oh) = (w, h);
    while out.len() + 1 < resolutions as usize && (ow > 128 || oh > 128) && (decode_area || (tw % 2 == 0 && th % 2 == 0)) {
        ow = ow.div_ceil(2);
        oh = oh.div_ceil(2);
        if !decode_area {
            tw /= 2;
            th /= 2;
        }
        out.push((ow, oh));
    }
    (out, block)
}

impl crate::cog::WindowSource for Jp2Window {
    fn geotransform_present(&self) -> Option<bool> {
        Some(self.referenced)
    }
    /// JPEG 2000 resolutions retain their component precision (GDAL 3.13.3 NBITS).
    fn level_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
        if !self.preserve_band_order || overview.is_some_and(|i| i >= self.overviews.len()) {
            return None;
        }
        let effective = |i: usize, bits: u32| {
            // GDAL 3.13.3 promotes 1-bit alpha alongside 8-bit colour to 0/255.
            // Compare with a non-alpha component, including when alpha is first.
            let colour = if i == 0 && self.header.precisions.len() > 1 { 1 } else { 0 };
            if self.alpha == Some(i) && bits == 1 && self.header.precisions.get(colour) == Some(&8) { 8 } else { bits }
        };
        let bits = effective(0, *self.header.precisions.first()?);
        if self.header.precisions.iter().enumerate().all(|(i, &p)| effective(i, p) == bits) { u16::try_from(bits).ok() } else { None }
    }
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.overviews.clone()
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        Some(self.block)
    }

    fn streamed(&self) -> Option<&dyn crate::cog::StreamedSource> {
        Some(self)
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(level, window, bands)
    }
}

impl crate::cog::StreamedSource for Jp2Window {
    fn inputs(&self) -> Vec<String> {
        match &self.source {
            StreamSource::File(p) => vec![p.to_string_lossy().into_owned()],
            _ => Vec::new(),
        }
    }

    fn read_rows(&self, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(0, window, bands)
    }
}

impl Jp2Window {
    /// Reads a window of some bands (numbered from 1) of a resolution level, band after band.
    fn read_level(&self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        let [x0, y0, x1, y1] = self.header.area;
        let r = level as u32;
        let edge =
            |o: u32, p: usize, end: u32| -> u32 { o.saturating_add(u32::try_from(p).unwrap_or(u32::MAX).saturating_mul(1 << r)).min(end) };
        let area =
            [edge(x0, window.x, x1), edge(y0, window.y, y1), edge(x0, window.x + window.width, x1), edge(y0, window.y + window.height, y1)];
        if area[2] <= area[0] || area[3] <= area[1] {
            return Err(Error::InvalidData("empty JPEG 2000 window".into()));
        }
        // The tiles the area covers, decoded in parallel when there are several.
        let (tw, th) = (self.header.tile.0.max(1), self.header.tile.1.max(1));
        let (tx0, ty0) = self.header.tile_origin;
        let span = |a0: u32, a1: u32, o: u32, t: u32| ((a0 - o.min(a0)) / t)..=((a1 - 1 - o.min(a1 - 1)) / t);
        let cols: Vec<u32> = span(area[0], area[2], tx0, tw).collect();
        let rows: Vec<u32> = span(area[1], area[3], ty0, th).collect();
        let parts: Vec<(u32, [u32; 4])> = rows
            .iter()
            .flat_map(|&j| {
                let tiles_x = self.header.tiles.0;
                cols.iter().map(move |&i| {
                    let tile_idx = j.saturating_mul(tiles_x).saturating_add(i);
                    let rect = [
                        area[0].max(tx0.saturating_add(i.saturating_mul(tw))),
                        area[1].max(ty0.saturating_add(j.saturating_mul(th))),
                        area[2].min(tx0.saturating_add(i.saturating_add(1).saturating_mul(tw))),
                        area[3].min(ty0.saturating_add(j.saturating_add(1).saturating_mul(th))),
                    ];
                    (tile_idx, rect)
                })
            })
            .collect();
        let (w, h) = (window.width, window.height);
        let all = self.header.precisions.len();
        let len = crate::dataset::fallible::len(&[w, h, all], "the JPEG 2000 window")?;
        let window_buffer = |t| crate::dataset::fallible::raster_data(t, len, 0.0, "the JPEG 2000 window");
        // A window of several parts: its buffer first, fallibly, as its size comes from the header.
        let mut out: Option<RasterData> = None;
        if parts.len() > 1 {
            out = Some(window_buffer(codec::data_type(&self.header.precisions, self.header.signed, self.alpha))?);
        }
        let tile_ids: Vec<u32> = parts.iter().map(|(id, _)| *id).collect();
        let planned = self.prepare_tiles(&tile_ids)?;
        let decoded: Vec<Result<(usize, usize, RasterData)>> = if parts.len() == 1 {
            vec![self.decode(area, r, planned.as_ref().map(|p| p[0].as_slice()))]
        } else {
            crate::par::map_range_coarse(parts.len(), |k| self.decode(parts[k].1, r, planned.as_ref().map(|p| p[k].as_slice())))
        };
        let (ox, oy) = (ceil_shift(area[0], r), ceil_shift(area[1], r));
        for ((_, part), d) in parts.iter().zip(decoded) {
            let (pw, ph, data) = d?;
            let (px, py) = (ceil_shift(part[0], r) - ox, ceil_shift(part[1], r) - oy);
            if px + pw > w || py + ph > h {
                return Err(Error::InvalidData(format!("JPEG 2000 decoded {pw}x{ph} pixels at ({px}, {py}) for a {w}x{h} window")));
            }
            let expected_part = pw
                .checked_mul(ph)
                .and_then(|n| n.checked_mul(all))
                .ok_or_else(|| Error::InvalidData("JPEG 2000 tile dimensions overflow".into()))?;
            if data.len() != expected_part {
                return Err(Error::InvalidData(format!("JPEG 2000 decoded {} values for a {pw}x{ph} tile of {all} bands", data.len())));
            }
            if parts.len() == 1 && (pw, ph) == (w, h) {
                out = Some(data);
                break;
            }
            if out.as_ref().is_none_or(|o| o.data_type() != data.data_type()) {
                drop(out.take());
                out = Some(window_buffer(data.data_type())?);
            }
            let Some(dst) = out.as_mut() else { unreachable!("allocated above") };
            macro_rules! place {
                ($($v:ident),*) => {
                    match (dst, &data) {
                        $((RasterData::$v(o), RasterData::$v(src)) => {
                            for b in 0..all {
                                for row in 0..ph {
                                    let s0 = b * pw * ph + row * pw;
                                    let d0 = b * w * h + (py + row) * w + px;
                                    o[d0..d0 + pw].copy_from_slice(&src[s0..s0 + pw]);
                                }
                            }
                        })*
                        _ => return Err(Error::InvalidData("JPEG 2000 tiles of different sample types".into())),
                    }
                };
            }
            place!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
        }
        let data = out.ok_or_else(|| Error::InvalidData("empty JPEG 2000 window".into()))?;
        if data.len() != w * h * all {
            return Err(Error::InvalidData(format!("JPEG 2000 decoded {} values for a {w}x{h} window of {all} bands", data.len())));
        }
        if bands.len() == all && bands.iter().enumerate().all(|(i, b)| *b == i + 1) {
            return Ok(data);
        }
        let n = w * h;
        macro_rules! pick {
            ($($v:ident),*) => {
                match &data {
                    $(RasterData::$v(src) => {
                        let mut out = Vec::new();
                        crate::dataset::fallible::reserve(&mut out, crate::dataset::fallible::len(&[bands.len(), n], "the JPEG 2000 window")?, "the JPEG 2000 window")?;
                        for b in bands {
                            out.extend_from_slice(&src[(b - 1) * n..b * n]);
                        }
                        RasterData::$v(out)
                    })*
                }
            };
        }
        Ok(pick!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64))
    }
}

/// Opens a JPEG 2000 file (a local path, URL or object store path) to be read by window and
/// resolution level. `None` when the file is not JPEG 2000.
pub(crate) fn open_lazy(path: &str) -> Option<Result<crate::LazyRaster>> {
    use crate::vfs::Location;
    use std::io::Read;
    let source = match Location::parse(path) {
        Location::Local(p) => {
            let mut f = std::fs::File::open(&p).ok()?;
            let mut magic = [0u8; 12];
            let n = f.read(&mut magic).ok()?;
            if !is_jpeg2000(&magic[..n]) {
                return None;
            }
            StreamSource::File(p)
        }
        #[cfg(remote)]
        loc @ (Location::Url(_) | Location::S3 { .. }) => {
            let lower = path.to_ascii_lowercase();
            let lower = lower.split(['?', '#']).next().unwrap_or_default();
            if ![".jp2", ".j2k", ".j2c", ".jpx"].iter().any(|e| lower.ends_with(e)) {
                return None;
            }
            let remote = loc.remote()?;
            // Small blocks: tile part headers are read one after another, their data skipped.
            let options = crate::http::HttpOptions { block_size: 16 * 1024, ..crate::http::HttpOptions::from_env() };
            match crate::http::RangeReader::open_with(&remote, options) {
                Ok(r) => StreamSource::Http(r),
                Err(e) => return Some(Err(e)),
            }
        }
        _ => return None,
    };
    // Read as JPEG 2000, found by its content (a local file, whatever its name) or its name: only
    // if the JP2 driver is allowed.
    if let Err(e) = super::check_recognised(crate::formats::RasterDriver::JP2, path) {
        return Some(Err(e));
    }
    Some(open_lazy_source(source, Some(path)))
}

/// Opens a JPEG 2000 file held in memory to be read by window and resolution level.
pub(crate) fn open_lazy_bytes(bytes: Vec<u8>) -> Result<crate::LazyRaster> {
    open_lazy_source(StreamSource::Bytes(bytes.into()), None)
}

fn open_lazy_source(source: StreamSource, path: Option<&str>) -> Result<crate::LazyRaster> {
    let (reader, mut ds) = Jp2Window::open(source).map_err(|e| match path {
        _ if e.is_resource_refusal() => e,
        Some(p) => Error::InvalidData(format!("{p}: {e}")),
        None => e,
    })?;
    if let Some(p) = path {
        super::nodata::apply_pam(p, &mut ds);
    }
    Ok(crate::LazyRaster::from_source(ds, Box::new(reader)))
}

/// Reads a JPEG 2000 file, its tiles decoded in parallel.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    read_source(StreamSource::File(path.to_path_buf()))
        .map_err(|e| if e.is_resource_refusal() { e } else { Error::InvalidData(format!("{}: {e}", path.display())) })
}

/// The width, height and band count of a JP2 file or J2K codestream held in memory, from its
/// headers, without decoding it.
#[cfg_attr(not(feature = "grib"), allow(dead_code))]
pub(crate) fn size_of_bytes(bytes: &[u8]) -> Result<(usize, usize, usize)> {
    let (_, ds) = Jp2Window::open(StreamSource::Bytes(bytes.into()))?;
    Ok((ds.raster.cols, ds.raster.rows, ds.raster.bands))
}

/// Reads a JP2 file or a J2K codestream held in memory.
pub(crate) fn read_bytes(bytes: &[u8]) -> Result<RasterDataset> {
    read_source(StreamSource::Bytes(bytes.into()))
}

fn read_source(source: StreamSource) -> Result<RasterDataset> {
    use crate::cog::WindowSource;
    let (mut reader, mut ds) = Jp2Window::open(source)?;
    // What the headers declare, before any tile is decoded (see `crate::declared`).
    crate::declared::check_dataset(&ds)?;
    let (w, h, bands) = (ds.raster.cols, ds.raster.rows, ds.raster.bands);
    let all: Vec<usize> = (1..=bands).collect();
    ds.raster.data = reader.read(0, crate::Window::full(w, h), &all)?;
    Ok(ds)
}

/// Describe the stored components explicitly when the caller supplies colour roles.
/// Reference: GDAL 3.13.3 JP2OpenJPEG uses sRGB for colour channels and grayscale
/// otherwise. CDEF associations identify RGB channels, whole-image opacity or an
/// unspecified channel (65535), without rearranging the encoded component planes.
fn channel_definitions(bands: usize, metadata: &[crate::BandMetadata]) -> Result<(u32, Option<Vec<u8>>, bool)> {
    let default_space = if bands == 3 || bands == 4 { 16 } else { 17 };
    if metadata.iter().all(|band| band.color_interp.is_none()) {
        return Ok((default_space, None, default_space == 16));
    }
    // Once roles are supplied, missing entries are unspecified; do not invent RGB
    // channels around an explicit Undefined or Gray component.
    let roles: Vec<&str> = (0..bands)
        .map(|band| {
            metadata.get(band).and_then(|m| m.color_interp.as_deref()).map(crate::geotiff::color_interpretation).unwrap_or("Undefined")
        })
        .collect();
    let space = if bands >= 3 && roles.iter().any(|r| matches!(*r, "Red" | "Green" | "Blue")) { 16u32 } else { 17 };
    if space == 16 && !["Red", "Green", "Blue"].iter().all(|role| roles.iter().filter(|r| *r == role).count() == 1) {
        return Err(Error::Unsupported("JPEG 2000 RGB output requires red, green and blue channel roles exactly once".into()));
    }
    // ITU-T T.800 I.5.3.6 requires every colour of the declared space to have
    // a channel. Non-RGB output uses one Y channel, even for undefined data.
    let gray = metadata
        .iter()
        .take(bands)
        .enumerate()
        .find_map(|(i, m)| (m.color_association == Some(1) && roles[i] != "Alpha").then_some(i))
        .or_else(|| roles.iter().position(|role| *role == "Gray"))
        .or_else(|| roles.iter().position(|role| *role != "Alpha"));
    if space == 17 && gray.is_none() {
        return Err(Error::Unsupported("JPEG 2000 grayscale output requires a non-alpha channel".into()));
    }
    if roles.iter().filter(|role| **role == "Alpha").count() > 1 {
        return Err(Error::Unsupported("JPEG 2000 output allows at most one alpha channel role".into()));
    }
    let rgb = roles.starts_with(&["Red", "Green", "Blue"]);
    let mut definitions = Vec::with_capacity(2 + bands * 6);
    definitions.extend((bands as u16).to_be_bytes());
    for (band, role) in roles.iter().enumerate() {
        let (kind, association): (u16, u16) = match *role {
            "Red" if space == 16 => (0, 1),
            "Green" if space == 16 => (0, 2),
            "Blue" if space == 16 => (0, 3),
            _ if space == 17 && Some(band) == gray => (0, 1),
            "Alpha" => (1, 0),
            _ => (u16::MAX, u16::MAX),
        };
        definitions.extend((band as u16).to_be_bytes());
        definitions.extend(kind.to_be_bytes());
        definitions.extend(association.to_be_bytes());
    }
    Ok((space, Some(definitions), rgb))
}

/// Writes a JP2 with a GeoJP2 box (see [`to_bytes`]); nodata goes to a `.aux.xml`
/// sidecar.
pub(crate) fn write(
    r: &Raster,
    nodata: Option<f64>,
    path: &Path,
    georeferenced: bool,
    geo_transform: Option<[f64; 6]>,
    band_metadata: &[crate::BandMetadata],
    creation_options: &[(String, String)],
) -> Result<()> {
    common::write_replacing(path, to_bytes(r, georeferenced, geo_transform, band_metadata, creation_options)?)?;
    common::write_pam_with(path, None, nodata, r.bands)
}

/// Encodes a raster as a JP2 file with a GeoJP2 box, unless it has neither a
/// geotransform (`georeferenced` false, `GEOREFERENCED=NO`) nor a CRS.
/// Full affine transforms use the embedded TIFF matrix (reference: GDAL 3.13.3).
pub(crate) fn to_bytes(
    r: &Raster,
    georeferenced: bool,
    geo_transform: Option<[f64; 6]>,
    band_metadata: &[crate::BandMetadata],
    creation_options: &[(String, String)],
) -> Result<Vec<u8>> {
    let options = EncodingOptions::from_creation_options(creation_options)?;
    let (precision, signed) = match r.data_type {
        DataType::U8 => (8, false),
        DataType::I8 => (8, true),
        DataType::U16 => (16, false),
        DataType::I16 => (16, true),
        t => {
            return Err(Error::Unsupported(format!(
                "JPEG 2000 output holds 8- and 16-bit integers, not {}",
                crate::info::gdal_type_name(t)
            )));
        }
    };
    let (enumcs, definitions, rgb) = channel_definitions(r.bands, band_metadata)?;
    // T.800 I.5.3.6: all opacity channels must be mapped from unsigned components.
    if signed
        && band_metadata.iter().any(|m| m.color_interp.as_deref().is_some_and(|role| crate::geotiff::color_interpretation(role) == "Alpha"))
    {
        return Err(Error::Unsupported("JPEG 2000 alpha channels require unsigned samples".into()));
    }
    let n = r.cols * r.rows;
    let band = |b: usize| -> Vec<i32> {
        let range = b * n..(b + 1) * n;
        match &r.data {
            RasterData::U8(v) => v[range].iter().map(|x| *x as i32).collect(),
            RasterData::I8(v) => v[range].iter().map(|x| *x as i32).collect(),
            RasterData::U16(v) => v[range].iter().map(|x| *x as i32).collect(),
            RasterData::I16(v) => v[range].iter().map(|x| *x as i32).collect(),
            _ => unreachable!("checked above"),
        }
    };
    let comps: Vec<Component> = (0..r.bands).map(|b| Component { precision, signed, data: band(b) }).collect();
    let codestream = encode(r.cols, r.rows, &comps, rgb, &options)?;

    let mut out = Vec::new();
    let mut put = |typ: &[u8; 4], payload: &[u8]| {
        out.extend(((payload.len() + 8) as u32).to_be_bytes());
        out.extend(typ);
        out.extend(payload);
    };
    put(b"jP  ", &[0x0d, 0x0a, 0x87, 0x0a]);
    put(b"ftyp", b"jp2 \0\0\0\0jp2 ");
    let mut ihdr = Vec::new();
    ihdr.extend((r.rows as u32).to_be_bytes());
    ihdr.extend((r.cols as u32).to_be_bytes());
    ihdr.extend((r.bands as u16).to_be_bytes());
    ihdr.extend([(precision - 1) as u8 | if signed { 0x80 } else { 0 }, 7, 0, 0]);
    let mut colr = vec![1u8, 0, 0];
    colr.extend(enumcs.to_be_bytes());
    let mut jp2h = Vec::new();
    jp2h.extend(((ihdr.len() + 8) as u32).to_be_bytes());
    jp2h.extend(b"ihdr");
    jp2h.extend(&ihdr);
    jp2h.extend(((colr.len() + 8) as u32).to_be_bytes());
    jp2h.extend(b"colr");
    jp2h.extend(&colr);
    if let Some(definitions) = definitions {
        jp2h.extend(((definitions.len() + 8) as u32).to_be_bytes());
        jp2h.extend(b"cdef");
        jp2h.extend(definitions);
    }
    put(b"jp2h", &jp2h);
    // GeoJP2: a 1x1 GeoTIFF carrying the georeferencing of the full image.
    if common::writes_georeferencing(r, georeferenced) {
        let tiny_cfg = wbraster::RasterConfig {
            cols: 1,
            rows: 1,
            bands: 1,
            x_min: r.x_min,
            y_min: r.y_max() - r.cell_size_y,
            cell_size: r.cell_size_x,
            cell_size_y: Some(r.cell_size_y),
            data_type: DataType::U8,
            crs: r.crs.clone(),
            ..Default::default()
        };
        let tiny = Raster::from_data_native(tiny_cfg, RasterData::U8(vec![0]))?;
        let tiff = super::gtiff_write::encode(&tiny, &super::gtiff_write::TiffOptions { geo_transform, ..Default::default() })?;
        let mut uuid = GEOJP2_UUID.to_vec();
        uuid.extend(tiff);
        put(b"uuid", &uuid);
    }
    put(b"jp2c", &codestream);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eager JPEG 2000 reads retain their precision metadata (GDAL 3.13.3 NBITS).
    #[test]
    fn eager_packed_precision_survives_memory_and_translation() {
        let components = [Component { precision: 12, signed: false, data: vec![3000; 16 * 16] }];
        let bytes = encode(16, 16, &components, false, &EncodingOptions::from_creation_options(&[]).unwrap()).unwrap();
        let eager = read_bytes(&bytes).unwrap();
        let mut source = crate::LazyRaster::from(eager);
        assert_eq!(source.sample_bits(), Some(12));
        let out =
            crate::ops::translate::translate_lazy(&mut source, &Default::default(), crate::ops::overview::OverviewSelection::Auto).unwrap();
        assert_eq!(out.band_sample_bits(0), Some(12));
        assert_eq!(out.raster.data.to_f64_vec(), vec![3000.0; 16 * 16]);
    }

    /// Stored unsigned width copy policy; metadata vocabulary follows GDAL 3.13.3.
    #[test]
    fn windows_keep_stored_precision_when_copied_to_tiff() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("precision.j2k");
        let values: Vec<i32> = (0..16 * 16).map(|index| index * 113).collect();
        let components = [Component { precision: 15, signed: false, data: values }];
        let bytes = encode(16, 16, &components, false, &EncodingOptions::from_creation_options(&[]).unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let mut source = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(source.level_sample_bits(None), Some(15));
        assert_eq!(source.level_sample_bits(Some(0)), None);
        let window = source.read_window(crate::Window { x: 2, y: 3, width: 5, height: 4 }, &Default::default()).unwrap();
        assert_eq!(window.band_sample_bits(0), Some(15));
        let resized = crate::ops::translate::translate_lazy(
            &mut source,
            &crate::ops::translate::TranslateOptions {
                out_size: Some((crate::ops::translate::Size::Pixels(8), crate::ops::translate::Size::Pixels(8))),
                ..Default::default()
            },
            crate::ops::overview::OverviewSelection::Auto,
        )
        .unwrap();
        assert_eq!(resized.band_sample_bits(0), Some(15));
        let target = directory.path().join("copy.tif");
        crate::write_raster_dataset(&window, target.to_str().unwrap(), &Default::default()).unwrap();
        let mut copied = crate::LazyRaster::open(target.to_str().unwrap()).unwrap();
        assert_eq!(copied.sample_bits(), Some(15));
        assert_eq!(copied.read().unwrap().raster.data.to_f64_vec(), window.raster.data.to_f64_vec());
    }

    /// Reference: GDAL 3.13.3. Palette output limits precede any pixel decoding probe.
    #[test]
    fn palette_declarations_are_checked_before_the_pixel_probe() {
        let raster = common::make_raster(4, 4, 1, RasterData::U8(vec![0; 16]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let original = to_bytes(&raster, false, None, &[], &[]).unwrap();
        let mut bytes = Vec::new();
        let put = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend(((data.len() + 8) as u32).to_be_bytes());
            out.extend(kind);
            out.extend(data);
        };
        for (kind, payload) in boxes(&original) {
            let mut payload = payload.to_vec();
            if kind == *b"jp2h" {
                // Two palette entries, three unsigned 8-bit output channels.
                put(&mut payload, b"pclr", &[0, 2, 3, 7, 7, 7, 0, 0, 0, 255, 255, 255]);
                put(&mut payload, b"cmap", &[0, 0, 1, 0, 0, 0, 1, 1, 0, 0, 1, 2]);
            } else if kind == *b"jp2c" {
                let sod = payload.windows(2).position(|w| w == [0xff, 0x93]).unwrap();
                payload[sod + 1] = 0x94; // Bad tile payload, while the main header stays readable.
            }
            put(&mut bytes, &kind, &payload);
        }
        let result = open_lazy_bytes(bytes.clone());
        assert!(matches!(result, Err(Error::InvalidData(_))), "{result:?}");
        crate::config::with_options(&[("TERRIO_MAX_DECLARED_BYTES", "47")], || {
            let result = open_lazy_bytes(bytes.clone());
            assert!(matches!(result, Err(Error::ResourceLimit(ref e)) if e.contains("48 bytes")), "{result:?}");
        });
    }

    #[test]
    fn quality_boundaries_are_checked_before_codec_rounding() {
        let quality = |value: &str| vec![("QUALITY".to_string(), value.to_string())];
        assert!(EncodingOptions::from_creation_options(&quality("100.000001")).is_err());
        let near = EncodingOptions::from_creation_options(&quality("99.999999")).unwrap();
        assert!(!near.reversible && !near.lossless());
        let mut options = quality("99.999999");
        options.push(("REVERSIBLE".into(), "YES".into()));
        let explicit = EncodingOptions::from_creation_options(&options).unwrap();
        assert!(explicit.reversible && !explicit.lossless());
    }

    /// A raw codestream: SOC, a COM segment holding `comment`, a COD whose transformation is 5-3
    /// (reversible), then SOD.
    fn codestream_with_comment(comment: &[u8]) -> Vec<u8> {
        let mut cs = vec![0xff, 0x4f, 0xff, 0x64];
        cs.extend_from_slice(&(4 + comment.len() as u16).to_be_bytes());
        cs.extend_from_slice(&[0, 1]);
        cs.extend_from_slice(comment);
        cs.extend_from_slice(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 0, 5, 4, 4, 0, 1]);
        cs.extend_from_slice(&[0xff, 0x93]);
        cs
    }

    #[test]
    fn reversibility_reads_past_a_comment_longer_than_the_first_read() {
        let text = b"Created by OpenJPEG version 2.5.0, LOSSY settings used";
        let mut long = text.to_vec();
        long.resize(20_000, b' ');
        for comment in [&text[..], &long[..]] {
            let cs = codestream_with_comment(comment);
            let len = cs.len() as u64;
            let got = reversibility(&mut std::io::Cursor::new(cs), len, true).unwrap();
            assert_eq!(got, Some("LOSSY"), "comment of {} bytes", comment.len());
        }
    }

    #[test]
    fn reversibility_stops_at_a_start_of_data_in_the_last_two_bytes_read() {
        // SOD ends exactly at 16 KiB, the first read. The stream holds nothing after it, so a
        // second read past it would fail.
        let cs = codestream_with_comment(&vec![b' '; (1 << 14) - 24]);
        assert_eq!(cs.len(), 1 << 14);
        let got = reversibility(&mut std::io::Cursor::new(cs), 1 << 20, true).unwrap();
        assert_eq!(got, Some("LOSSLESS (possibly)"));
    }

    #[test]
    fn requested_quality_changes_codestream_and_reversibility() {
        let values: Vec<u8> = (0..3 * 64 * 64).map(|i| ((i * 37 + i / 64) % 251) as u8).collect();
        let raster =
            common::make_raster(64, 64, 3, RasterData::U8(values.clone()), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let options = |q: &str| vec![("quality".to_string(), q.to_string())];
        let default = to_bytes(&raster, false, None, &[], &[]).unwrap();
        assert_eq!(default, to_bytes(&raster, false, None, &[], &options("100")).unwrap());
        assert_eq!(read_bytes(&default).unwrap().raster.data.to_f64_vec(), values.iter().map(|v| *v as f64).collect::<Vec<_>>());
        let low = to_bytes(&raster, false, None, &[], &options("10")).unwrap();
        let high = to_bytes(&raster, false, None, &[], &options("50")).unwrap();
        assert_ne!(low, high);
        assert_ne!(read_bytes(&low).unwrap().raster.data.to_f64_vec(), raster.data.to_f64_vec());
        assert!(low.windows(b"LOSSY settings used".len()).any(|s| s == b"LOSSY settings used"));
        let progressive = to_bytes(&raster, false, None, &[], &options("10,100")).unwrap();
        assert_eq!(read_bytes(&progressive).unwrap().raster.data.to_f64_vec(), raster.data.to_f64_vec());
        for quality in ["", "0", "-1", "101", "nan", "inf", "1e-40", "1e-36", "25,10", "25,25"] {
            assert!(to_bytes(&raster, false, None, &[], &options(quality)).unwrap_err().to_string().contains("QUALITY"));
        }
    }

    #[test]
    fn pipeline_exports_unreferenced_codestream_without_inventing_a_transform() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("image.j2k");
        let output = directory.path().join("image.tif");
        let bytes = codec::encode(
            4,
            4,
            &[codec::Component { precision: 8, signed: false, data: vec![7; 16] }],
            false,
            &EncodingOptions::from_creation_options(&[]).unwrap(),
        )
        .unwrap();
        std::fs::write(&source, bytes).unwrap();
        let reader = crate::LazyRaster::open(source.to_str().unwrap()).unwrap();
        assert!(!reader.geotransform_present());
        crate::ops::pipeline::Pipeline::parse(&format!("read '{}' ! write '{}'", source.display(), output.display()))
            .unwrap()
            .run()
            .unwrap();
        let tags = crate::geotiff::read_geo_tags(&output).unwrap();
        assert!(tags.geo_transform.is_none());
        assert_eq!(crate::open_raster(output.to_str().unwrap()).unwrap().raster.data.to_f64_vec(), vec![7.; 16]);
    }
    #[test]
    fn round_trips_signed_samples() {
        let data: Vec<i16> = (0..40 * 30).map(|i: i32| ((i * 37) % 3000 - 1500) as i16).collect();
        let r = common::make_raster(
            40,
            30,
            1,
            RasterData::I16(data.clone()),
            [500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0],
            CrsInfo::from_epsg(32611),
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jp2");
        write(&r, Some(-1500.0), &p, true, None, &[], &[]).unwrap();
        let ds = read(&p).unwrap();
        assert_eq!(ds.raster.data_i16().unwrap(), &data[..]);
        assert_eq!(ds.crs().epsg, Some(32611));
        assert_eq!(ds.geo_transform(), [500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0]);
    }

    /// A tiled JPEG 2000 file written as a COG or a GeoTIFF from a lazy read, a strip of rows at a
    /// time, is what is written from the file read whole.
    #[test]
    fn tiled_files_are_written_in_strips() {
        use crate::{Dataset, RasterWriteOptions, formats::RasterDriver as D};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // 3 x 3 tiles of 1024 pixels, in strips of 1024 rows; and 3 bands in strips of 1024 rows.
        let (w, h) = (2300, 2100);
        let one = RasterData::U16((0..w * h).map(|i| ((i * 7919) % 4099) as u16).collect());
        let three = RasterData::U8((0..w * h * 3).map(|i| ((i * 31) % 251) as u8).collect());
        for (name, bands, data) in [("one", 1, one), ("three", 3, three)] {
            let gt = [500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0];
            let r = common::make_raster(w, h, bands, data, gt, CrsInfo::from_epsg(32611), None).unwrap();
            let src = path(&format!("{name}.jp2"));
            write(&r, Some(0.0), Path::new(&src), true, None, &[], &[]).unwrap();
            let Dataset::Raster(whole) = crate::open(&src).unwrap() else { panic!("not a raster") };
            for driver in [D::Cog, D::GTiff] {
                let options = RasterWriteOptions { driver: Some(driver), compression: Some("DEFLATE".into()), ..Default::default() };
                let (a, b) = (path(&format!("{name}_whole.tif")), path(&format!("{name}_strips.tif")));
                crate::write_raster_dataset(&whole, &a, &options).unwrap();
                crate::open_raster_lazy(&src).unwrap().write(&b, &options).unwrap();
                if driver == D::Cog {
                    assert!(std::fs::read(&a).unwrap() == std::fs::read(&b).unwrap(), "{name}: COGs differ");
                }
                let (Dataset::Raster(a), Dataset::Raster(b)) = (crate::open(&a).unwrap(), crate::open(&b).unwrap()) else {
                    panic!("not rasters")
                };
                assert!(a.raster.data.to_f64_vec() == b.raster.data.to_f64_vec(), "{name} {driver:?}: pixels differ");
                assert_eq!(a.geo_transform(), b.geo_transform());
                assert_eq!(a.crs().epsg, b.crs().epsg);
                assert_eq!((a.raster.nodata, a.has_nodata), (b.raster.nodata, b.has_nodata));
                assert_eq!(a.raster.metadata, b.raster.metadata);
            }
        }
    }

    #[test]
    fn parses_gmljp2_origins() {
        let xml = r#"<gml:RectifiedGrid dimension="2"><gml:origin><gml:Point srsName="urn:ogc:def:crs:EPSG::32633"><gml:pos>300005 5000035</gml:pos></gml:Point></gml:origin><gml:offsetVector srsName="urn:ogc:def:crs:EPSG::32633">10 0</gml:offsetVector><gml:offsetVector srsName="urn:ogc:def:crs:EPSG::32633">0 -10</gml:offsetVector></gml:RectifiedGrid>"#;
        let (gt, crs) = gml_georeferencing(xml);
        assert_eq!(gt.unwrap(), [300000.0, 10.0, 0.0, 5000040.0, 0.0, -10.0]);
        assert_eq!(crs.unwrap().epsg, Some(32633));
    }

    #[test]
    fn partial_channel_metadata_does_not_invent_rgb_roles() {
        let metadata = [crate::BandMetadata { color_interp: Some("Undefined".into()), ..Default::default() }];
        let (space, definitions, mct) = channel_definitions(3, &metadata).unwrap();
        assert_eq!(space, 17);
        assert!(!mct);
        let definitions = definitions.unwrap();
        assert_eq!(&definitions[2..8], &[0, 0, 0, 0, 0, 1]);
        assert_eq!(&definitions[8..14], &[0, 1, 255, 255, 255, 255]);
        assert_eq!(&definitions[14..20], &[0, 2, 255, 255, 255, 255]);
        let no_roles = vec![crate::BandMetadata::default(); 3];
        assert_eq!(channel_definitions(3, &no_roles).unwrap(), (16, None, true));
        let red = [crate::BandMetadata { color_interp: Some("Red".into()), ..Default::default() }];
        assert!(channel_definitions(3, &red).is_err());
    }

    #[test]
    fn explicit_channel_roles_keep_stored_components_in_order() {
        // Reference: GDAL 3.13.3 JP2OpenJPEG. Distinct planes expose CDEF permutations.
        for roles in [
            vec!["Undefined"; 3],
            vec!["Undefined"; 4],
            vec!["Red", "Green", "Blue"],
            vec!["Blue", "Green", "Red"],
            vec!["Red", "Green", "Blue", "Alpha"],
            vec!["Alpha", "Red", "Green", "Blue"],
            vec!["Gray", "Alpha"],
        ] {
            let (width, height) = (64, 48);
            let values: Vec<u8> =
                (0..roles.len()).flat_map(|band| (0..width * height).map(move |i| (11 + band * 31 + i % 7) as u8)).collect();
            let config =
                wbraster::RasterConfig { cols: width, rows: height, bands: roles.len(), data_type: DataType::U8, ..Default::default() };
            let raster = Raster::from_data_native(config, RasterData::U8(values.clone())).unwrap();
            let mut dataset = RasterDataset::new(raster, false);
            dataset.band_metadata =
                roles.iter().map(|name| crate::BandMetadata { color_interp: Some((*name).into()), ..Default::default() }).collect();
            let options = crate::RasterWriteOptions {
                driver: Some(RasterDriver::JP2),
                creation_options: vec![("GEOREFERENCED".into(), "NO".into())],
                ..Default::default()
            };
            let bytes = crate::memory::write_raster_bytes(&dataset, "roles.jp2", &options).unwrap();
            let decoded = read_bytes(&bytes).unwrap();
            assert_eq!(decoded.raster.data.to_f64_vec(), values.iter().map(|&v| v as f64).collect::<Vec<_>>(), "{roles:?}");
            let actual: Vec<&str> = decoded.band_metadata.iter().map(|band| band.color_interp.as_deref().unwrap()).collect();
            assert_eq!(actual, roles);
            assert_eq!(decoded.geotransform_present, Some(false));
            let mut lazy = open_lazy_bytes(bytes).unwrap();
            let selected = vec![roles.len(), 1];
            let window = crate::Window::new(7, 9, 11, 13);
            let got = lazy.read_window(window, &crate::WindowOptions { bands: selected.clone(), ..Default::default() }).unwrap();
            let expected: Vec<f64> = selected
                .iter()
                .flat_map(|&band| {
                    let values = &values;
                    (9..22).flat_map(move |row| (7..18).map(move |col| values[(band - 1) * width * height + row * width + col] as f64))
                })
                .collect();
            assert_eq!(got.raster.data.to_f64_vec(), expected, "window {roles:?}");
        }
    }

    /// Wraps a raw J2K codestream in a minimal valid JP2 container.
    fn wrap_jp2(w: usize, h: usize, precision: u32, signed: bool, codestream: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut put = |typ: &[u8; 4], payload: &[u8]| {
            out.extend(((payload.len() + 8) as u32).to_be_bytes());
            out.extend(typ);
            out.extend(payload);
        };
        put(b"jP  ", &[0x0d, 0x0a, 0x87, 0x0a]);
        put(b"ftyp", b"jp2 \0\0\0\0jp2 ");
        let mut ihdr = Vec::new();
        ihdr.extend((h as u32).to_be_bytes());
        ihdr.extend((w as u32).to_be_bytes());
        ihdr.extend(1u16.to_be_bytes());
        ihdr.extend([(precision - 1) as u8 | if signed { 0x80 } else { 0 }, 7, 0, 0]);
        let mut colr = vec![1u8, 0, 0];
        colr.extend(17u32.to_be_bytes());
        let mut jp2h = Vec::new();
        jp2h.extend(((ihdr.len() + 8) as u32).to_be_bytes());
        jp2h.extend(b"ihdr");
        jp2h.extend(&ihdr);
        jp2h.extend(((colr.len() + 8) as u32).to_be_bytes());
        jp2h.extend(b"colr");
        jp2h.extend(&colr);
        put(b"jp2h", &jp2h);
        put(b"jp2c", codestream);
        out
    }

    /// Deterministic pseudorandom u16 raster (incompressible enough that each tile spans multiple 16 KiB blocks).
    fn noisy_u16_pixels(w: usize, h: usize) -> Vec<i32> {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        (0..w * h)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state & 0x0fff) as i32
            })
            .collect()
    }

    /// Walks all SOT markers in a raw J2K codestream, returning `(first_sot_offset, Vec<(isot, offset, psot)>)`.
    fn scan_j2k_tile_parts(j2k: &[u8]) -> (usize, Vec<(u16, usize, u32)>) {
        assert_eq!(&j2k[..2], &[0xff, 0x4f]);
        let mut pos = 2usize;
        while pos + 2 <= j2k.len() && j2k[pos..pos + 2] != [0xff, 0x90] {
            let seg = u16::from_be_bytes([j2k[pos + 2], j2k[pos + 3]]) as usize;
            pos += 2 + seg;
        }
        let first_sot = pos;
        let mut parts = Vec::new();
        while pos + 12 <= j2k.len() && j2k[pos..pos + 2] == [0xff, 0x90] {
            let isot = u16::from_be_bytes([j2k[pos + 4], j2k[pos + 5]]);
            let psot = u32::from_be_bytes([j2k[pos + 6], j2k[pos + 7], j2k[pos + 8], j2k[pos + 9]]);
            assert!(psot >= 12);
            parts.push((isot, pos, psot));
            pos += psot as usize;
        }
        (first_sot, parts)
    }

    /// Builds a `TLM` marker segment (`0xFF 0x55 ...`) for `(ztlm, st, sp, entries)`.
    fn build_tlm_marker(ztlm: u8, st: u8, sp: u8, entries: &[(u16, u32)]) -> Vec<u8> {
        let stlm = (sp << 6) | (st << 4);
        let mut body = vec![ztlm, stlm];
        for &(tile, len) in entries {
            match st {
                0 => {}
                1 => body.push(tile as u8),
                2 => body.extend(tile.to_be_bytes()),
                _ => panic!("invalid ST {st}"),
            }
            match sp {
                0 => body.extend((len as u16).to_be_bytes()),
                1 => body.extend(len.to_be_bytes()),
                _ => panic!("invalid SP {sp}"),
            }
        }
        let ltlm = (2 + body.len()) as u16;
        let mut marker = vec![0xff, 0x55];
        marker.extend(ltlm.to_be_bytes());
        marker.extend(body);
        marker
    }

    /// Inserts one or more `TLM` marker segments right before the first `SOT` in a raw J2K codestream.
    fn j2k_with_tlm(j2k: &[u8], st: u8, sp: u8, chunks: usize) -> Vec<u8> {
        let (first_sot, parts) = scan_j2k_tile_parts(j2k);
        let entries: Vec<(u16, u32)> = parts.iter().map(|&(t, _, len)| (t, len)).collect();
        let chunk_size = entries.len().div_ceil(chunks.max(1));
        let mut tlm_bytes = Vec::new();
        for (z, slice) in entries.chunks(chunk_size).enumerate() {
            tlm_bytes.extend(build_tlm_marker(z as u8, st, sp, slice));
        }
        let mut out = Vec::with_capacity(j2k.len() + tlm_bytes.len());
        out.extend_from_slice(&j2k[..first_sot]);
        out.extend_from_slice(&tlm_bytes);
        out.extend_from_slice(&j2k[first_sot..]);
        out
    }

    /// Reorders multi-tile-part J2K codestream so tile-part index 0 of every tile comes first,
    /// followed by tile-part index 1 of every tile, etc.
    fn interleave_tile_parts(j2k: &[u8]) -> Vec<u8> {
        let (first_sot, parts) = scan_j2k_tile_parts(j2k);
        let mut by_tp: std::collections::BTreeMap<u8, Vec<&[u8]>> = std::collections::BTreeMap::new();
        let mut end = first_sot;
        for &(_, off, len) in &parts {
            let slice = &j2k[off..off + len as usize];
            let tpsot = slice[10];
            by_tp.entry(tpsot).or_default().push(slice);
            end = off + len as usize;
        }
        let mut out = Vec::with_capacity(j2k.len());
        out.extend_from_slice(&j2k[..first_sot]);
        for slices in by_tp.values() {
            for s in slices {
                out.extend_from_slice(s);
            }
        }
        out.extend_from_slice(&j2k[end..]);
        out
    }

    /// Sets `Psot = 0` on the last tile-part of a raw J2K codestream.
    fn set_last_psot_zero(j2k: &[u8]) -> Vec<u8> {
        let (_, parts) = scan_j2k_tile_parts(j2k);
        let (_, last_off, _) = *parts.last().unwrap();
        let mut out = j2k.to_vec();
        out[last_off + 6..last_off + 10].copy_from_slice(&0u32.to_be_bytes());
        out
    }

    /// Strips any `TLM` (`0xFF 0x55`) marker segments from a raw J2K main header.
    fn strip_tlm_markers(j2k: &[u8]) -> Vec<u8> {
        let mut out = vec![j2k[0], j2k[1]];
        let mut pos = 2usize;
        while pos + 2 <= j2k.len() && j2k[pos..pos + 2] != [0xff, 0x90] {
            let marker = j2k[pos + 1];
            let seg = u16::from_be_bytes([j2k[pos + 2], j2k[pos + 3]]) as usize;
            if marker != 0x55 {
                out.extend_from_slice(&j2k[pos..pos + 2 + seg]);
            }
            pos += 2 + seg;
        }
        out.extend_from_slice(&j2k[pos..]);
        out
    }

    /// Sets `TNsot = 0` on every SOT marker in a raw J2K codestream (legal per ISO/IEC 15444-1 A.4.2).
    fn clear_tnsot(j2k: &[u8]) -> Vec<u8> {
        let (_, parts) = scan_j2k_tile_parts(j2k);
        let mut out = j2k.to_vec();
        for &(_, off, _) in &parts {
            out[off + 11] = 0;
        }
        out
    }

    fn cut_window_u16(pixels: &[i32], full_w: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u16> {
        (y..y + h).flat_map(|row| pixels[row * full_w + x..row * full_w + x + w].iter().map(|&v| v as u16)).collect()
    }

    #[test]
    fn tlm_parser_handles_all_stlm_encodings_multiple_segments_and_rejects_malformed() {
        // Test all 6 valid (ST, SP) encodings, including out-of-order Ztlm and trailing zero padding.
        for sp in [0u8, 1] {
            for st in [0u8, 1, 2] {
                let entries: Vec<(u16, u32)> = vec![(0, 100), (1, 150), (2, 200), (3, 250)];
                let seg0 = build_tlm_marker(0, st, sp, &entries[..2])[4..].to_vec();
                let seg1 = build_tlm_marker(1, st, sp, &entries[2..])[4..].to_vec();
                // Provide out of Ztlm order (seg1 before seg0) to verify sorting by Ztlm.
                let first_sot = 500u64;
                let end = first_sot + 700 + 2;
                let parsed = tile_index::parse_tlm_segments(&[seg1.clone(), seg0.clone()], first_sot, end, 4)
                    .unwrap_or_else(|| panic!("failed for st={st} sp={sp}"));
                assert_eq!(parsed.len(), 4);
                assert_eq!(parsed[&0].parts[0].offset, 500);
                assert_eq!(parsed[&0].parts[0].len, 100);
                assert_eq!(parsed[&1].parts[0].offset, 600);
                assert_eq!(parsed[&2].parts[0].offset, 750);
                assert_eq!(parsed[&3].parts[0].offset, 950);
                assert_eq!(parsed[&3].parts[0].len, 250);

                // Trailing zero padding at the end of the codestream is accepted.
                let mut padded = entries.clone();
                padded.push((0, 0));
                padded.push((0, 0));
                let seg_pad = build_tlm_marker(0, st, sp, &padded)[4..].to_vec();
                let parsed_pad = tile_index::parse_tlm_segments(&[seg_pad], first_sot, end, 4).unwrap();
                assert_eq!(parsed_pad.len(), 4);
            }
        }

        // Interleaved multi-tile-part TLM (ST=1, SP=1).
        let multi = build_tlm_marker(0, 1, 1, &[(0, 40), (1, 50), (0, 60), (1, 70)])[4..].to_vec();
        let parsed = tile_index::parse_tlm_segments(&[multi], 100, 100 + 220 + 2, 2).unwrap();
        assert_eq!(parsed[&0].parts.len(), 2);
        assert_eq!(parsed[&0].parts[0].offset, 100);
        assert_eq!(parsed[&0].parts[1].offset, 190);
        assert_eq!(parsed[&1].parts[0].offset, 140);
        assert_eq!(parsed[&1].parts[1].offset, 250);

        // Malformed cases are rejected cleanly (returning None -> SOT fallback).
        // 1. Reserved ST=3.
        assert!(tile_index::parse_tlm_segments(&[vec![0, 0x30, 0, 100]], 10, 200, 4).is_none());
        // 2. Reserved low bits set in Stlm.
        assert!(tile_index::parse_tlm_segments(&[vec![0, 0x41, 0, 0, 0, 100]], 10, 200, 4).is_none());
        // 3. Duplicate Ztlm.
        let s0 = build_tlm_marker(0, 2, 1, &[(0, 100)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[s0.clone(), s0], 10, 300, 4).is_none());
        // 4. Truncated entry.
        assert!(tile_index::parse_tlm_segments(&[vec![0, 0x60, 0, 0, 0]], 10, 300, 4).is_none());
        // 5. Ptlm < 12.
        let short_ptlm = build_tlm_marker(0, 2, 1, &[(0, 11)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[short_ptlm], 10, 300, 4).is_none());
        // 6. Tile index out of range.
        let bad_tile = build_tlm_marker(0, 2, 1, &[(4, 100)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[bad_tile], 10, 300, 4).is_none());
        // 7. Length past codestream end.
        let overflow = build_tlm_marker(0, 2, 1, &[(0, 500)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[overflow], 10, 300, 4).is_none());
        // 8. Zero padding followed by non-zero entry.
        let mid_zero = build_tlm_marker(0, 2, 1, &[(0, 100), (0, 0), (1, 100)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[mid_zero], 10, 300, 4).is_none());
        // 9. Zero padding that stops well short of codestream_end.
        let early_zero = build_tlm_marker(0, 2, 1, &[(0, 100), (0, 0)])[4..].to_vec();
        assert!(tile_index::parse_tlm_segments(&[early_zero], 10, 500, 4).is_none());
    }

    #[test]
    fn tile_subset_handles_multi_tile_part_psot_zero_j2k_and_corrupt_tlm() {
        let (w, h) = (512, 512);
        let pixels = noisy_u16_pixels(w, h);
        let opts = EncodingOptions::from_creation_options(&[]).unwrap();
        let comp = [Component { precision: 16, signed: false, data: pixels.clone() }];
        // 4x4 = 16 tiles of 128x128, split into multiple tile-parts per tile by resolution ('R'),
        // then interleaved so tile-parts of each tile are non-adjacent in the codestream.
        let j2k_multi = codec::encode_with_tiling(w, h, &comp, false, &opts, Some((128, 128)), Some(b'R')).unwrap();
        let j2k_interleaved = strip_tlm_markers(&interleave_tile_parts(&j2k_multi));
        let (_, parts) = scan_j2k_tile_parts(&j2k_interleaved);
        assert!(parts.len() > 16, "expected multiple tile-parts per tile, got {}", parts.len());

        // Test plain interleaved multi-tile-part J2K, with TNsot=0, with TLM (ST=1 SP=0, ST=2 SP=1,
        // multi-segment), wrapped in JP2, with Psot=0 on the last tile-part, and with a corrupt TLM.
        let j2k_psot0 = set_last_psot_zero(&j2k_interleaved);
        let j2k_tnsot0 = clear_tnsot(&j2k_interleaved);
        let j2k_tlm_s1_p0 = j2k_with_tlm(&j2k_interleaved, 1, 0, 2);
        let j2k_tlm_s2_p1 = j2k_with_tlm(&j2k_interleaved, 2, 1, 3);
        let j2k_tlm_psot0 = {
            let with_tlm = j2k_with_tlm(&j2k_interleaved, 2, 1, 1);
            set_last_psot_zero(&with_tlm)
        };
        let j2k_corrupt_tlm = {
            // Structurally valid TLM (accepted by openjp2 header reader) with wrong lengths/indices.
            let (first_sot, tp) = scan_j2k_tile_parts(&j2k_interleaved);
            let mut entries: Vec<(u16, u32)> = tp.iter().map(|&(t, _, l)| (t, l)).collect();
            // Shift first two lengths so subsequent offsets point into the middle of tile data.
            entries[0].1 += 17;
            entries[1].1 -= 17;
            let tlm = build_tlm_marker(0, 2, 1, &entries);
            let mut out = Vec::with_capacity(j2k_interleaved.len() + tlm.len());
            out.extend_from_slice(&j2k_interleaved[..first_sot]);
            out.extend_from_slice(&tlm);
            out.extend_from_slice(&j2k_interleaved[first_sot..]);
            out
        };

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("interleaved.j2k", j2k_interleaved.clone()),
            ("interleaved_tnsot0.j2k", j2k_tnsot0),
            ("interleaved_psot0.j2k", j2k_psot0),
            ("interleaved_tlm_st1_sp0.j2k", j2k_tlm_s1_p0),
            ("interleaved_tlm_st2_sp1.jp2", wrap_jp2(w, h, 16, false, &j2k_tlm_s2_p1)),
            ("interleaved_tlm_psot0.jp2", wrap_jp2(w, h, 16, false, &j2k_tlm_psot0)),
            ("corrupt_tlm.jp2", wrap_jp2(w, h, 16, false, &j2k_corrupt_tlm)),
        ];

        let windows = [
            (0, 0, 64, 64),       // first tile
            (384, 384, 128, 128), // last tile
            (100, 100, 60, 60),   // 2x2 tiles spanning boundary
            (256, 0, 128, 128),   // top row, tile 2
        ];
        for (label, bytes) in cases {
            let mut lazy = open_lazy_bytes(bytes).unwrap();
            for &(x, y, ww, wh) in &windows {
                let got = lazy.read_window(crate::Window::new(x, y, ww, wh), &Default::default()).unwrap();
                let expected = cut_window_u16(&pixels, w, x, y, ww, wh);
                assert_eq!(got.raster.data_u16().unwrap(), expected.as_slice(), "{label} window ({x},{y},{ww},{wh})");
            }
        }
    }

    #[cfg(remote)]
    fn parse_range_header(header: &Option<String>, total_len: usize) -> (u64, u64) {
        match header.as_deref() {
            Some(s) if s.starts_with("bytes=") => {
                let (a, b) = s["bytes=".len()..].split_once('-').unwrap();
                let start: u64 = a.parse().unwrap();
                let end: u64 = if b.is_empty() { (total_len - 1) as u64 } else { b.parse::<u64>().unwrap().min((total_len - 1) as u64) };
                (start, end - start + 1)
            }
            _ => (0, total_len as u64),
        }
    }

    /// Verifies that over HTTP range requests:
    /// - Opening a tiled JP2 takes 1 request (16 KiB).
    /// - Without TLM: reading a window in tile 0 stops after tile 0 (does not touch tiles 1..15);
    ///   reading a middle tile stops after that tile; subsequent reads reuse cached offsets.
    /// - With TLM (ST=0/1/2, SP=1, multi-segment): reading tile 0 OR the last tile takes 1 range
    ///   request, seeking directly to that tile without fetching unrelated tiles.
    /// - Multi-tile-part tiles, Psot==0, overviews, raw J2K, and corrupt TLM all work over HTTP.
    #[cfg(remote)]
    #[test]
    fn http_windowed_reads_fetch_only_needed_tiles_with_and_without_tlm() {
        let _guard = crate::http::cache_test_guard();
        // 1024x1024 u16 with 256x256 tiles = 16 tiles (~130 KiB each, ~8 HTTP blocks per tile).
        let (w, h, tile) = (1024, 1024, 256);
        let pixels = noisy_u16_pixels(w, h);
        let opts = EncodingOptions::from_creation_options(&[]).unwrap();
        let comp = [Component { precision: 16, signed: false, data: pixels.clone() }];
        let j2k_plain = codec::encode_with_tiling(w, h, &comp, false, &opts, Some((tile, tile)), None).unwrap();
        let (_, j2k_parts) = scan_j2k_tile_parts(&j2k_plain);
        assert_eq!(j2k_parts.len(), 16);

        let jp2_plain = wrap_jp2(w, h, 16, false, &j2k_plain);
        let jp2_header_len = jp2_plain.len() - j2k_plain.len();
        let tile1_offset_plain = (jp2_header_len + j2k_parts[1].1) as u64;
        let tile5_offset_plain = (jp2_header_len + j2k_parts[5].1) as u64;
        let tile6_offset_plain = (jp2_header_len + j2k_parts[6].1) as u64;

        type RangeSnapshot<'a> = &'a dyn Fn() -> Vec<(u64, u64)>;
        let measure = |bytes: Vec<u8>, name: &str, f: &dyn Fn(&mut crate::LazyRaster, RangeSnapshot<'_>)| {
            crate::http::clear_cache();
            let total = bytes.len();
            let (base, log) = crate::http::test_server(bytes);
            let url = format!("{base}/{name}");
            let snapshot = || -> Vec<(u64, u64)> { log.lock().unwrap().iter().map(|h| parse_range_header(h, total)).collect() };
            let mut lazy = crate::open_raster_lazy(&url).unwrap();
            f(&mut lazy, &snapshot);
        };

        // 1. Plain tiled JP2 (NO TLM): first tile fetches only tile 0, never touches tiles 1..15.
        measure(jp2_plain, "tiled.jp2", &|lazy, snap| {
            let open_reqs = snap();
            assert_eq!(open_reqs.len(), 1, "open should take 1 HTTP request, got {open_reqs:?}");
            let got = lazy.read_window(crate::Window::new(0, 0, 64, 64), &Default::default()).unwrap();
            assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, 0, 0, 64, 64).as_slice());
            let read_reqs = &snap()[open_reqs.len()..];
            assert_eq!(read_reqs.len(), 1, "first tile read without TLM should take 1 HTTP request, got {read_reqs:?}");
            let max_end = read_reqs.iter().map(|(o, l)| o + l).max().unwrap();
            assert!(
                max_end <= tile1_offset_plain.next_multiple_of(16_384),
                "first tile read fetched past tile 0: max_end={max_end}, tile1={tile1_offset_plain}"
            );

            // Second read in tile 0 hits HTTP cache: 0 additional requests.
            let before = snap().len();
            let got2 = lazy.read_window(crate::Window::new(128, 128, 64, 64), &Default::default()).unwrap();
            assert_eq!(got2.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, 128, 128, 64, 64).as_slice());
            assert_eq!(snap().len(), before, "second read in same tile should use cache");

            // Reading tile 5 (col=1, row=1) scans SOTs 1..=5 only and stops before tile 6.
            let before = snap().len();
            let got5 = lazy.read_window(crate::Window::new(256, 256, 64, 64), &Default::default()).unwrap();
            assert_eq!(got5.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, 256, 256, 64, 64).as_slice());
            let tile5_reqs = &snap()[before..];
            let max_end5 = tile5_reqs.iter().map(|(o, l)| o + l).max().unwrap();
            assert!(
                max_end5 <= tile6_offset_plain.next_multiple_of(16_384),
                "tile 5 read fetched past tile 5: max_end={max_end5}, tile6={tile6_offset_plain}"
            );
            assert!(max_end5 >= tile5_offset_plain);
        });

        // 2. Tiled JP2 WITH TLM (test ST=0, ST=1, ST=2 and multiple TLM segments):
        //    BOTH first tile AND last tile take 1 HTTP request.
        for (st, chunks) in [(0u8, 1usize), (1, 1), (2, 2)] {
            let j2k_tlm = j2k_with_tlm(&j2k_plain, st, 1, chunks);
            let jp2_tlm = wrap_jp2(w, h, 16, false, &j2k_tlm);
            let (_, tlm_parts) = scan_j2k_tile_parts(&j2k_tlm);
            let hdr_len = jp2_tlm.len() - j2k_tlm.len();
            let last_tile_off = (hdr_len + tlm_parts[15].1) as u64;
            let tile1_off = (hdr_len + tlm_parts[1].1) as u64;

            // Window in LAST tile (tile 15) as the very first read after open.
            measure(jp2_tlm.clone(), &format!("tlm_st{st}_last.jp2"), &|lazy, snap| {
                let open_reqs = snap();
                assert_eq!(open_reqs.len(), 1, "st={st}: open should take 1 request");
                let got = lazy.read_window(crate::Window::new(w - 64, h - 64, 64, 64), &Default::default()).unwrap();
                assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, w - 64, h - 64, 64, 64).as_slice());
                let read_reqs = &snap()[open_reqs.len()..];
                assert_eq!(read_reqs.len(), 1, "st={st}: last tile with TLM should take 1 HTTP request, got {read_reqs:?}");
                assert!(
                    read_reqs[0].0 >= (last_tile_off / 16_384) * 16_384,
                    "st={st}: last tile read fetched earlier tiles: req={:?}, last_tile_off={last_tile_off}",
                    read_reqs[0]
                );
            });

            // Window in FIRST tile (tile 0) as the very first read after open.
            measure(jp2_tlm.clone(), &format!("tlm_st{st}_first.jp2"), &|lazy, snap| {
                let open_reqs = snap();
                assert_eq!(open_reqs.len(), 1);
                let got = lazy.read_window(crate::Window::new(0, 0, 64, 64), &Default::default()).unwrap();
                assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, 0, 0, 64, 64).as_slice());
                let read_reqs = &snap()[open_reqs.len()..];
                assert_eq!(read_reqs.len(), 1, "st={st}: first tile with TLM should take 1 HTTP request, got {read_reqs:?}");
                let max_end = read_reqs.iter().map(|(o, l)| o + l).max().unwrap();
                assert!(max_end <= tile1_off.next_multiple_of(16_384));
            });

            // Overview (reduce = 1) read in LAST tile with TLM: 1 HTTP request, matches local decode.
            let local_ovr = open_lazy_bytes(jp2_tlm.clone())
                .unwrap()
                .read_window(
                    crate::Window::new(w / 2 - 32, h / 2 - 32, 32, 32),
                    &crate::WindowOptions { overview: Some(0), ..Default::default() },
                )
                .unwrap();
            measure(jp2_tlm, &format!("tlm_st{st}_ovr.jp2"), &|lazy, snap| {
                let open_reqs = snap().len();
                let got = lazy
                    .read_window(
                        crate::Window::new(w / 2 - 32, h / 2 - 32, 32, 32),
                        &crate::WindowOptions { overview: Some(0), ..Default::default() },
                    )
                    .unwrap();
                assert_eq!(got.raster.data_u16().unwrap(), local_ovr.raster.data_u16().unwrap());
                let read_reqs = &snap()[open_reqs..];
                assert_eq!(read_reqs.len(), 1, "st={st}: overview in last tile with TLM should take 1 HTTP request, got {read_reqs:?}");
            });
        }

        // 3. Raw .j2k codestream with TLM over HTTP: last tile takes 1 HTTP request.
        let j2k_tlm = j2k_with_tlm(&j2k_plain, 2, 1, 1);
        measure(j2k_tlm, "tiled_tlm.j2k", &|lazy, snap| {
            let open_reqs = snap().len();
            assert_eq!(open_reqs, 1);
            let got = lazy.read_window(crate::Window::new(w - 64, h - 64, 64, 64), &Default::default()).unwrap();
            assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, w - 64, h - 64, 64, 64).as_slice());
            let read_reqs = &snap()[open_reqs..];
            assert_eq!(read_reqs.len(), 1, "raw .j2k last tile with TLM should take 1 request, got {read_reqs:?}");
        });

        // 4. Psot == 0 on last tile with TLM over HTTP: last tile takes 1 HTTP request and decodes cleanly.
        let jp2_tlm_psot0 = wrap_jp2(w, h, 16, false, &set_last_psot_zero(&j2k_with_tlm(&j2k_plain, 2, 1, 1)));
        measure(jp2_tlm_psot0, "tiled_tlm_psot0.jp2", &|lazy, snap| {
            let open_reqs = snap().len();
            let got = lazy.read_window(crate::Window::new(w - 64, h - 64, 64, 64), &Default::default()).unwrap();
            assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, w - 64, h - 64, 64, 64).as_slice());
            let read_reqs = &snap()[open_reqs..];
            assert_eq!(read_reqs.len(), 1, "Psot==0 last tile with TLM should take 1 request, got {read_reqs:?}");
        });

        // 5. Multi-tile window (bottom-right 2x2 tiles: tiles 10, 11, 14, 15) WITH TLM:
        //    fetches only tiles 10..11 and 14..15 (<=2 coalesced ranges, never touching tiles 0..9).
        let j2k_tlm_m = j2k_with_tlm(&j2k_plain, 2, 1, 1);
        let jp2_tlm_multi = wrap_jp2(w, h, 16, false, &j2k_tlm_m);
        let (_, tlm_parts_m) = scan_j2k_tile_parts(&j2k_tlm_m);
        let hdr_len_m = jp2_tlm_multi.len() - j2k_tlm_m.len();
        let tile10_off = (hdr_len_m + tlm_parts_m[10].1) as u64;
        measure(jp2_tlm_multi, "tiled_tlm_2x2.jp2", &|lazy, snap| {
            let open_reqs = snap().len();
            let got = lazy.read_window(crate::Window::new(700, 700, 128, 128), &Default::default()).unwrap();
            assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, 700, 700, 128, 128).as_slice());
            let read_reqs = &snap()[open_reqs..];
            assert!(read_reqs.len() <= 2, "2x2 corner window with TLM should coalesce into <=2 requests, got {read_reqs:?}");
            assert!(
                read_reqs.iter().all(|(o, _)| *o >= (tile10_off / 16_384) * 16_384),
                "2x2 corner window fetched earlier tiles: reqs={read_reqs:?}, tile10={tile10_off}"
            );
        });

        // 6. Corrupt TLM over HTTP gracefully falls back to SOT scanning and returns exact pixels.
        let jp2_corrupt_tlm = {
            let (first_sot, tp) = scan_j2k_tile_parts(&j2k_plain);
            let mut entries: Vec<(u16, u32)> = tp.iter().map(|&(t, _, l)| (t, l)).collect();
            entries[0].1 += 23;
            entries[1].1 -= 23;
            let tlm = build_tlm_marker(0, 2, 1, &entries);
            let mut j2k_bad = Vec::with_capacity(j2k_plain.len() + tlm.len());
            j2k_bad.extend_from_slice(&j2k_plain[..first_sot]);
            j2k_bad.extend_from_slice(&tlm);
            j2k_bad.extend_from_slice(&j2k_plain[first_sot..]);
            wrap_jp2(w, h, 16, false, &j2k_bad)
        };
        measure(jp2_corrupt_tlm, "corrupt_tlm.jp2", &|lazy, _snap| {
            let got = lazy.read_window(crate::Window::new(w - 64, h - 64, 64, 64), &Default::default()).unwrap();
            assert_eq!(got.raster.data_u16().unwrap(), cut_window_u16(&pixels, w, w - 64, h - 64, 64, 64).as_slice());
        });

        // 7. Tiled paletted JP2 (pclr + cmap) over HTTP: open probe + tile 0 read never scan later tiles.
        let (pw, ph) = (512, 512);
        let idx_pixels: Vec<i32> = (0..pw * ph).map(|i| ((i * 73 + i / pw * 19) % 256) as i32).collect();
        let j2k_pal = codec::encode_with_tiling(
            pw,
            ph,
            &[Component { precision: 8, signed: false, data: idx_pixels.clone() }],
            false,
            &opts,
            Some((128, 128)),
            None,
        )
        .unwrap();
        let jp2_pal = {
            let mut out = Vec::new();
            let put = |dst: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]| {
                dst.extend(((payload.len() + 8) as u32).to_be_bytes());
                dst.extend(kind);
                dst.extend(payload);
            };
            let base = wrap_jp2(pw, ph, 8, false, &j2k_pal);
            let mut pclr = vec![0x01, 0x00, 3, 7, 7, 7]; // 256 entries, 3x 8-bit unsigned
            for entry in 0..256u16 {
                pclr.push(entry as u8);
                pclr.push((255 - entry) as u8);
                pclr.push(((entry * 3) & 0xff) as u8);
            }
            let cmap = [0u8, 0, 1, 0, 0, 0, 1, 1, 0, 0, 1, 2];
            for (kind, payload) in boxes(&base) {
                let mut p = payload.to_vec();
                if kind == *b"jp2h" {
                    put(&mut p, b"pclr", &pclr);
                    put(&mut p, b"cmap", &cmap);
                }
                put(&mut out, &kind, &p);
            }
            out
        };
        let pal_total = jp2_pal.len() as u64;
        measure(jp2_pal, "paletted_tiled.jp2", &|lazy, snap| {
            let open_reqs = snap();
            let max_open = open_reqs.iter().map(|(o, l)| o + l).max().unwrap();
            // Opening probes pixel (0, 0) in tile 0 and must not walk to the end of the 16-tile file.
            assert!(max_open < pal_total / 2, "paletted JP2 open probed past tile 0: max_open={max_open} of {pal_total}");
            let got = lazy.read_window(crate::Window::new(0, 0, 32, 32), &Default::default()).unwrap();
            assert_eq!(got.raster.bands, 3);
            let data = got.raster.data_u8().unwrap();
            for row in 0..32 {
                for col in 0..32 {
                    let v = idx_pixels[row * pw + col] as u8;
                    assert_eq!(data[row * 32 + col], v);
                    assert_eq!(data[32 * 32 + row * 32 + col], 255 - v);
                    assert_eq!(data[2 * 32 * 32 + row * 32 + col], v.wrapping_mul(3));
                }
            }
        });
    }
}
