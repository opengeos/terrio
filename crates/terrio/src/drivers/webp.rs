// Written to match the behavior of:
//   GDAL v3.12.1:
//     frmts/webp/webpdataset.cpp
// No code is translated from these sources.

//! WebP rasters, read and written as GDAL's WEBP driver reads and writes them (`WEBPDataset` in
//! `frmts/webp/webpdataset.cpp`, GDAL 3.13.3), with lossless output by default.
//!
//! Writing takes 3 (RGB) or 4 (RGBA, the fourth band as alpha) Byte bands of at most 16383 x 16383
//! pixels. Without lossy options, `image-webp` writes exact samples including transparent RGB.
//! `LOSSLESS=NO`, or `QUALITY` without `LOSSLESS=YES`, selects the workspace's pure Rust VP8
//! encoder. QUALITY ranges from 0 to 100 (default 75); alpha is stored exactly in an ALPH chunk.
//! Its rate/distortion tradeoff differs from GDAL's libwebp: equal quality settings do not
//! imply equal bytes, size or PSNR.
//! QUALITY must be a complete number, allowing surrounding whitespace; malformed text is
//! refused rather than interpreted as zero. NaN retains the historical default of 75.
//! `LOSSLESS` accepts YES/NO, TRUE/FALSE, ON/OFF and 1/0 (case-insensitive); other values
//! are argument errors, like GeoTIFF's WEBP_LOSSLESS. This is stricter than GDAL's boolean parser.
//! Only validation is shared with GeoTIFF: standalone WebP defaults to lossless, while
//! GeoTIFF WebP tiles default to lossy. Whitespace around LOSSLESS is ignored.
//!
//! - `EXACT` is checked as GDAL checks it (0 or 1) and has no effect: terrio always keeps the RGB
//!   values under fully transparent pixels in lossless output, as GDAL does with `EXACT=1`. With GDAL's default,
//!   `EXACT=0`, libwebp replaces them with values of its own choosing (0 in some files, the
//!   neighbours' prediction in others), so only the visible pixels and the alpha band are GDAL's
//!   `LOSSLESS=YES` pixels there.
//! - An alpha band that is opaque everywhere is not written, as libwebp leaves it out: the file
//!   reads back as 3 bands, in GDAL as in terrio.
//! - The other creation options (`PRESET`, `METHOD`, `TARGETSIZE`...) tune the lossy encoder and
//!   are ignored.
//!
//! The georeferencing goes to a world file (`.wld`) and the CRS to a `.aux.xml` sidecar, as terrio
//! writes PNG and JPEG files. Reading gives 3 bands, or 4 when the image has an alpha channel
//! (Red, Green, Blue, Alpha), lossless and lossy files alike, with GDAL's
//! `COMPRESSION_REVERSIBILITY` and a world file (`.wld`, `.wpw` or `.webpw`) for the georeferencing.

use super::common;
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::raster::Raster;
use crate::raster::RasterData;
use crate::{BandMetadata, Error, RasterDataset, Result};
use std::path::Path;

pub(crate) mod decode;
mod vp8;

/// The largest width and height GDAL's WEBP driver writes.
const MAX_SIZE: usize = 16383;

fn webp_err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("{}: {e}", path.display()))
}

/// The first value of a creation option (case-insensitive key), as GDAL's `CSLFetchNameValue`.
fn option<'a>(options: &'a [(String, String)], key: &str) -> Option<&'a str> {
    options.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// Encodes a raster as a lossless or lossy WebP file, as GDAL's `WEBPDataset::CreateCopy` checks and
/// imports it (see the module documentation for the options).
pub(crate) fn encode(r: &Raster, options: &[(String, String)]) -> Result<Vec<u8>> {
    encode_with_bands(r, options).map(|(bytes, _)| bytes)
}

/// Encodes a raster as WebP and returns the encoded bytes alongside the actual number of bands
/// written (3 when a fourth alpha band is opaque everywhere and omitted, matching libwebp).
fn encode_with_bands(r: &Raster, options: &[(String, String)]) -> Result<(Vec<u8>, usize)> {
    if !matches!(r.bands, 3 | 4) {
        return Err(Error::Unsupported(format!("WEBP driver doesn't support {} bands. Must be 3 (RGB) or 4 (RGBA) bands.", r.bands)));
    }
    let RasterData::U8(v) = &r.data else {
        // GDAL 3.13 renamed the type in this message (`GDT_Byte` to `GDT_UInt8` in its source).
        let only = match crate::ops::warp::KernelVersion::configured() {
            crate::ops::warp::KernelVersion::Gdal312 => "Only eight bit byte bands supported.",
            crate::ops::warp::KernelVersion::Gdal313 => "Only UInt8 bands supported.",
        };
        return Err(Error::Unsupported(format!(
            "WEBP driver doesn't support data type {}. {only}",
            crate::info::gdal_type_name(r.data_type)
        )));
    };
    if r.cols > MAX_SIZE || r.rows > MAX_SIZE {
        return Err(Error::Unsupported("WEBP maximum image dimensions are 16383 x 16383.".into()));
    }
    let mut quality = 75.0;
    if let Some(q) = option(options, "QUALITY") {
        // Unlike CPLAtof, refuse malformed text instead of silently choosing zero.
        // NaN passes GDAL's check too and keeps its historical default below.
        quality = q.trim().parse::<f64>().map_err(|_| Error::InvalidArgument(format!("QUALITY={q} is not a legal value.")))?;
        #[allow(clippy::manual_range_contains, reason = "`!(0.0..=100.0).contains` would refuse a NaN QUALITY, which GDAL accepts")]
        if quality < 0.0 || quality > 100.0 {
            return Err(Error::InvalidArgument(format!("QUALITY={q} is not a legal value.")));
        }
    }
    if let Some(e) = option(options, "EXACT")
        && !matches!(crate::ops::dem::atoi(e), 0 | 1)
    {
        return Err(Error::InvalidArgument(format!("EXACT={e} is not a legal value.")));
    }
    let lossless = match option(options, "LOSSLESS").map(str::trim) {
        Some(value) => {
            crate::config::parse_bool(value).ok_or_else(|| Error::InvalidArgument(format!("LOSSLESS={value} is not a legal value.")))?
        }
        None => option(options, "QUALITY").is_none(),
    };
    let n = r.cols * r.rows;
    let alpha = (r.bands == 4).then(|| &v[3 * n..4 * n]);
    // libwebp writes an alpha channel only when a pixel is not opaque (`WebPPictureHasTransparency`).
    let alpha = alpha.filter(|a| a.iter().any(|&x| x != 255));
    let channels = if alpha.is_some() || !lossless { 4 } else { 3 };
    let mut pixels = fallible::filled(fallible::len(&[n, channels], "the WEBP image")?, 0u8, "the WEBP image")?;
    for (i, px) in pixels.chunks_exact_mut(channels).enumerate() {
        px[..3].copy_from_slice(&[v[i], v[n + i], v[2 * n + i]]);
        if channels == 4 {
            px[3] = alpha.map_or(255, |a| a[i]);
        }
    }
    let written_bands = if alpha.is_some() { 4 } else { 3 };
    if !lossless {
        // Preserve the historical acceptance of NaN QUALITY with the default quality.
        let bytes = encode_lossy(pixels, r.cols, r.rows, if quality.is_nan() { 75.0 } else { quality as f32 })?;
        return Ok((bytes, written_bands));
    }
    let color = if channels == 4 { image_webp::ColorType::Rgba8 } else { image_webp::ColorType::Rgb8 };
    let mut out = Vec::new();
    image_webp::WebPEncoder::new(&mut out)
        .encode(&pixels, r.cols as u32, r.rows as u32, color)
        .map_err(|e| Error::InvalidData(format!("WebP: {e}")))?;
    Ok((out, written_bands))
}

/// Writes a WebP file, its world file and its CRS sidecar (with the nodata value, which
/// GDAL keeps in its `.aux.xml` too).
pub(crate) fn write(
    r: &Raster,
    nodata: Option<f64>,
    path: &Path,
    options: &[(String, String)],
    band_metadata: &[BandMetadata],
) -> Result<()> {
    let (bytes, written_bands) = encode_with_bands(r, options)?;
    let georeferenced = common::georeferenced(options);
    common::write_replacing(path, bytes)?;
    super::world_file::remove_stale_world_file(r, path, georeferenced)?;
    super::world_file::write_world_file(r, path, georeferenced)?;
    let band_metadata = &band_metadata[..band_metadata.len().min(written_bands)];
    common::write_pam_with_bands(path, Some(&r.crs), nodata, written_bands, &r.metadata, band_metadata, &[])
}

/// Encodes opaque RGB with VP8 and keeps any transparency in a separate ALPH chunk.
/// Shared by standalone WebP files and GeoTIFF WebP tiles; GDAL 3.13.3 can read both.
pub(crate) fn encode_lossy(mut rgba: Vec<u8>, width: usize, height: usize, quality: f32) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE {
        return Err(Error::InvalidArgument("WebP dimensions must be between 1 and 16383".into()));
    }
    if rgba.len() != width * height * 4 {
        return Err(Error::InvalidData("WebP RGBA buffer length differs from image dimensions".into()));
    }
    let alpha = rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255).then(|| {
        rgba.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .map(|p| {
                let a = p[3];
                p[3] = 255;
                a
            })
            .collect::<Vec<_>>()
    });
    let image = webp_rust::ImageBuffer { width, height, rgba };
    let encoded = vp8::encode(&image, quality).map_err(|error| Error::InvalidData(format!("WebP: {error}")))?;
    drop(image);

    let Some(alpha) = alpha else { return Ok(encoded) };
    if encoded.get(..4) != Some(b"RIFF") || encoded.get(8..16) != Some(b"WEBPVP8 ") {
        return Err(Error::InvalidData("WebP encoder did not return a simple VP8 container".into()));
    }
    let mut body = b"WEBP".to_vec();
    let mut append = |tag: &[u8; 4], payload: &[u8]| {
        body.extend_from_slice(tag);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if !payload.len().is_multiple_of(2) {
            body.push(0);
        }
    };
    let mut extended = vec![0x10, 0, 0, 0];
    extended.extend_from_slice(&((width - 1) as u32).to_le_bytes()[..3]);
    extended.extend_from_slice(&((height - 1) as u32).to_le_bytes()[..3]);
    append(b"VP8X", &extended);
    let alpha_chunk = encode_alpha(&alpha, width, height)?;
    append(b"ALPH", &alpha_chunk);
    body.extend_from_slice(&encoded[12..]);
    let mut output = b"RIFF".to_vec();
    output.extend_from_slice(&(body.len() as u32).to_le_bytes());
    output.extend_from_slice(&body);
    Ok(output)
}

/// WebP's ALPH method 1 stores the lossless green plane without the five-byte VP8L header.
/// A grayscale VP8L has that same green plane. Keep raw alpha when it is smaller.
/// See https://developers.google.com/speed/webp/docs/riff_container#alpha; GDAL 3.13.3 decodes both.
fn encode_alpha(alpha: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let mut encoded = Vec::new();
    image_webp::WebPEncoder::new(&mut encoded)
        .encode(alpha, width as u32, height as u32, image_webp::ColorType::L8)
        .map_err(|e| Error::InvalidData(format!("WebP alpha: {e}")))?;
    if encoded.get(8..16) != Some(b"WEBPVP8L") || encoded.get(20) != Some(&0x2f) {
        return Err(Error::InvalidData("WebP alpha encoder did not return a simple VP8L container".into()));
    }
    let length = u32::from_le_bytes(encoded[16..20].try_into().unwrap()) as usize;
    let compressed = encoded.get(25..20 + length).ok_or_else(|| Error::InvalidData("truncated WebP alpha payload".into()))?;
    let (method, data) = if compressed.len() < alpha.len() { (1, compressed) } else { (0, alpha) };
    let mut chunk = Vec::with_capacity(1 + data.len());
    chunk.push(method);
    chunk.extend_from_slice(data);
    Ok(chunk)
}

/// Verifies embedded VP8, VP8L, and ANMF frame headers (including sub-chunks inside ANMF)
/// stay within the declared WebP canvas dimensions before `image-webp` allocates frame planes.
pub(crate) fn validate_frames(b: &[u8], canvas_w: u32, canvas_h: u32) -> Result<()> {
    validate_chunks(b.get(12..).unwrap_or(&[]), canvas_w, canvas_h, true)
}

fn validate_chunks(chunks: &[u8], canvas_w: u32, canvas_h: u32, allow_anmf: bool) -> Result<()> {
    let mut off = 0usize;
    while off + 8 <= chunks.len() {
        let tag = &chunks[off..off + 4];
        let len = u32::from_le_bytes([chunks[off + 4], chunks[off + 5], chunks[off + 6], chunks[off + 7]]) as usize;
        let Some(end) = off.checked_add(8).and_then(|s| s.checked_add(len)) else {
            return Err(Error::InvalidData("tile image: WebP chunk length overflows".into()));
        };
        if end > chunks.len() {
            break;
        }
        let payload = &chunks[off + 8..end];
        let check = |fw: u32, fh: u32| -> Result<()> {
            if fw == 0 || fh == 0 || fw > canvas_w || fh > canvas_h {
                return Err(Error::ResourceLimit(format!(
                    "tile image: WebP embedded frame {fw}x{fh} exceeds canvas {canvas_w}x{canvas_h}"
                )));
            }
            Ok(())
        };
        match tag {
            b"VP8 " if payload.len() >= 10 && payload[3..6] == [0x9d, 0x01, 0x2a] => {
                let fw = u32::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3fff);
                let fh = u32::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3fff);
                check(fw, fh)?;
            }
            b"VP8L" if payload.len() >= 5 && payload[0] == 0x2f => {
                let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
                check((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)?;
            }
            b"ANMF" if allow_anmf && payload.len() >= 16 => {
                let fw = (u32::from(payload[6]) | (u32::from(payload[7]) << 8) | (u32::from(payload[8]) << 16)) + 1;
                let fh = (u32::from(payload[9]) | (u32::from(payload[10]) << 8) | (u32::from(payload[11]) << 16)) + 1;
                check(fw, fh)?;
                validate_chunks(&payload[16..], canvas_w, canvas_h, false)?;
            }
            _ => {}
        }
        let padded = len.saturating_add(len & 1);
        let Some(next) = off.checked_add(8).and_then(|s| s.checked_add(padded)) else {
            break;
        };
        off = next;
    }
    Ok(())
}

/// Reads a WebP file, lossless or lossy, as GDAL's WEBP driver reads it.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let bytes = std::fs::read(path)?;
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes.as_slice())).map_err(|e| webp_err(path, e))?;
    let (w, h) = decoder.dimensions();
    let (cols, rows) = (w as usize, h as usize);
    let bands = if decoder.has_alpha() { 4 } else { 3 };
    // What the header declares, before the image is decoded (see `crate::declared`).
    crate::declared::check(cols, rows, bands, crate::raster::DataType::U8, false)?;
    let lossy = decoder.is_lossy();
    // The sizes come from the header: allocated fallibly.
    let size = decoder.output_buffer_size().ok_or_else(|| webp_err(path, "image too large"))?;
    let mut buf = fallible::filled(size, 0u8, "the WEBP image")?;
    decode::read_image(&bytes, &mut decoder, &mut buf).map_err(|e| webp_err(path, e))?;
    let n = cols * rows;
    let mut data = fallible::filled(fallible::len(&[n, bands], "the WEBP raster")?, 0u8, "the WEBP raster")?;
    for (i, px) in buf.chunks_exact(bands).enumerate() {
        for (b, value) in px.iter().enumerate() {
            data[b * n + i] = *value;
        }
    }
    let gt = super::world_file::read_world_file(path);
    let raster =
        common::make_raster(cols, rows, bands, RasterData::U8(data), gt.unwrap_or(common::NO_GEOTRANSFORM), Default::default(), None)?;
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::WEBP, false);
    ds.geotransform_present = Some(gt.is_some());
    // `WEBPRasterBand::GetColorInterpretation`.
    ds.band_metadata = ["Red", "Green", "Blue", "Alpha"][..bands]
        .iter()
        .map(|c| BandMetadata { color_interp: Some(c.to_string()), ..Default::default() })
        .collect();
    let reversibility = if lossy { "LOSSY" } else { "LOSSLESS" };
    ds.metadata_domains = vec![(None, "IMAGE_STRUCTURE".into(), vec![("COMPRESSION_REVERSIBILITY".into(), reversibility.into())])];
    Ok(ds)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raster of `bands` Byte bands, `cols` x `rows`, from band-major values.
    fn raster(cols: usize, rows: usize, bands: usize, v: Vec<u8>) -> Raster {
        common::make_raster(cols, rows, bands, RasterData::U8(v), common::NO_GEOTRANSFORM, Default::default(), None).unwrap()
    }

    /// Decodes WebP bytes to interleaved samples and whether they have alpha.
    fn decode(bytes: &[u8]) -> (Vec<u8>, bool) {
        let mut d = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).unwrap();
        let mut buf = vec![0u8; d.output_buffer_size().unwrap()];
        d.read_image(&mut buf).unwrap();
        (buf, d.has_alpha())
    }

    fn co(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn lossy_quality_changes_pixels_but_keeps_alpha() {
        let n = 32 * 32;
        let values: Vec<u8> = (0..4 * n).map(|i| ((i * 31 + i / 32) % 256) as u8).collect();
        let r = raster(32, 32, 4, values.clone());
        let low = encode(&r, &co(&[("quality", "10")])).unwrap();
        let high = encode(&r, &co(&[("QUALITY", "90"), ("LOSSLESS", "NO")])).unwrap();
        assert_ne!(low, high);
        for bytes in [low, high] {
            assert!(bytes.windows(4).any(|w| w == b"VP8 "));
            let (pixels, alpha) = decode(&bytes);
            assert!(alpha);
            assert_eq!(pixels.as_chunks::<4>().0.iter().map(|p| p[3]).collect::<Vec<_>>(), values[3 * n..]);
            assert!(pixels.as_chunks::<4>().0.iter().enumerate().any(|(i, p)| p[..3] != [values[i], values[n + i], values[2 * n + i]]));
        }
        assert!(encode(&r, &co(&[("LOSSLESS", "maybe")])).unwrap_err().to_string().contains("LOSSLESS"));
        assert_eq!(encode(&r, &co(&[("QUALITY", "nan")])).unwrap(), encode(&r, &co(&[("QUALITY", "75")])).unwrap());
        assert!(encode_lossy(Vec::new(), 0, 1, 75.0).is_err());
        assert!(encode_lossy(Vec::new(), 1, 0, 75.0).is_err());
        assert!(encode_lossy(Vec::new(), 1, 1, 75.0).is_err());
    }

    /// Malformed quality is an argument error, even for lossless output. Unlike GDAL
    /// 3.12.1's CPLAtof, the writer must not silently interpret arbitrary text as zero.
    #[test]
    fn malformed_quality_is_refused_before_encoding() {
        let r = raster(2, 2, 3, vec![0; 12]);
        for q in ["abc", "", "high", "50abc", " ", "75.5%", "--1"] {
            for lossless in ["YES", "NO"] {
                let err = encode(&r, &co(&[("QUALITY", q), ("LOSSLESS", lossless)])).unwrap_err().to_string();
                assert!(err.contains(&format!("QUALITY={q} is not a legal value.")), "{err}");
            }
        }
    }

    #[test]
    fn alpha_compression_uses_lossless_or_raw_without_expanding_the_plane() {
        let smooth = vec![128; 1024];
        let mut state = 7u32;
        let noise: Vec<u8> = (0..1024)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        for (alpha, method) in [(smooth, 1), (noise, 0)] {
            let payload = encode_alpha(&alpha, 32, 32).unwrap();
            assert_eq!(payload[0], method);
            assert!(payload.len() <= alpha.len() + 1);
            let rgba: Vec<u8> = alpha.iter().flat_map(|a| [30, 60, 90, *a]).collect();
            let bytes = encode_lossy(rgba, 32, 32, 75.0).unwrap();
            let (decoded, has_alpha) = decode(&bytes);
            assert!(has_alpha);
            assert_eq!(decoded.as_chunks::<4>().0.iter().map(|p| p[3]).collect::<Vec<_>>(), alpha);
        }
        let r = raster(8, 8, 3, vec![10; 3 * 64]);
        assert_eq!(encode(&r, &co(&[("LOSSLESS", " YES ")])).unwrap(), encode(&r, &[]).unwrap());
    }

    /// `LOSSLESS` reads GDAL's boolean words without regard to case, after trimming; an unknown or
    /// empty value is refused, a missing one follows `QUALITY`.
    #[test]
    fn lossless_reads_gdal_words_trimmed() {
        let r = raster(8, 8, 3, vec![10; 3 * 64]);
        let lossless = encode(&r, &[]).unwrap();
        let lossy = encode(&r, &co(&[("LOSSLESS", "NO")])).unwrap();
        assert_ne!(lossless, lossy);
        for v in ["YES", "true", "On", "1", " yes\t"] {
            assert_eq!(encode(&r, &co(&[("QUALITY", "5"), ("LOSSLESS", v)])).unwrap(), lossless, "{v:?}");
        }
        for v in ["NO", "false", "Off", "0", " no "] {
            assert_eq!(encode(&r, &co(&[("LOSSLESS", v)])).unwrap(), lossy, "{v:?}");
        }
        for v in ["maybe", "", "  ", "2"] {
            let err = encode(&r, &co(&[("LOSSLESS", v)])).unwrap_err().to_string();
            assert!(err.contains(&format!("LOSSLESS={} is not a legal value.", v.trim())), "{v:?}: {err}");
        }
        assert_eq!(encode(&r, &co(&[("QUALITY", "75")])).unwrap(), encode(&r, &co(&[("QUALITY", "75"), ("LOSSLESS", "NO")])).unwrap());
    }

    /// A WebP file, not another format's bytes, holding the raster's exact RGB samples: the
    /// default lossless guarantee and the explicit override of QUALITY by LOSSLESS=YES.
    #[test]
    fn rgb_is_written_losslessly_by_default_or_when_requested() {
        let (cols, rows) = (37, 23);
        let v: Vec<u8> = (0..3 * cols * rows).map(|i| ((i * 7919) % 251) as u8).collect();
        let r = raster(cols, rows, 3, v.clone());
        for options in [vec![], co(&[("QUALITY", "5"), ("LOSSLESS", "YES")])] {
            let bytes = encode(&r, &options).unwrap();
            assert_eq!(&bytes[..4], b"RIFF", "{options:?}");
            assert_eq!(&bytes[8..16], b"WEBPVP8L", "{options:?}: a lossless bitstream");
            let (px, alpha) = decode(&bytes);
            assert!(!alpha);
            let n = cols * rows;
            let expected: Vec<u8> = (0..n).flat_map(|i| [v[i], v[n + i], v[2 * n + i]]).collect();
            assert_eq!(px, expected, "{options:?}");
        }
    }

    /// RGBA: every sample exact, the RGB under fully transparent pixels included, whatever `EXACT`
    /// says (GDAL keeps them with `EXACT=1`).
    #[test]
    fn rgba_is_written_exactly_transparent_pixels_included() {
        let (cols, rows) = (16, 16);
        let n = cols * rows;
        let mut v: Vec<u8> = (0..4 * n).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        for i in 0..n {
            v[3 * n + i] = match i % 3 {
                0 => 0,
                1 => 128,
                _ => 255,
            };
        }
        let r = raster(cols, rows, 4, v.clone());
        for options in [vec![], co(&[("EXACT", "0")]), co(&[("exact", "1")])] {
            let (px, alpha) = decode(&encode(&r, &options).unwrap());
            assert!(alpha);
            for i in 0..n {
                assert_eq!(px[4 * i..4 * i + 4], [v[i], v[n + i], v[2 * n + i], v[3 * n + i]], "pixel {i} {options:?}");
            }
        }
    }

    /// An opaque alpha band is left out, as libwebp leaves it out: GDAL reads such a file as 3
    /// bands.
    #[test]
    fn an_opaque_alpha_band_is_not_written() {
        let n = 8 * 8;
        let mut v: Vec<u8> = (0..4 * n).map(|i| (i % 256) as u8).collect();
        v[3 * n..].fill(255);
        let (px, alpha) = decode(&encode(&raster(8, 8, 4, v.clone()), &[]).unwrap());
        assert!(!alpha);
        assert_eq!(px, (0..n).flat_map(|i| [v[i], v[n + i], v[2 * n + i]]).collect::<Vec<u8>>());
    }

    /// GDAL's checks and messages (`WEBPDataset::CreateCopy`).
    #[test]
    fn refuses_what_gdal_refuses() {
        for bands in [1, 2, 5] {
            let err = encode(&raster(4, 4, bands, vec![0; 16 * bands]), &[]).unwrap_err().to_string();
            assert!(err.contains(&format!("WEBP driver doesn't support {bands} bands. Must be 3 (RGB) or 4 (RGBA) bands.")), "{err}");
        }
        let u16 = common::make_raster(4, 4, 3, RasterData::U16(vec![0; 48]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let err = encode(&u16, &[]).unwrap_err().to_string();
        let only = match crate::ops::warp::KernelVersion::configured() {
            crate::ops::warp::KernelVersion::Gdal312 => "Only eight bit byte bands supported.",
            crate::ops::warp::KernelVersion::Gdal313 => "Only UInt8 bands supported.",
        };
        assert!(err.contains(&format!("WEBP driver doesn't support data type UInt16. {only}")), "{err}");
        let err = encode(&raster(16384, 1, 3, vec![0; 3 * 16384]), &[]).unwrap_err().to_string();
        assert!(err.contains("WEBP maximum image dimensions are 16383 x 16383."), "{err}");
        assert!(encode(&raster(16383, 1, 3, vec![0; 3 * 16383]), &[]).is_ok());
        for (k, v) in [("QUALITY", "101"), ("QUALITY", "-1"), ("QUALITY", "inf"), ("EXACT", "2")] {
            let err = encode(&raster(2, 2, 3, vec![0; 12]), &co(&[(k, v)])).unwrap_err().to_string();
            assert!(err.contains(&format!("{k}={v} is not a legal value.")), "{err}");
        }
        // NaN fails neither of GDAL's two comparisons: GDAL writes the file.
        for q in ["0", "100", "75.5", "nan"] {
            assert!(encode(&raster(2, 2, 3, vec![0; 12]), &co(&[("QUALITY", q)])).is_ok(), "QUALITY={q}");
        }
    }

    /// A file written is read back with its bands, colour interpretations, reversibility and world
    /// file.
    #[test]
    fn reads_back_what_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.webp");
        let n = 5 * 3;
        let mut v: Vec<u8> = (0..4 * n).map(|i| (i * 13 % 256) as u8).collect();
        v[3 * n..].iter_mut().enumerate().for_each(|(i, a)| *a = if i % 2 == 0 { 255 } else { 77 });
        let gt = [500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0];
        let r = common::make_raster(5, 3, 4, RasterData::U8(v.clone()), gt, Default::default(), None).unwrap();
        write(&r, None, &p, &[], &[]).unwrap();
        let ds = read(&p).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows, ds.raster.bands), (5, 3, 4));
        let RasterData::U8(got) = &ds.raster.data else { panic!("Byte bands") };
        assert_eq!(got, &v);
        let interps: Vec<&str> = ds.band_metadata.iter().filter_map(|m| m.color_interp.as_deref()).collect();
        assert_eq!(interps, ["Red", "Green", "Blue", "Alpha"]);
        assert_eq!(ds.metadata_domains[0].2, vec![("COMPRESSION_REVERSIBILITY".to_string(), "LOSSLESS".to_string())]);
        assert_eq!((ds.raster.x_min, ds.raster.cell_size_x, ds.raster.y_max()), (500000.0, 10.0, 4100000.0));
    }

    /// Through the public write path, the driver chosen by name as `terrio.rio` chooses it (into
    /// a file named `.tif`, as its memory files are): the file is a WebP with the raster's pixels,
    /// and the public open path reads it back by its `.webp` name.
    #[test]
    fn the_write_path_writes_webp_and_reads_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (9, 7);
        let n = cols * rows;
        let v: Vec<u8> = (0..3 * n).map(|i| (i * 29 % 256) as u8).collect();
        let ds = RasterDataset::with_driver(raster(cols, rows, 3, v.clone()), RasterDriver::GTiff, false);
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::WEBP),
            creation_options: co(&[("QUALITY", "75"), ("LOSSLESS", "YES")]),
            ..Default::default()
        };
        let p = dir.path().join("tile.tif");
        crate::write_raster_dataset(&ds, p.to_str().unwrap(), &options).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!((&bytes[..4], &bytes[8..16]), (&b"RIFF"[..], &b"WEBPVP8L"[..]));
        assert_eq!(decode(&bytes).0, (0..n).flat_map(|i| [v[i], v[n + i], v[2 * n + i]]).collect::<Vec<u8>>());
        let q = dir.path().join("tile.webp");
        std::fs::write(&q, &bytes).unwrap();
        let back = crate::open_raster(q.to_str().unwrap()).unwrap();
        assert_eq!(back.driver, RasterDriver::WEBP);
        let RasterData::U8(got) = &back.raster.data else { panic!("Byte bands") };
        assert_eq!(got, &v);
    }

    #[test]
    fn pam_metadata_is_limited_to_encoded_bands() {
        let dir = tempfile::tempdir().unwrap();
        let n = 4 * 4;
        // Opaque 4-band RGBA is encoded as 3-band RGB: band 4 metadata must not be written to PAM.
        let mut opaque = vec![100u8; 4 * n];
        opaque[3 * n..].fill(255);
        let r_opaque = common::make_raster(4, 4, 4, RasterData::U8(opaque), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let only_b4_meta = vec![
            BandMetadata::default(),
            BandMetadata::default(),
            BandMetadata::default(),
            BandMetadata { categories: vec!["alpha_cat".into()], ..Default::default() },
        ];
        let p_opaque = dir.path().join("opaque.webp");
        write(&r_opaque, None, &p_opaque, &[], &only_b4_meta).unwrap();
        assert!(!dir.path().join("opaque.webp.aux.xml").exists());
        let ds = crate::open_raster(p_opaque.to_str().unwrap()).unwrap();
        assert_eq!(ds.raster.bands, 3);

        // With band 1 and band 4 metadata, opaque 4-band keeps only band 1 in PAM.
        let b1_and_b4_meta = vec![
            BandMetadata { categories: vec!["red_cat".into()], ..Default::default() },
            BandMetadata::default(),
            BandMetadata::default(),
            BandMetadata { categories: vec!["alpha_cat".into()], ..Default::default() },
        ];
        let p_opaque2 = dir.path().join("opaque_b1.webp");
        write(&r_opaque, None, &p_opaque2, &[], &b1_and_b4_meta).unwrap();
        let aux = std::fs::read_to_string(dir.path().join("opaque_b1.webp.aux.xml")).unwrap();
        assert!(aux.contains("band=\"1\""), "{aux}");
        assert!(!aux.contains("band=\"4\""), "{aux}");
        assert!(!aux.contains("alpha_cat"), "{aux}");

        // Transparent 4-band RGBA writes all 4 bands and keeps band 4 metadata in PAM.
        let mut trans = vec![100u8; 4 * n];
        trans[3 * n..].fill(255);
        trans[3 * n] = 128;
        let r_trans = common::make_raster(4, 4, 4, RasterData::U8(trans), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let p_trans = dir.path().join("trans.webp");
        write(&r_trans, None, &p_trans, &[], &b1_and_b4_meta).unwrap();
        let ds_trans = crate::open_raster(p_trans.to_str().unwrap()).unwrap();
        assert_eq!(ds_trans.raster.bands, 4);
        assert_eq!(ds_trans.band_categories(1), ["red_cat"]);
        assert_eq!(ds_trans.band_categories(4), ["alpha_cat"]);
    }

    fn subrect_rgb_spread(pixels: &[u8], cols: usize, channels: usize, xs: std::ops::Range<usize>, ys: std::ops::Range<usize>) -> u8 {
        let mut min_ch = [255u8; 3];
        let mut max_ch = [0u8; 3];
        for y in ys {
            for x in xs.clone() {
                let off = (y * cols + x) * channels;
                for c in 0..3 {
                    min_ch[c] = min_ch[c].min(pixels[off + c]);
                    max_ch[c] = max_ch[c].max(pixels[off + c]);
                }
            }
        }
        (0..3).map(|c| max_ch[c] - min_ch[c]).max().unwrap()
    }

    fn interleaved_rgb_spread(pixels: &[u8], cols: usize, rows: usize, channels: usize) -> u8 {
        subrect_rgb_spread(pixels, cols, channels, 0..cols, 0..rows)
    }

    #[test]
    fn lossy_flat_colors_decode_uniformly_without_checkerboard() {
        let (cols, rows) = (256, 256);
        let n = cols * rows;
        let flat_raster = |r: u8, g: u8, b: u8| {
            let mut v = Vec::with_capacity(3 * n);
            v.extend(std::iter::repeat_n(r, n));
            v.extend(std::iter::repeat_n(g, n));
            v.extend(std::iter::repeat_n(b, n));
            raster(cols, rows, 3, v)
        };

        // Reported flat colour at QUALITY 50, 75, 90, 100: uniform output and compact size.
        let reported = flat_raster(90, 140, 200);
        for quality in ["50", "75", "90", "100"] {
            let bytes = encode(&reported, &co(&[("QUALITY", quality), ("LOSSLESS", "NO")])).unwrap();
            let (pixels, has_alpha) = decode(&bytes);
            assert!(!has_alpha);
            assert_eq!(interleaved_rgb_spread(&pixels, cols, rows, 3), 0, "QUALITY={quality}");
            assert!(bytes.len() <= 220, "QUALITY={quality} produced {} bytes", bytes.len());
        }

        // Extremes and seeded pseudo-random colours across qualities where UV or Y2 oscillated.
        let mut colours =
            vec![(0, 0, 0), (255, 255, 255), (255, 0, 0), (0, 255, 0), (0, 0, 255), (128, 128, 128), (1, 1, 1), (254, 254, 254)];
        let mut state = 1u64;
        for _ in 0..20 {
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 56) as u8
            };
            colours.push((next(), next(), next()));
        }
        let small_n = 64 * 64;
        for &(r, g, b) in &colours {
            let mut v = Vec::with_capacity(3 * small_n);
            v.extend(std::iter::repeat_n(r, small_n));
            v.extend(std::iter::repeat_n(g, small_n));
            v.extend(std::iter::repeat_n(b, small_n));
            let rast = raster(64, 64, 3, v);
            for quality in ["50", "55", "75", "90", "91", "92", "100"] {
                let bytes = encode(&rast, &co(&[("QUALITY", quality), ("LOSSLESS", "NO")])).unwrap();
                let (pixels, _) = decode(&bytes);
                assert_eq!(interleaved_rgb_spread(&pixels, 64, 64, 3), 0, "colour=({r},{g},{b}) QUALITY={quality}");
            }
        }

        // Semi-transparent flat RGBA: uniform RGB and exact alpha.
        let mut rgba = Vec::with_capacity(4 * small_n);
        rgba.extend(std::iter::repeat_n(90, small_n));
        rgba.extend(std::iter::repeat_n(140, small_n));
        rgba.extend(std::iter::repeat_n(200, small_n));
        rgba.extend(std::iter::repeat_n(128, small_n));
        let rast_rgba = raster(64, 64, 4, rgba);
        for quality in ["50", "75", "90"] {
            let bytes = encode(&rast_rgba, &co(&[("QUALITY", quality), ("LOSSLESS", "NO")])).unwrap();
            let (pixels, has_alpha) = decode(&bytes);
            assert!(has_alpha);
            assert_eq!(interleaved_rgb_spread(&pixels, 64, 64, 4), 0, "RGBA QUALITY={quality}");
            assert!(pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 128), "RGBA alpha QUALITY={quality}");
        }
    }

    #[test]
    fn lossy_flat_region_next_to_texture_has_no_checkerboard() {
        let (cols, rows) = (256, 256);
        let n = cols * rows;
        let mut v = vec![0u8; 3 * n];
        for y in 0..rows {
            for x in 0..cols {
                let i = y * cols + x;
                if x < cols / 2 {
                    v[i] = 40;
                    v[n + i] = 90;
                    v[2 * n + i] = 140;
                } else {
                    let fx = x as f64 / cols as f64;
                    let fy = y as f64 / rows as f64;
                    v[i] = (128.0 + 90.0 * (2.0 * std::f64::consts::PI * (3.0 * fx + 2.0 * fy)).sin()) as u8;
                    v[n + i] = (128.0 + 80.0 * (2.0 * std::f64::consts::PI * (5.0 * fx - 4.0 * fy)).cos()) as u8;
                    v[2 * n + i] = (128.0 + 70.0 * (2.0 * std::f64::consts::PI * (2.0 * fx + 7.0 * fy)).sin()) as u8;
                }
            }
        }
        let rast = raster(cols, rows, 3, v);
        for quality in ["50", "75", "90"] {
            let bytes = encode(&rast, &co(&[("QUALITY", quality), ("LOSSLESS", "NO")])).unwrap();
            let (pixels, _) = decode(&bytes);
            let spread = subrect_rgb_spread(&pixels, cols, 3, 16..cols / 2 - 16, 16..rows - 16);
            assert_eq!(spread, 0, "lake flat interior spread at QUALITY={quality}");
        }

        // Sparse low-amplitude impulses at low base quantizers (where Y2 DC quant < 64 and
        // `has_ac` triggers half-up DC rounding) must not introduce macroblock alternation.
        let mut sparse = Vec::with_capacity(3 * n);
        sparse.extend(std::iter::repeat_n(90, n));
        sparse.extend(std::iter::repeat_n(140, n));
        sparse.extend(std::iter::repeat_n(200, n));
        for y in (2..rows).step_by(16) {
            for x in (2..cols).step_by(16) {
                let i = y * cols + x;
                sparse[i] = 96;
                sparse[n + i] = 146;
                sparse[2 * n + i] = 206;
            }
        }
        let sparse_rast = raster(cols, rows, 3, sparse);
        for quality in ["75", "80", "90"] {
            let bytes = encode(&sparse_rast, &co(&[("QUALITY", quality), ("LOSSLESS", "NO")])).unwrap();
            let (pixels, _) = decode(&bytes);
            let mut min_ch = [255u8; 3];
            let mut max_ch = [0u8; 3];
            for y in (8..rows).step_by(16) {
                for x in (8..cols).step_by(16) {
                    let off = (y * cols + x) * 3;
                    for c in 0..3 {
                        min_ch[c] = min_ch[c].min(pixels[off + c]);
                        max_ch[c] = max_ch[c].max(pixels[off + c]);
                    }
                }
            }
            let spread = (0..3).map(|c| max_ch[c] - min_ch[c]).max().unwrap();
            assert_eq!(spread, 0, "sparse-impulse macroblock centres spread at QUALITY={quality}");
        }
    }

    #[test]
    fn geotiff_webp_flat_color_has_no_checkerboard() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (512, 512);
        let n = cols * rows;
        let mut v = Vec::with_capacity(3 * n);
        v.extend(std::iter::repeat_n(90, n));
        v.extend(std::iter::repeat_n(140, n));
        v.extend(std::iter::repeat_n(200, n));
        let ds = RasterDataset::with_driver(raster(cols, rows, 3, v), RasterDriver::GTiff, false);
        let options = crate::RasterWriteOptions {
            driver: Some(RasterDriver::GTiff),
            creation_options: co(&[("COMPRESS", "WEBP"), ("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "256")]),
            ..Default::default()
        };
        let path = dir.path().join("flat_webp.tif");
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
        let back = crate::open_raster(path.to_str().unwrap()).unwrap();
        let RasterData::U8(got) = &back.raster.data else { panic!("expected U8 bands") };
        for b in 0..3 {
            let band = &got[b * n..(b + 1) * n];
            let min = *band.iter().min().unwrap();
            let max = *band.iter().max().unwrap();
            assert_eq!(max - min, 0, "GeoTIFF WEBP band {b} spread");
        }
    }
}
