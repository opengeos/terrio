// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/png/pngdataset.cpp
//   libpng v1.6.43:
//     default adaptive row filter selection (None, Sub, Up, Average, Paeth) and None for palette PNGs
// No code is translated from these sources.

//! PNG rasters, read and written as GDAL does: 8- or 16-bit, 1 to 4 bands (gray, gray and
//! alpha, RGB, RGBA; palette indices as one band, with GDAL's color table), a world file for the
//! georeferencing, the CRS in a `.aux.xml` sidecar, and a single-value `tRNS` chunk as the nodata
//! value.

use super::LazyOpen;
use super::common;
use super::world_file::{read_world_file, remove_stale_world_file, write_world_file};
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::raster::RasterData;
use crate::raster::{DataType, Raster};
use crate::{BandMetadata, Error, RasterDataset, Result};
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn png_err(path: Option<&Path>, e: impl std::fmt::Display) -> Error {
    match path {
        Some(p) => Error::InvalidData(format!("{}: {e}", p.display())),
        None => Error::InvalidData(format!("PNG: {e}")),
    }
}

/// Shared owned byte buffer recoverable without copying via [`Arc::try_unwrap`] on eager fallback.
#[derive(Clone)]
struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// Backing store for a lazy PNG reader: an open file handle bound at open time (plus the
/// caller-supplied path for reporting) or shared in-memory bytes.
#[derive(Clone)]
enum ByteSource {
    File { cursor: crate::geotiff::FileCursor, path: PathBuf },
    Bytes(SharedBytes),
}

impl ByteSource {
    fn open(&self) -> std::io::Result<BufferedInput> {
        match self {
            Self::File { cursor, .. } => Ok(BufferedInput::File(BufReader::new(cursor.clone()))),
            Self::Bytes(b) => Ok(BufferedInput::Bytes(Cursor::new(b.clone()))),
        }
    }

    fn path(&self) -> Option<&Path> {
        match self {
            Self::File { path, .. } => Some(path.as_path()),
            Self::Bytes(_) => None,
        }
    }
}

enum BufferedInput {
    File(BufReader<crate::geotiff::FileCursor>),
    Bytes(Cursor<SharedBytes>),
}

impl Read for BufferedInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(r) => r.read(buf),
            Self::Bytes(r) => r.read(buf),
        }
    }
}

impl BufRead for BufferedInput {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Self::File(r) => r.fill_buf(),
            Self::Bytes(r) => r.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            Self::File(r) => r.consume(amt),
            Self::Bytes(r) => r.consume(amt),
        }
    }
}

impl Seek for BufferedInput {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::File(r) => r.seek(pos),
            Self::Bytes(r) => r.seek(pos),
        }
    }
}

/// Parsed PNG header attributes shared by the eager and lazy readers.
struct PngMeta {
    cols: usize,
    rows: usize,
    bands: usize,
    bits: usize,
    data_type: DataType,
    nodata: Option<f64>,
    color_table: Vec<[u8; 4]>,
    band_metadata: Vec<BandMetadata>,
    gt: Option<[f64; 6]>,
}

fn png_meta(info: &png::Info<'_>, path: Option<&Path>) -> PngMeta {
    let (cols, rows) = (info.width as usize, info.height as usize);
    let bands = match info.color_type {
        png::ColorType::Grayscale | png::ColorType::Indexed => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
    };
    let bits = info.bit_depth as usize;
    let data_type = if bits == 16 { DataType::U16 } else { DataType::U8 };
    // A grayscale tRNS chunk holds the one transparent (nodata) value.
    let nodata = match (&info.trns, info.color_type) {
        (Some(t), png::ColorType::Grayscale) if t.len() >= 2 => Some(u16::from_be_bytes([t[0], t[1]]) as f64),
        // The decoder keeps one byte for 8-bit images.
        (Some(t), png::ColorType::Grayscale) if t.len() == 1 => Some(t[0] as f64),
        _ => None,
    };
    // A palette is GDAL's color table: each entry's alpha from the tRNS chunk, 255 past its end;
    // the index of the only fully transparent entry, if just one is, is the nodata value
    // (`PNGDataset::Open`).
    let color_table: Vec<[u8; 4]> = match (&info.palette, info.color_type) {
        (Some(p), png::ColorType::Indexed) => {
            let alpha = |i: usize| info.trns.as_deref().and_then(|t| t.get(i)).copied().unwrap_or(255);
            p.as_chunks::<3>().0.iter().enumerate().map(|(i, c)| [c[0], c[1], c[2], alpha(i)]).collect()
        }
        _ => Vec::new(),
    };
    let nodata = nodata.or_else(|| {
        let mut transparent = color_table.iter().enumerate().filter(|(_, c)| c[3] == 0).map(|(i, _)| i as f64);
        match (transparent.next(), transparent.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    });
    // GDAL's colour interpretations (`PNGRasterBand::GetColorInterpretation`); gray, a single
    // band's default, is left unset.
    let interps: &[&str] = match info.color_type {
        png::ColorType::Grayscale => &[],
        png::ColorType::GrayscaleAlpha => &["Gray", "Alpha"],
        png::ColorType::Rgb => &["Red", "Green", "Blue"],
        png::ColorType::Rgba => &["Red", "Green", "Blue", "Alpha"],
        png::ColorType::Indexed => &["Palette"],
    };
    let band_metadata = interps.iter().map(|c| BandMetadata { color_interp: Some(c.to_string()), ..Default::default() }).collect();
    let gt = path.and_then(read_world_file);
    PngMeta { cols, rows, bands, bits, data_type, nodata, color_table, band_metadata, gt }
}

/// Upper bound on raw scanline bytes retained in [`PngStream`] across partial-band strip reads
/// (e.g. a multi-band VRT reading bands 1, 2, 3 of the same strip in sequence). The buffer is
/// kept until a read moves past the strip by streaming rows, the stream restarts or the raster is
/// dropped, so a lazy PNG holds `O(width)` bytes plus at most this much. A strip larger than this
/// is not cached and is decoded row by row (`tests/lazy_png_jpeg_memory.rs` measures both).
const MAX_STRIP_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Active sequential row-streaming state for a non-interlaced PNG.
struct PngStream {
    /// Active PNG decoder; `None` once all rows have been decoded and the IDAT stream validated.
    reader: Option<png::Reader<BufferedInput>>,
    /// Index of the next row `reader.read_row` will yield (`== rows` once finished).
    next_row: usize,
    /// First row index currently buffered in `row_buf`.
    cached_start: usize,
    /// Number of consecutive decoded rows currently buffered in `row_buf`.
    cached_len: usize,
    /// Contiguous decoded scanlines (`cached_len * line_size` valid bytes; always at least
    /// `line_size` bytes long so single-row reads have scratch space).
    row_buf: Vec<u8>,
}

/// Row-streaming [`crate::cog::WindowSource`] for non-interlaced PNG rasters.
struct PngWindow {
    source: ByteSource,
    cols: usize,
    rows: usize,
    bands: usize,
    bits: usize,
    line_size: usize,
    has_color_table: bool,
    stream: Mutex<Option<PngStream>>,
    #[cfg(test)]
    decoder_opens: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    rows_decoded: Arc<std::sync::atomic::AtomicUsize>,
}

impl PngWindow {
    fn open(source: ByteSource) -> Result<Option<(Self, RasterDataset)>> {
        let path = source.path();
        let input = source.open()?;
        let decoder = png::Decoder::new(input);
        let reader = decoder.read_info().map_err(|e| png_err(path, e))?;
        let info = reader.info();
        // Adam7 interlaced PNGs need all passes to produce row 0; leave them to the eager reader.
        if info.interlaced {
            return Ok(None);
        }
        let line_size = reader.output_line_size(info.width).ok_or_else(|| png_err(path, "image too large"))?;
        let meta = png_meta(info, path);
        let raster = common::raster_header(
            meta.cols,
            meta.rows,
            meta.bands,
            meta.data_type,
            meta.gt.unwrap_or(common::NO_GEOTRANSFORM),
            Default::default(),
            meta.nodata,
        )?;
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::PNG, meta.nodata.is_some());
        ds.geotransform_present = Some(meta.gt.is_some());
        ds.band_metadata = meta.band_metadata;
        ds.color_table = meta.color_table;
        let window = Self {
            source,
            cols: meta.cols,
            rows: meta.rows,
            bands: meta.bands,
            bits: meta.bits,
            line_size,
            has_color_table: !ds.color_table.is_empty(),
            // Opened on first pixel read so metadata-only opens keep no inflate buffer or row buffer.
            stream: Mutex::new(None),
            #[cfg(test)]
            decoder_opens: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            rows_decoded: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        Ok(Some((window, ds)))
    }

    fn open_stream(source: &ByteSource, line_size: usize) -> Result<PngStream> {
        let path = source.path();
        let input = source.open()?;
        let decoder = png::Decoder::new(input);
        let reader = decoder.read_info().map_err(|e| png_err(path, e))?;
        let row_buf = fallible::filled(line_size, 0u8, "a PNG scanline")?;
        Ok(PngStream { reader: Some(reader), next_row: 0, cached_start: 0, cached_len: 0, row_buf })
    }
}

/// Copies the requested horizontal slice and bands from one decoded PNG scanline into the output
/// buffer (`out_u16` for 16-bit PNGs, `out_u8` for 1/2/4/8-bit PNGs).
#[allow(clippy::too_many_arguments)]
fn extract_png_row(
    row: &[u8],
    window: crate::Window,
    out_r: usize,
    n: usize,
    bands: &[usize],
    total_bands: usize,
    bits: usize,
    out_u16: &mut [u16],
    out_u8: &mut [u8],
) {
    let dst_row_off = out_r * window.width;
    if bits == 16 {
        for (bi, &b1) in bands.iter().enumerate() {
            let b = b1 - 1;
            let dst = &mut out_u16[bi * n + dst_row_off..bi * n + dst_row_off + window.width];
            for (dx, dst_px) in dst.iter_mut().enumerate() {
                let i = ((window.x + dx) * total_bands + b) * 2;
                *dst_px = u16::from_be_bytes([row[i], row[i + 1]]);
            }
        }
    } else if bits == 8 {
        for (bi, &b1) in bands.iter().enumerate() {
            let b = b1 - 1;
            let dst = &mut out_u8[bi * n + dst_row_off..bi * n + dst_row_off + window.width];
            if total_bands == 1 {
                dst.copy_from_slice(&row[window.x..window.x + window.width]);
            } else {
                for (dx, dst_px) in dst.iter_mut().enumerate() {
                    *dst_px = row[(window.x + dx) * total_bands + b];
                }
            }
        }
    } else {
        let mask = ((1u32 << bits) - 1) as u8;
        for (bi, &b1) in bands.iter().enumerate() {
            let b = b1 - 1;
            let dst = &mut out_u8[bi * n + dst_row_off..bi * n + dst_row_off + window.width];
            for (dx, dst_px) in dst.iter_mut().enumerate() {
                let bit = ((window.x + dx) * total_bands + b) * bits;
                let byte = row[bit / 8];
                *dst_px = (byte >> (8 - bits - bit % 8)) & mask;
            }
        }
    }
}

impl crate::cog::WindowSource for PngWindow {
    /// The dataset's items (from the `.aux.xml` sidecar) describe the whole image, as an eager
    /// read gives them.
    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }
    fn has_color_table_metadata(&self) -> bool {
        self.has_color_table
    }

    /// The strip of scanlines kept for band-subset reads, beyond the one scanline a stream needs.
    fn retained_bytes(&self) -> usize {
        let stream = self.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        stream.as_ref().map_or(0, |s| s.row_buf.capacity().saturating_sub(self.line_size))
    }

    /// Keeps only the strip's last scanline, as the cached row, so the cached rows still end where
    /// the decoder stands (`cached_start + cached_len == next_row`, which reads rely on).
    fn release_retained(&mut self) {
        let line_size = self.line_size;
        let slot = self.stream.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = slot.as_mut()
            && s.row_buf.capacity() > line_size
        {
            if s.cached_len > 1 {
                let last = s.cached_len - 1;
                s.row_buf.copy_within(last * line_size..(last + 1) * line_size, 0);
                s.cached_start += last;
                s.cached_len = 1;
            }
            s.row_buf.truncate(line_size);
            s.row_buf.shrink_to_fit();
        }
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        Some((self.cols, 1))
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(match &self.source {
            ByteSource::File { path, .. } => vec![path.to_string_lossy().into_owned()],
            ByteSource::Bytes(_) => Vec::new(),
        })
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        if level != 0 {
            return Err(Error::InvalidArgument(format!("no overview {}: the raster has 0 overview(s)", level - 1)));
        }
        window.check(self.cols, self.rows)?;
        let bands = crate::cog::read_bands(bands, self.bands)?;
        let n = fallible::len(&[window.width, window.height], "the PNG window")?;
        let len = fallible::len(&[n, bands.len()], "the PNG window")?;
        let mut out_u16 = if self.bits == 16 { fallible::filled(len, 0u16, "the PNG window")? } else { Vec::new() };
        let mut out_u8 = if self.bits != 16 { fallible::filled(len, 0u8, "the PNG window")? } else { Vec::new() };

        let window_end = window.y + window.height;
        let line_size = self.line_size;
        // Cache the decoded strip's raw scanlines when reading a subset of bands of a multi-band
        // PNG so subsequent band reads of the same strip (e.g. VRT band-by-band strip writes) do
        // not reopen the decoder at row 0.
        let strip_bytes = window.height.checked_mul(line_size);
        let cache_strip =
            self.bands > 1 && bands.len() < self.bands && window.height > 1 && strip_bytes.is_some_and(|b| b <= MAX_STRIP_CACHE_BYTES);

        let slot = self.stream.get_mut().map_err(|_| Error::InvalidData("PNG reader lock poisoned".into()))?;
        let need_reopen = match slot.as_ref() {
            None => true,
            Some(s) => {
                if s.cached_len > 0 && window.y >= s.cached_start && window_end <= s.cached_start + s.cached_len {
                    false
                } else if s.reader.is_none() {
                    true
                } else {
                    let earliest = if s.cached_len > 0 { s.cached_start } else { s.next_row };
                    window.y < earliest
                }
            }
        };
        if need_reopen {
            *slot = Some(Self::open_stream(&self.source, line_size)?);
            #[cfg(test)]
            self.decoder_opens.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        let path = self.source.path();
        let total_bands = self.bands;
        let bits = self.bits;
        #[cfg(test)]
        let rows_decoded = &self.rows_decoded;
        let result: Result<()> = (|| {
            let stream = slot.as_mut().expect("opened above");
            if cache_strip {
                let cached_end = stream.cached_start + stream.cached_len;
                let fully_cached = stream.cached_len > 0 && window.y >= stream.cached_start && window_end <= cached_end;
                if !fully_cached {
                    let needed = strip_bytes.expect("checked above");
                    let keep = if stream.cached_len > 0 && window.y >= stream.cached_start && window.y < cached_end {
                        let off = window.y - stream.cached_start;
                        let kept = (cached_end - window.y).min(window.height);
                        if off > 0 {
                            stream.row_buf.copy_within(off * line_size..(off + kept) * line_size, 0);
                        }
                        kept
                    } else {
                        0
                    };
                    if stream.row_buf.len() < needed {
                        let extra = needed - stream.row_buf.len();
                        fallible::reserve(&mut stream.row_buf, extra, "a PNG strip buffer")?;
                        stream.row_buf.resize(needed, 0);
                    }
                    let reader = stream.reader.as_mut().ok_or_else(|| png_err(path, "truncated PNG image data"))?;
                    if keep == 0 {
                        while stream.next_row < window.y {
                            match reader.read_row(&mut stream.row_buf[..line_size]).map_err(|e| png_err(path, e))? {
                                Some(_) => {
                                    stream.next_row += 1;
                                    #[cfg(test)]
                                    rows_decoded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                None => return Err(png_err(path, "truncated PNG image data")),
                            }
                        }
                    }
                    for r in keep..window.height {
                        let dst = &mut stream.row_buf[r * line_size..(r + 1) * line_size];
                        match reader.read_row(dst).map_err(|e| png_err(path, e))? {
                            Some(_) => {
                                stream.next_row += 1;
                                #[cfg(test)]
                                rows_decoded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            None => return Err(png_err(path, "truncated PNG image data")),
                        }
                    }
                    stream.cached_start = window.y;
                    stream.cached_len = window.height;
                }
                let start_off = window.y - stream.cached_start;
                for out_r in 0..window.height {
                    let off = (start_off + out_r) * line_size;
                    let row = &stream.row_buf[off..off + line_size];
                    extract_png_row(row, window, out_r, n, &bands, total_bands, bits, &mut out_u16, &mut out_u8);
                }
            } else {
                // A read wholly past the cached strip needs none of its rows: give the strip
                // buffer back so an idle multi-band PNG keeps one scanline, not up to 16 MiB.
                if window.y >= stream.next_row && stream.row_buf.len() > line_size {
                    stream.cached_len = 0;
                    stream.row_buf.truncate(line_size);
                    stream.row_buf.shrink_to_fit();
                }
                for out_r in 0..window.height {
                    let target_y = window.y + out_r;
                    let cached_end = stream.cached_start + stream.cached_len;
                    let row = if stream.cached_len > 0 && target_y >= stream.cached_start && target_y < cached_end {
                        let off = (target_y - stream.cached_start) * line_size;
                        &stream.row_buf[off..off + line_size]
                    } else {
                        let reader = stream.reader.as_mut().ok_or_else(|| png_err(path, "truncated PNG image data"))?;
                        while stream.next_row <= target_y {
                            match reader.read_row(&mut stream.row_buf[..line_size]).map_err(|e| png_err(path, e))? {
                                Some(_) => {
                                    stream.cached_start = stream.next_row;
                                    stream.cached_len = 1;
                                    stream.next_row += 1;
                                    #[cfg(test)]
                                    rows_decoded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                None => return Err(png_err(path, "truncated PNG image data")),
                            }
                        }
                        &stream.row_buf[..line_size]
                    };
                    extract_png_row(row, window, out_r, n, &bands, total_bands, bits, &mut out_u16, &mut out_u8);
                }
            }
            Ok(())
        })();

        if let Err(e) = result {
            // Drop a broken decoder so subsequent reads start cleanly.
            *slot = None;
            return Err(e);
        }
        // Complete the PNG IDAT stream (checking trailing CRC / zlib end-of-stream / truncation)
        // and release the inflate buffer once the final row has been decoded, unless the caller
        // may re-read that last row horizontally.
        if slot.as_ref().is_some_and(|s| s.next_row >= self.rows && window.x + window.width >= self.cols) {
            let keep_cached = bands.len() < self.bands;
            let finish_res: Result<()> = (|| {
                let stream = slot.as_mut().expect("checked above");
                if let Some(mut reader) = stream.reader.take() {
                    if keep_cached && stream.cached_len > 0 {
                        let mut tail = fallible::filled(line_size, 0u8, "a PNG scanline")?;
                        if reader.read_row(&mut tail).map_err(|e| png_err(path, e))?.is_some() {
                            return Err(png_err(path, "unexpected trailing PNG scanline"));
                        }
                    } else if reader.read_row(&mut stream.row_buf[..line_size]).map_err(|e| png_err(path, e))?.is_some() {
                        return Err(png_err(path, "unexpected trailing PNG scanline"));
                    }
                }
                Ok(())
            })();
            if let Err(e) = finish_res {
                *slot = None;
                return Err(e);
            }
            if !keep_cached {
                *slot = None;
            }
        }
        Ok(if self.bits == 16 { RasterData::U16(out_u16) } else { RasterData::U8(out_u8) })
    }
}

/// Whether `bytes` begin with the PNG file signature.
pub(crate) fn is_png_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(PNG_MAGIC)
}

/// Returns `true` when `path` is a local PNG whose IHDR chunk declares non-interlaced scanlines
/// (interlace method 0), using a 29-byte header probe without decoding image data.
pub(crate) fn local_png_is_non_interlaced(path: &str) -> bool {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(&p) else {
        return false;
    };
    // 8-byte PNG signature + 4-byte IHDR length (13) + 4-byte "IHDR" + 13-byte IHDR payload;
    // byte 28 is the interlace method (0 = none, 1 = Adam7).
    let mut head = [0u8; 29];
    if file.read_exact(&mut head).is_err() {
        return false;
    }
    head.starts_with(PNG_MAGIC) && &head[8..16] == b"\x00\x00\x00\x0dIHDR" && head[28] == 0
}

/// Opens a local non-interlaced PNG for row-by-row lazy reading. Returns `None` when `path` is not
/// a local PNG or when the PNG is interlaced (left to the eager reader).
pub(crate) fn open_lazy_png(path: &str) -> Option<Result<crate::LazyRaster>> {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else { return None };
    let mut file = std::fs::File::open(&p).ok()?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head).ok()?;
    if !is_png_bytes(&head) {
        return None;
    }
    if let Err(e) = super::check_recognised(RasterDriver::PNG, path) {
        return Some(Err(e));
    }
    let cursor = crate::geotiff::FileCursor::new(file);
    match PngWindow::open(ByteSource::File { cursor, path: p }) {
        Ok(Some((reader, mut ds))) => {
            // `has_color_table` is set in `PngWindow::open`: like GDAL's PNG driver, PAM never
            // supplies a PNG color table (`common::pam_supports_color_table`).
            super::nodata::apply_pam(path, &mut ds);
            Some(Ok(crate::LazyRaster::from_source(ds, Box::new(reader))))
        }
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    }
}

/// [`LazyOpen::Eager`] for interlaced PNGs (left to the eager reader), giving the original buffer
/// back without copying.
pub(crate) fn open_lazy_png_bytes(bytes: Vec<u8>) -> Result<LazyOpen> {
    let shared = Arc::new(bytes);
    match PngWindow::open(ByteSource::Bytes(SharedBytes(Arc::clone(&shared))))? {
        Some((reader, ds)) => Ok(LazyOpen::Lazy(crate::LazyRaster::from_source(ds, Box::new(reader)))),
        None => Ok(LazyOpen::Eager(Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone()))),
    }
}

/// Opens an in-memory non-interlaced PNG for row-by-row lazy reading and returns shared counters
/// for decoder opens and decoded scanlines (for tests verifying VRT strip I/O behavior).
#[cfg(test)]
pub(crate) fn open_lazy_png_bytes_instrumented(
    bytes: Vec<u8>,
) -> Result<(crate::LazyRaster, Arc<std::sync::atomic::AtomicUsize>, Arc<std::sync::atomic::AtomicUsize>)> {
    let shared = Arc::new(bytes);
    let (reader, ds) =
        PngWindow::open(ByteSource::Bytes(SharedBytes(shared)))?.ok_or_else(|| Error::InvalidData("expected non-interlaced PNG".into()))?;
    let opens = Arc::clone(&reader.decoder_opens);
    let rows = Arc::clone(&reader.rows_decoded);
    Ok((crate::LazyRaster::from_source(ds, Box::new(reader)), opens, rows))
}

/// Reads a PNG.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let decoder = png::Decoder::new(BufReader::new(std::fs::File::open(path)?));
    let mut reader = decoder.read_info().map_err(|e| png_err(Some(path), e))?;
    let info = reader.info().clone();
    let meta = png_meta(&info, Some(path));
    // What the header declares, before any row is decoded (see `crate::declared`).
    crate::declared::check(meta.cols, meta.rows, meta.bands, meta.data_type, false)?;
    // The sizes come from the header: allocated fallibly.
    let size = reader.output_buffer_size().ok_or_else(|| png_err(Some(path), "image too large"))?;
    let mut buf = fallible::filled(size, 0u8, "the PNG image")?;
    let frame = reader.next_frame(&mut buf).map_err(|e| png_err(Some(path), e))?;
    let line = frame.line_size;
    let (cols, rows, bands, bits) = (meta.cols, meta.rows, meta.bands, meta.bits);
    let n = fallible::len(&[cols, rows], "the PNG raster")?;
    let len = fallible::len(&[n, bands], "the PNG raster")?;
    let data = if bits == 16 {
        let mut v = fallible::filled(len, 0u16, "the PNG raster")?;
        for r in 0..rows {
            for c in 0..cols {
                for b in 0..bands {
                    let i = r * line + (c * bands + b) * 2;
                    v[b * n + r * cols + c] = u16::from_be_bytes([buf[i], buf[i + 1]]);
                }
            }
        }
        RasterData::U16(v)
    } else {
        let mut v = fallible::filled(len, 0u8, "the PNG raster")?;
        for r in 0..rows {
            for c in 0..cols {
                for b in 0..bands {
                    let bit = (c * bands + b) * bits;
                    let byte = buf[r * line + bit / 8];
                    v[b * n + r * cols + c] = if bits == 8 { byte } else { (byte >> (8 - bits - bit % 8)) & ((1 << bits) - 1) as u8 };
                }
            }
        }
        RasterData::U8(v)
    };
    let raster = common::make_raster(cols, rows, bands, data, meta.gt.unwrap_or(common::NO_GEOTRANSFORM), Default::default(), meta.nodata)?;
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::PNG, meta.nodata.is_some());
    ds.geotransform_present = Some(meta.gt.is_some());
    ds.band_metadata = meta.band_metadata;
    ds.color_table = meta.color_table;
    Ok(ds)
}

/// Maximum payload length of a single PNG `IDAT` chunk (RFC 2083 caps chunk lengths at 2^31 - 1).
const MAX_IDAT_CHUNK_LEN: usize = i32::MAX as usize;

/// Chunk width for filter loops and cost summation, chosen to encourage auto-vectorization.
const FILTER_CHUNK: usize = 32;

/// Options for encoding a PNG image via [`write_png_rows`] or [`encode_png_bytes`].
pub(crate) struct PngEncodeOptions<'a> {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) color_type: png::ColorType,
    pub(crate) bit_depth: png::BitDepth,
    pub(crate) level: crate::deflate_compress::Level,
    pub(crate) palette: Option<&'a [u8]>,
    pub(crate) trns: Option<&'a [u8]>,
}

/// Sum of absolute signed byte values (`|b as i8|`) over `buf` (libpng 1.6's adaptive filter cost).
#[inline]
fn sum_abs_signed(buf: &[u8]) -> u64 {
    let mut sum = 0u64;
    let (chunks, rem) = buf.as_chunks::<FILTER_CHUNK>();
    for chunk in chunks {
        let mut acc = 0u32;
        for &b in chunk {
            acc += u32::from((b as i8).unsigned_abs());
        }
        sum += u64::from(acc);
    }
    for &b in rem {
        sum += u64::from((b as i8).unsigned_abs());
    }
    sum
}

/// RFC 2083 Paeth predictor.
#[inline(always)]
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a16 = i16::from(a);
    let b16 = i16::from(b);
    let c16 = i16::from(c);
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// PNG Sub filter (1), returning `Some(cost)` when strictly less than `limit`.
fn filter_sub_cost(bpp: usize, row: &[u8], out: &mut [u8], limit: u64) -> Option<u64> {
    let len = row.len();
    let mut sum = 0u64;
    for i in 0..bpp {
        let d = row[i];
        out[i] = d;
        sum += u64::from((d as i8).unsigned_abs());
    }
    if sum >= limit {
        return None;
    }
    let (out_chunks, out_rem) = out[bpp..].as_chunks_mut::<FILTER_CHUNK>();
    let (cur_chunks, cur_rem) = row[bpp..].as_chunks::<FILTER_CHUNK>();
    let (left_chunks, left_rem) = row[..len - bpp].as_chunks::<FILTER_CHUNK>();
    for ((dst, cur), left) in out_chunks.iter_mut().zip(cur_chunks).zip(left_chunks) {
        let mut acc = 0u32;
        for i in 0..FILTER_CHUNK {
            let d = cur[i].wrapping_sub(left[i]);
            dst[i] = d;
            acc += u32::from((d as i8).unsigned_abs());
        }
        sum += u64::from(acc);
        if sum >= limit {
            return None;
        }
    }
    for ((dst, &cur), &left) in out_rem.iter_mut().zip(cur_rem).zip(left_rem) {
        let d = cur.wrapping_sub(left);
        *dst = d;
        sum += u64::from((d as i8).unsigned_abs());
    }
    (sum < limit).then_some(sum)
}

/// PNG Up filter (2), returning `Some(cost)` when strictly less than `limit`.
fn filter_up_cost(row: &[u8], prev: &[u8], out: &mut [u8], limit: u64) -> Option<u64> {
    let mut sum = 0u64;
    let (out_chunks, out_rem) = out.as_chunks_mut::<FILTER_CHUNK>();
    let (cur_chunks, cur_rem) = row.as_chunks::<FILTER_CHUNK>();
    let (prev_chunks, prev_rem) = prev.as_chunks::<FILTER_CHUNK>();
    for ((dst, cur), up) in out_chunks.iter_mut().zip(cur_chunks).zip(prev_chunks) {
        let mut acc = 0u32;
        for i in 0..FILTER_CHUNK {
            let d = cur[i].wrapping_sub(up[i]);
            dst[i] = d;
            acc += u32::from((d as i8).unsigned_abs());
        }
        sum += u64::from(acc);
        if sum >= limit {
            return None;
        }
    }
    for ((dst, &cur), &up) in out_rem.iter_mut().zip(cur_rem).zip(prev_rem) {
        let d = cur.wrapping_sub(up);
        *dst = d;
        sum += u64::from((d as i8).unsigned_abs());
    }
    (sum < limit).then_some(sum)
}

/// PNG Average filter (3), returning `Some(cost)` when strictly less than `limit`.
fn filter_avg_cost(bpp: usize, row: &[u8], prev: Option<&[u8]>, out: &mut [u8], limit: u64) -> Option<u64> {
    let len = row.len();
    let mut sum = 0u64;
    if let Some(prev) = prev {
        for i in 0..bpp {
            let d = row[i].wrapping_sub(prev[i] >> 1);
            out[i] = d;
            sum += u64::from((d as i8).unsigned_abs());
        }
        if sum >= limit {
            return None;
        }
        let (out_chunks, out_rem) = out[bpp..].as_chunks_mut::<FILTER_CHUNK>();
        let (cur_chunks, cur_rem) = row[bpp..].as_chunks::<FILTER_CHUNK>();
        let (left_chunks, left_rem) = row[..len - bpp].as_chunks::<FILTER_CHUNK>();
        let (up_chunks, up_rem) = prev[bpp..].as_chunks::<FILTER_CHUNK>();
        for (((dst, cur), left), up) in out_chunks.iter_mut().zip(cur_chunks).zip(left_chunks).zip(up_chunks) {
            let mut acc = 0u32;
            for i in 0..FILTER_CHUNK {
                let avg = (left[i] & up[i]) + ((left[i] ^ up[i]) >> 1);
                let d = cur[i].wrapping_sub(avg);
                dst[i] = d;
                acc += u32::from((d as i8).unsigned_abs());
            }
            sum += u64::from(acc);
            if sum >= limit {
                return None;
            }
        }
        for (((dst, &cur), &left), &up) in out_rem.iter_mut().zip(cur_rem).zip(left_rem).zip(up_rem) {
            let avg = (left & up) + ((left ^ up) >> 1);
            let d = cur.wrapping_sub(avg);
            *dst = d;
            sum += u64::from((d as i8).unsigned_abs());
        }
    } else {
        for i in 0..bpp {
            let d = row[i];
            out[i] = d;
            sum += u64::from((d as i8).unsigned_abs());
        }
        if sum >= limit {
            return None;
        }
        let (out_chunks, out_rem) = out[bpp..].as_chunks_mut::<FILTER_CHUNK>();
        let (cur_chunks, cur_rem) = row[bpp..].as_chunks::<FILTER_CHUNK>();
        let (left_chunks, left_rem) = row[..len - bpp].as_chunks::<FILTER_CHUNK>();
        for ((dst, cur), left) in out_chunks.iter_mut().zip(cur_chunks).zip(left_chunks) {
            let mut acc = 0u32;
            for i in 0..FILTER_CHUNK {
                let d = cur[i].wrapping_sub(left[i] >> 1);
                dst[i] = d;
                acc += u32::from((d as i8).unsigned_abs());
            }
            sum += u64::from(acc);
            if sum >= limit {
                return None;
            }
        }
        for ((dst, &cur), &left) in out_rem.iter_mut().zip(cur_rem).zip(left_rem) {
            let d = cur.wrapping_sub(left >> 1);
            *dst = d;
            sum += u64::from((d as i8).unsigned_abs());
        }
    }
    (sum < limit).then_some(sum)
}

/// PNG Paeth filter (4), returning `Some(cost)` when strictly less than `limit`.
/// Only called when a previous row exists (on row 0, `Paeth(a, 0, 0) == a`, identical to Sub).
fn filter_paeth_cost(bpp: usize, row: &[u8], prev: &[u8], out: &mut [u8], limit: u64) -> Option<u64> {
    let len = row.len();
    let mut sum = 0u64;
    // For the first pixel, a = 0 and c = 0, so Paeth(0, b, 0) == b.
    for i in 0..bpp {
        let d = row[i].wrapping_sub(prev[i]);
        out[i] = d;
        sum += u64::from((d as i8).unsigned_abs());
    }
    if sum >= limit {
        return None;
    }
    let (out_chunks, out_rem) = out[bpp..].as_chunks_mut::<FILTER_CHUNK>();
    let (cur_chunks, cur_rem) = row[bpp..].as_chunks::<FILTER_CHUNK>();
    let (a_chunks, a_rem) = row[..len - bpp].as_chunks::<FILTER_CHUNK>();
    let (b_chunks, b_rem) = prev[bpp..].as_chunks::<FILTER_CHUNK>();
    let (c_chunks, c_rem) = prev[..len - bpp].as_chunks::<FILTER_CHUNK>();
    for ((((dst, cur), a), b), c) in out_chunks.iter_mut().zip(cur_chunks).zip(a_chunks).zip(b_chunks).zip(c_chunks) {
        let mut acc = 0u32;
        for i in 0..FILTER_CHUNK {
            let d = cur[i].wrapping_sub(paeth_predictor(a[i], b[i], c[i]));
            dst[i] = d;
            acc += u32::from((d as i8).unsigned_abs());
        }
        sum += u64::from(acc);
        if sum >= limit {
            return None;
        }
    }
    for ((((dst, &cur), &a), &b), &c) in out_rem.iter_mut().zip(cur_rem).zip(a_rem).zip(b_rem).zip(c_rem) {
        let d = cur.wrapping_sub(paeth_predictor(a, b, c));
        *dst = d;
        sum += u64::from((d as i8).unsigned_abs());
    }
    (sum < limit).then_some(sum)
}

/// Filters one PNG scanline as libpng 1.6 does by default: tries None (0), Sub (1), Up (2),
/// Average (3) and Paeth (4) in order, keeping a later filter only when strictly cheaper and
/// exiting immediately on cost 0 (so all-zero rows always take None).
fn filter_row_adaptive(bpp: usize, row: &[u8], prev: Option<&[u8]>, best_buf: &mut Vec<u8>, cand_buf: &mut Vec<u8>, dst: &mut [u8]) {
    debug_assert_eq!(dst.len(), row.len() + 1);
    let mut best_cost = sum_abs_signed(row);
    if best_cost == 0 {
        dst[0] = 0;
        dst[1..].fill(0);
        return;
    }
    let mut best_filter = 0u8;

    if let Some(cost) = filter_sub_cost(bpp, row, cand_buf, best_cost) {
        best_cost = cost;
        best_filter = 1;
        std::mem::swap(best_buf, cand_buf);
        if best_cost == 0 {
            dst[0] = 1;
            dst[1..].copy_from_slice(best_buf);
            return;
        }
    }
    if let Some(prev_row) = prev
        && let Some(cost) = filter_up_cost(row, prev_row, cand_buf, best_cost)
    {
        best_cost = cost;
        best_filter = 2;
        std::mem::swap(best_buf, cand_buf);
        if best_cost == 0 {
            dst[0] = 2;
            dst[1..].copy_from_slice(best_buf);
            return;
        }
    }
    if let Some(cost) = filter_avg_cost(bpp, row, prev, cand_buf, best_cost) {
        best_cost = cost;
        best_filter = 3;
        std::mem::swap(best_buf, cand_buf);
        if best_cost == 0 {
            dst[0] = 3;
            dst[1..].copy_from_slice(best_buf);
            return;
        }
    }
    if let Some(prev_row) = prev
        && filter_paeth_cost(bpp, row, prev_row, cand_buf, best_cost).is_some()
    {
        best_filter = 4;
        std::mem::swap(best_buf, cand_buf);
    }

    dst[0] = best_filter;
    if best_filter == 0 {
        dst[1..].copy_from_slice(row);
    } else {
        dst[1..].copy_from_slice(best_buf);
    }
}

fn png_bpp(color_type: png::ColorType, bit_depth: png::BitDepth) -> Result<usize> {
    let channels: usize = match color_type {
        png::ColorType::Grayscale | png::ColorType::Indexed => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
    };
    let bytes_per_sample: usize = match bit_depth {
        png::BitDepth::Eight => 1,
        png::BitDepth::Sixteen => 2,
        _ => return Err(Error::Unsupported(format!("unsupported PNG write bit depth: {bit_depth:?}"))),
    };
    Ok(channels * bytes_per_sample)
}

fn validate_png_encode_opts(opts: &PngEncodeOptions<'_>) -> Result<(u32, u32, usize)> {
    let bpp = png_bpp(opts.color_type, opts.bit_depth)?;
    let width = u32::try_from(opts.width).map_err(|_| Error::InvalidArgument(format!("PNG width too large: {}", opts.width)))?;
    let height = u32::try_from(opts.height).map_err(|_| Error::InvalidArgument(format!("PNG height too large: {}", opts.height)))?;
    if width == 0 || height == 0 {
        return Err(Error::InvalidData(format!("PNG dimensions must be non-zero, got {}x{}", opts.width, opts.height)));
    }
    if opts.color_type == png::ColorType::Indexed {
        if opts.bit_depth == png::BitDepth::Sixteen {
            return Err(Error::Unsupported("16-bit indexed PNG is not supported".into()));
        }
        if opts.palette.is_none() {
            return Err(Error::InvalidData("PNG: indexed image requires a palette".into()));
        }
    }
    Ok((width, height, bpp))
}

fn write_png_filtered<W: std::io::Write>(
    writer: W,
    width: u32,
    height: u32,
    opts: &PngEncodeOptions<'_>,
    filtered: Vec<u8>,
    stride: usize,
    err: impl Fn(png::EncodingError) -> Error,
) -> Result<()> {
    let mut enc = png::Encoder::new(writer, width, height);
    enc.set_color(opts.color_type);
    enc.set_depth(opts.bit_depth);
    if let Some(plte) = opts.palette {
        enc.set_palette(plte);
    }
    if let Some(trns) = opts.trns {
        enc.set_trns(trns);
    }
    let compressed = crate::deflate_compress::zlib_compress_rows(&filtered, stride, opts.level);
    drop(filtered);
    let mut w = enc.write_header().map_err(&err)?;
    for chunk in compressed.chunks(MAX_IDAT_CHUNK_LEN) {
        w.write_chunk(png::chunk::IDAT, chunk).map_err(&err)?;
    }
    w.finish().map_err(&err)?;
    Ok(())
}

/// Writes a PNG whose scanlines are produced row by row by `fill_row`.
/// Uses libpng 1.6's adaptive row filtering (None for palette images) and terrio's
/// `deflate_compress::zlib_compress_rows` for IDAT compression.
pub(crate) fn write_png_rows<W: std::io::Write>(
    writer: W,
    opts: &PngEncodeOptions<'_>,
    mut fill_row: impl FnMut(usize, &mut [u8]),
    err: impl Fn(png::EncodingError) -> Error,
) -> Result<()> {
    let (width, height, bpp) = validate_png_encode_opts(opts)?;
    let row_bytes = fallible::len(&[opts.width, bpp], "the PNG image")?;
    let stride = row_bytes.checked_add(1).ok_or_else(|| Error::ResourceLimit("PNG scanline length overflow".into()))?;
    let filtered_len = fallible::len(&[opts.height, stride], "the PNG image")?;
    let mut filtered = fallible::filled(filtered_len, 0u8, "the PNG image")?;

    if opts.color_type == png::ColorType::Indexed {
        // Palette indices have no spatial continuity; match libpng 1.6's default None filter.
        for y in 0..opts.height {
            let dst = &mut filtered[y * stride..(y + 1) * stride];
            dst[0] = 0;
            fill_row(y, &mut dst[1..]);
        }
    } else {
        let mut cur_row = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
        let mut prev_row = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
        let mut best_buf = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
        let mut cand_buf = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
        for y in 0..opts.height {
            fill_row(y, &mut cur_row);
            let prev = (y > 0).then_some(prev_row.as_slice());
            filter_row_adaptive(bpp, &cur_row, prev, &mut best_buf, &mut cand_buf, &mut filtered[y * stride..(y + 1) * stride]);
            std::mem::swap(&mut prev_row, &mut cur_row);
        }
    }

    write_png_filtered(writer, width, height, opts, filtered, stride, err)
}

/// Encodes interleaved pixel bytes into a PNG byte buffer using libpng 1.6's adaptive row
/// filtering and terrio's `deflate_compress::zlib_compress_rows` at the default level (6).
pub(crate) fn encode_png_bytes(
    width: usize,
    height: usize,
    color_type: png::ColorType,
    bit_depth: png::BitDepth,
    data: &[u8],
    err: impl Fn(png::EncodingError) -> Error,
) -> Result<Vec<u8>> {
    let opts = PngEncodeOptions {
        width,
        height,
        color_type,
        bit_depth,
        level: crate::deflate_compress::Level::DEFAULT,
        palette: None,
        trns: None,
    };
    let (w_u32, h_u32, bpp) = validate_png_encode_opts(&opts)?;
    let row_bytes = fallible::len(&[width, bpp], "the PNG image")?;
    let expected = fallible::len(&[height, row_bytes], "the PNG image")?;
    if data.len() != expected {
        return Err(Error::InvalidData(format!("PNG image buffer size mismatch: expected {expected} bytes, got {}", data.len())));
    }
    let stride = row_bytes.checked_add(1).ok_or_else(|| Error::ResourceLimit("PNG scanline length overflow".into()))?;
    let filtered_len = fallible::len(&[height, stride], "the PNG image")?;
    let mut filtered = fallible::filled(filtered_len, 0u8, "the PNG image")?;

    let mut best_buf = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
    let mut cand_buf = fallible::filled(row_bytes, 0u8, "a PNG scanline")?;
    for y in 0..height {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        let prev = (y > 0).then(|| &data[(y - 1) * row_bytes..y * row_bytes]);
        filter_row_adaptive(bpp, row, prev, &mut best_buf, &mut cand_buf, &mut filtered[y * stride..(y + 1) * stride]);
    }

    let mut out = Vec::new();
    write_png_filtered(&mut out, w_u32, h_u32, &opts, filtered, stride, err)?;
    Ok(out)
}

/// Writes a PNG (Byte or UInt16, 1 to 4 bands), its world file and its CRS sidecar. Int8 bands are
/// written as Byte and other types as UInt16, rounded and saturated, with a warning (see
/// [`crate::warnings`]). `zlevel` is the `ZLEVEL` creation option: the Deflate level of the image
/// data, from 1 (the least effort) to 9 (the most), 6 when it is not given; another value is
/// refused.
pub(crate) fn write(
    r: &Raster,
    nodata: Option<f64>,
    path: &Path,
    zlevel: Option<&str>,
    georeferenced: bool,
    band_metadata: &[BandMetadata],
    color_table: &[[u8; 4]],
) -> Result<()> {
    let level = match zlevel {
        None => crate::deflate_compress::Level::DEFAULT,
        Some(z) => z
            .trim()
            .parse::<u32>()
            .ok()
            .and_then(crate::deflate_compress::Level::new)
            .ok_or_else(|| Error::InvalidArgument(format!("invalid ZLEVEL '{z}' (1 to 9)")))?,
    };
    let target = if matches!(r.data_type, DataType::U8 | DataType::I8) { DataType::U8 } else { DataType::U16 };
    let sixteen = target == DataType::U16;
    let converted;
    let r = if r.data_type == target {
        r
    } else {
        converted = common::convert_with_warning(r, target, "PNG");
        &converted
    };
    let indexed = r.bands == 1
        && !sixteen
        && !color_table.is_empty()
        && color_table.len() <= 256
        && match &r.data {
            RasterData::U8(v) => v.iter().copied().max().is_none_or(|m| usize::from(m) < color_table.len()),
            _ => false,
        };
    let color = match r.bands {
        1 if indexed => png::ColorType::Indexed,
        1 => png::ColorType::Grayscale,
        2 => png::ColorType::GrayscaleAlpha,
        3 => png::ColorType::Rgb,
        4 => png::ColorType::Rgba,
        n => return Err(Error::Unsupported(format!("PNG holds 1 to 4 bands, not {n}"))),
    };
    let mut pam_nodata = None;
    let mut palette_bytes = None;
    let mut trns_bytes = None;
    if indexed {
        let mut plte = Vec::with_capacity(color_table.len() * 3);
        let mut trns = Vec::with_capacity(color_table.len());
        let nodata_idx = nodata.filter(|nd| nd.is_finite() && *nd >= 0.0 && nd.fract() == 0.0).map(|nd| nd as usize);
        let mut transparent_count = 0usize;
        for (i, c) in color_table.iter().enumerate() {
            plte.extend_from_slice(&[c[0], c[1], c[2]]);
            let alpha = if nodata_idx == Some(i) { 0 } else { c[3] };
            if alpha == 0 {
                transparent_count += 1;
            }
            trns.push(alpha);
        }
        // As GDAL 3.13.3's PNG driver does, record explicit nodata in PAM when tRNS alone cannot
        // uniquely identify it (another palette entry is also transparent, or nodata is outside PLTE).
        let trns_encodes_nodata = nodata_idx.is_some_and(|i| i < color_table.len()) && transparent_count == 1;
        if !trns_encodes_nodata {
            pam_nodata = nodata;
        }
        palette_bytes = Some(plte);
        while trns.last() == Some(&255) {
            trns.pop();
        }
        if !trns.is_empty() {
            trns_bytes = Some(trns);
        }
    } else if let (Some(nd), png::ColorType::Grayscale) = (nodata, color)
        && nd >= 0.0
        && nd <= if sixteen { 65535.0 } else { 255.0 }
        && nd.fract() == 0.0
    {
        trns_bytes = Some((nd as u16).to_be_bytes().to_vec());
    }
    let n = r.cols * r.rows;
    let cols = r.cols;
    let bands = r.bands;
    let mut file = std::io::BufWriter::new(common::create_replacing(path)?);
    let opts = PngEncodeOptions {
        width: r.cols,
        height: r.rows,
        color_type: color,
        bit_depth: if sixteen { png::BitDepth::Sixteen } else { png::BitDepth::Eight },
        level,
        palette: palette_bytes.as_deref(),
        trns: trns_bytes.as_deref(),
    };
    write_png_rows(
        &mut file,
        &opts,
        |y, row| {
            let row_off = y * cols;
            match &r.data {
                RasterData::U8(v) => match bands {
                    1 => row.copy_from_slice(&v[row_off..row_off + cols]),
                    2 => {
                        let (b0, b1) = (&v[row_off..row_off + cols], &v[n + row_off..n + row_off + cols]);
                        for (c, px) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            px[0] = b0[c];
                            px[1] = b1[c];
                        }
                    }
                    3 => {
                        let (b0, b1, b2) =
                            (&v[row_off..row_off + cols], &v[n + row_off..n + row_off + cols], &v[2 * n + row_off..2 * n + row_off + cols]);
                        for (c, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                            px[0] = b0[c];
                            px[1] = b1[c];
                            px[2] = b2[c];
                        }
                    }
                    4 => {
                        let (b0, b1, b2, b3) = (
                            &v[row_off..row_off + cols],
                            &v[n + row_off..n + row_off + cols],
                            &v[2 * n + row_off..2 * n + row_off + cols],
                            &v[3 * n + row_off..3 * n + row_off + cols],
                        );
                        for (c, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            px[0] = b0[c];
                            px[1] = b1[c];
                            px[2] = b2[c];
                            px[3] = b3[c];
                        }
                    }
                    _ => unreachable!("checked above"),
                },
                RasterData::U16(v) => {
                    for c in 0..cols {
                        for b in 0..bands {
                            let off = (c * bands + b) * 2;
                            row[off..off + 2].copy_from_slice(&v[b * n + row_off + c].to_be_bytes());
                        }
                    }
                }
                _ => unreachable!("converted above"),
            }
        },
        |e| png_err(Some(path), e),
    )?;
    file.into_inner().map_err(std::io::IntoInnerError::into_error)?.finish()?;
    remove_stale_world_file(r, path, georeferenced)?;
    write_world_file(r, path, georeferenced)?;
    // GDAL's PNG driver does not read <ColorTable> from `.aux.xml` (only PLTE).
    common::write_pam_with_bands(path, Some(&r.crs), pam_nodata, r.bands, &r.metadata, band_metadata, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Appends a PNG chunk of `kind` and `data`, with its IEEE CRC-32, to `out`.
    fn chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        let mut crc = 0xffff_ffffu32;
        for &b in kind.iter().chain(data.iter()) {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
            }
        }
        out.extend((!crc).to_be_bytes());
    }

    /// Writes a PNG of 8-bit palette indices: `entries` colours `(i, 255 - i, 3i)`, and the
    /// alphas of a tRNS chunk.
    fn paletted(path: &Path, indices: &[u8], cols: u32, entries: usize, trns: Option<Vec<u8>>) {
        let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut enc = png::Encoder::new(file, cols, indices.len() as u32 / cols);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette((0..entries).flat_map(|i| [i as u8, 255 - i as u8, (3 * i) as u8]).collect::<Vec<u8>>());
        if let Some(t) = trns {
            enc.set_trns(t);
        }
        let mut w = enc.write_header().unwrap();
        w.write_image_data(indices).unwrap();
        w.finish().unwrap();
    }

    /// GDAL's `PNGDataset::Open`: the palette is band 1's color table, each alpha from the tRNS
    /// chunk and 255 past its end, the band's interpretation Palette; the index of the only fully
    /// transparent entry is the nodata value, and there is none when two entries are.
    #[test]
    fn reads_a_palette_as_gdal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.png");
        let cases =
            [(None, [255, 255, 255], None), (Some(vec![255, 0]), [255, 0, 255], Some(1.0)), (Some(vec![0, 0, 128]), [0, 0, 128], None)];
        for (trns, alphas, nodata) in cases {
            paletted(&p, &[0, 1, 2, 1, 0, 2], 3, 3, trns.clone());
            let ds = read(&p).unwrap();
            let expected: Vec<[u8; 4]> = (0..3).map(|i| [i as u8, 255 - i as u8, 3 * i as u8, alphas[i]]).collect();
            assert_eq!(ds.color_table, expected, "tRNS {trns:?}");
            assert_eq!(ds.band_metadata.len(), 1);
            assert_eq!(ds.band_metadata[0].color_interp.as_deref(), Some("Palette"));
            assert_eq!(ds.nodata(), nodata, "tRNS {trns:?}");
            assert_eq!(ds.has_nodata, nodata.is_some());
            let RasterData::U8(v) = &ds.raster.data else { panic!("Byte indices") };
            assert_eq!(v, &[0, 1, 2, 1, 0, 2]);
        }
        // A grayscale PNG has no color table.
        let gray = common::make_raster(3, 2, 1, RasterData::U8(vec![0, 1, 2, 3, 4, 5]), common::NO_GEOTRANSFORM, Default::default(), None)
            .unwrap();
        write(&gray, None, &p, None, true, &[], &[]).unwrap();
        let ds = read(&p).unwrap();
        assert!(ds.color_table.is_empty());
        assert!(ds.band_metadata.is_empty());
    }

    /// GDAL's `PNGRasterBand::GetColorInterpretation`: gray (left unset), gray and alpha, RGB,
    /// RGBA.
    #[test]
    fn reads_colour_interpretations_as_gdal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.png");
        let expected: [&[&str]; 4] = [&[], &["Gray", "Alpha"], &["Red", "Green", "Blue"], &["Red", "Green", "Blue", "Alpha"]];
        for (bands, names) in (1..=4).zip(expected) {
            let r = common::make_raster(2, 2, bands, RasterData::U8(vec![7; 4 * bands]), common::NO_GEOTRANSFORM, Default::default(), None)
                .unwrap();
            write(&r, None, &p, None, true, &[], &[]).unwrap();
            let ds = read(&p).unwrap();
            let got: Vec<&str> = ds.band_metadata.iter().filter_map(|m| m.color_interp.as_deref()).collect();
            assert_eq!(got, names, "{bands} bands");
            assert!(ds.color_table.is_empty());
        }
    }

    /// A COG of a paletted PNG, as GDAL's COG driver writes it: the color table carried
    /// (`Photometric` palette and its `ColorMap`), and the overviews by nearest neighbour, the
    /// driver's default for paletted rasters (`GetResampling` in `cogdriver.cpp`), not CUBIC on
    /// the indices.
    #[test]
    fn a_cog_of_a_palette_keeps_it_and_its_overviews_take_indices() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("p.png");
        // One-pixel stripes of indices 0 and 200, which cubic resampling would blend.
        let (cols, rows) = (600u32, 520u32);
        let indices: Vec<u8> = (0..rows * cols).map(|i| if i % 2 == 0 { 0 } else { 200 }).collect();
        paletted(&src, &indices, cols, 256, None);
        let ds = read(&src).unwrap();
        let out = dir.path().join("p.tif");
        let options =
            crate::RasterWriteOptions { driver: Some(RasterDriver::Cog), compression: Some("DEFLATE".into()), ..Default::default() };
        crate::write_raster_dataset(&ds, out.to_str().unwrap(), &options).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let mut dec = tiff::decoder::Decoder::new(std::io::Cursor::new(&bytes)).unwrap();
        assert_eq!(dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap(), Some(3));
        let map = dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ColorMap).unwrap().unwrap();
        assert_eq!(map.len(), 768);
        assert_eq!([map[5], map[256 + 5], map[512 + 5]], [5 * 257, 250 * 257, 15 * 257]);
        let mut lazy = crate::LazyRaster::from_tiff_bytes(bytes).unwrap().unwrap();
        assert_eq!(lazy.overviews(), vec![(300, 260)]);
        let o = lazy.read_window(crate::Window::new(0, 0, 300, 260), &crate::WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
        let RasterData::U8(v) = &o.raster.data else { panic!("Byte overview") };
        assert!(v.iter().all(|x| *x == 0 || *x == 200), "an overview value is no index: {:?}", v.iter().find(|x| **x != 0 && **x != 200));
    }

    fn rgb(cols: usize, rows: usize, v: Vec<u8>) -> Raster {
        common::make_raster(cols, rows, v.len() / (cols * rows), RasterData::U8(v), common::NO_GEOTRANSFORM, Default::default(), None)
            .unwrap()
    }

    /// A band type the driver cannot hold is written as the type terrio converts it to, and a
    /// warning names both, as GDAL 3.13.3's PNG and JPEG drivers warn (`CPLE_NotSupported`)
    /// before converting. Byte and UInt16 PNGs and Byte JPEGs are written without one.
    #[test]
    fn png_and_jpeg_warn_of_a_type_they_convert() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (RasterDriver::PNG, DataType::F32, Some(DataType::U16)),
            (RasterDriver::PNG, DataType::F64, Some(DataType::U16)),
            (RasterDriver::PNG, DataType::I16, Some(DataType::U16)),
            (RasterDriver::PNG, DataType::I32, Some(DataType::U16)),
            (RasterDriver::PNG, DataType::U32, Some(DataType::U16)),
            (RasterDriver::PNG, DataType::I8, Some(DataType::U8)),
            (RasterDriver::PNG, DataType::U8, None),
            (RasterDriver::PNG, DataType::U16, None),
            (RasterDriver::JPEG, DataType::F32, Some(DataType::U8)),
            (RasterDriver::JPEG, DataType::U16, Some(DataType::U8)),
            (RasterDriver::JPEG, DataType::I8, Some(DataType::U8)),
            (RasterDriver::JPEG, DataType::U8, None),
        ];
        for (driver, from, to) in cases {
            let values = vec![7.0; 16 * 16];
            let r =
                common::make_raster(16, 16, 1, RasterData::from_f64_vec(from, values), common::NO_GEOTRANSFORM, Default::default(), None)
                    .unwrap();
            let ds = RasterDataset::with_driver(r, RasterDriver::GTiff, false);
            let p = dir.path().join(format!("out.{}", if driver == RasterDriver::PNG { "png" } else { "jpg" }));
            let options = crate::RasterWriteOptions { driver: Some(driver), ..Default::default() };
            let _ = crate::warnings::take();
            crate::write_raster_dataset(&ds, p.to_str().unwrap(), &options).unwrap();
            let warned = crate::warnings::take();
            let back = if driver == RasterDriver::PNG { read(&p) } else { crate::drivers::jpeg::read(&p) }.unwrap();
            let name = crate::info::gdal_type_name;
            match to {
                Some(to) => {
                    assert_eq!(back.raster.data_type, to, "{driver:?} {from:?}");
                    let expected = format!(
                        "{} driver doesn't support data type {}: written as {}, rounded and saturated to its range",
                        driver.name(),
                        name(from),
                        name(to)
                    );
                    assert_eq!(warned, [expected]);
                }
                None => {
                    assert_eq!(back.raster.data_type, from, "{driver:?} {from:?}");
                    assert!(warned.is_empty(), "{driver:?} {from:?}: {warned:?}");
                }
            }
            assert_eq!(back.raster.data.to_f64_vec()[0], 7.0, "{driver:?} {from:?}");
        }
    }

    /// Through the public write path: `ZLEVEL` sets the Deflate level of the image data, 1 to 9,
    /// 6 when it is not given, and the pixels read back the same at every level. A level out of
    /// range is refused.
    #[test]
    fn png_write_path_takes_the_zlevel_option() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (96, 64);
        let mut x = 11u64;
        let v: Vec<u8> = (0..3 * cols * rows)
            .map(|i| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((i % cols) * 2 + (i / cols % rows) + (x >> 62) as usize) as u8
            })
            .collect();
        let ds = RasterDataset::with_driver(rgb(cols, rows, v.clone()), RasterDriver::GTiff, false);
        let write = |zlevel: Option<&str>| {
            let p = dir.path().join("z.png");
            let options = crate::RasterWriteOptions {
                driver: Some(RasterDriver::PNG),
                creation_options: zlevel.map(|z| ("zlevel".to_string(), z.to_string())).into_iter().collect(),
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, p.to_str().unwrap(), &options).map(|()| std::fs::read(&p).unwrap())
        };
        let levels: Vec<Vec<u8>> = (1..=9).map(|l| write(Some(&l.to_string())).unwrap()).collect();
        assert_eq!(write(None).unwrap(), levels[5]);
        assert_ne!(levels[0], levels[8]);
        assert!(levels[8].len() <= levels[0].len());
        for (l, bytes) in levels.iter().enumerate() {
            let p = dir.path().join("back.png");
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(read(&p).unwrap().raster.data.to_f64_vec(), ds.raster.data.to_f64_vec(), "ZLEVEL {}", l + 1);
        }
        for z in ["0", "10", "fast"] {
            let error = write(Some(z)).unwrap_err().to_string();
            assert!(error.contains(&format!("invalid ZLEVEL '{z}'")), "{error}");
        }
    }

    /// Non-interlaced PNGs of every color type and bit depth (1/2/4/8/16-bit grayscale, gray+alpha,
    /// RGB, RGBA, and paletted with tRNS) open lazily via both path and in-memory bytes, keep world
    /// file and PAM metadata, and match eager reads across forward, horizontal, and backward windows.
    #[test]
    fn lazy_png_reads_all_color_types_bit_depths_and_windows() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (37u32, 29u32);
        let write_png =
            |path: &Path, color: png::ColorType, depth: png::BitDepth, palette: Option<Vec<u8>>, trns: Option<Vec<u8>>, data: &[u8]| {
                let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
                let mut enc = png::Encoder::new(file, cols, rows);
                enc.set_color(color);
                enc.set_depth(depth);
                if let Some(p) = palette {
                    enc.set_palette(p);
                }
                if let Some(t) = trns {
                    enc.set_trns(t);
                }
                let mut w = enc.write_header().unwrap();
                w.write_image_data(data).unwrap();
                w.finish().unwrap();
            };

        // 1-bit, 2-bit, 4-bit grayscale (packed scanlines)
        for (bits, depth) in [(1usize, png::BitDepth::One), (2, png::BitDepth::Two), (4, png::BitDepth::Four)] {
            let row_bytes = (cols as usize * bits).div_ceil(8);
            let mut raw = vec![0u8; row_bytes * rows as usize];
            for (i, b) in raw.iter_mut().enumerate() {
                *b = ((i * 53 + 17) % 256) as u8;
            }
            let p = dir.path().join(format!("gray_{bits}b.png"));
            write_png(&p, png::ColorType::Grayscale, depth, None, None, &raw);
            let eager = read(&p).unwrap();
            let mut lazy = crate::LazyRaster::open(p.to_str().unwrap()).unwrap();
            assert!(lazy.is_lazy(), "{bits}-bit gray");
            assert!(lazy.reads_by_window(), "{bits}-bit gray");
            assert_eq!(lazy.block_size(), Some((cols as usize, 1)));
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{bits}-bit gray");
            // Backward + middle window
            let w1 = lazy.read_window(crate::Window::new(5, 18, 17, 9), &crate::WindowOptions::default()).unwrap();
            let w2 = lazy.read_window(crate::Window::new(3, 2, 11, 7), &crate::WindowOptions::default()).unwrap();
            for (win, ds) in [(crate::Window::new(5, 18, 17, 9), w1), (crate::Window::new(3, 2, 11, 7), w2)] {
                for r in 0..win.height {
                    for c in 0..win.width {
                        assert_eq!(
                            ds.raster.get(0, r as isize, c as isize),
                            eager.raster.get(0, (win.y + r) as isize, (win.x + c) as isize)
                        );
                    }
                }
            }
        }

        // 16-bit grayscale with tRNS nodata + worldfile + PAM CRS
        let g16: Vec<u8> = (0..cols * rows).flat_map(|i| (((i * 257) % 65536) as u16).to_be_bytes()).collect();
        let p16 = dir.path().join("g16.png");
        write_png(&p16, png::ColorType::Grayscale, png::BitDepth::Sixteen, None, Some(42u16.to_be_bytes().to_vec()), &g16);
        std::fs::write(dir.path().join("g16.pgw"), "2.0\n0.0\n0.0\n-2.0\n101.0\n199.0\n").unwrap();
        let eager = read(&p16).unwrap();
        let mut lazy = crate::LazyRaster::open(p16.to_str().unwrap()).unwrap();
        assert!(lazy.is_lazy());
        assert!(lazy.geotransform_present());
        assert_eq!(lazy.geo_transform(), eager.geo_transform());
        assert_eq!(lazy.nodata(), Some(42.0));
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());

        // 8-bit RGBA & Gray+Alpha (alpha_band + horizontal same-row reads + single band)
        let rgba: Vec<u8> = (0..cols * rows * 4).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        let prgba = dir.path().join("rgba.png");
        write_png(&prgba, png::ColorType::Rgba, png::BitDepth::Eight, None, None, &rgba);
        let eager = read(&prgba).unwrap();
        let mut lazy = crate::LazyRaster::open(prgba.to_str().unwrap()).unwrap();
        assert!(lazy.is_lazy());
        assert_eq!(lazy.alpha_band(), Some(4));
        // Two adjacent horizontal windows on the exact same row (hits cached scanline without reopening)
        let left = lazy.read_window(crate::Window::new(0, 10, 15, 1), &crate::WindowOptions { bands: vec![4, 1], overview: None }).unwrap();
        let right =
            lazy.read_window(crate::Window::new(15, 10, 15, 1), &crate::WindowOptions { bands: vec![4, 1], overview: None }).unwrap();
        for c in 0..15 {
            assert_eq!(left.raster.get(0, 0, c as isize), eager.raster.get(3, 10, c as isize));
            assert_eq!(left.raster.get(1, 0, c as isize), eager.raster.get(0, 10, c as isize));
            assert_eq!(right.raster.get(0, 0, c as isize), eager.raster.get(3, 10, (15 + c) as isize));
            assert_eq!(right.raster.get(1, 0, c as isize), eager.raster.get(0, 10, (15 + c) as isize));
        }

        // Paletted PNG with tRNS via both file and in-memory bytes
        let pal_path = dir.path().join("pal.png");
        let indices: Vec<u8> = (0..cols * rows).map(|i| (i % 4) as u8).collect();
        paletted(&pal_path, &indices, cols, 4, Some(vec![255, 0, 255, 128]));
        let eager = read(&pal_path).unwrap();
        let mut lazy_file = crate::LazyRaster::open(pal_path.to_str().unwrap()).unwrap();
        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(std::fs::read(&pal_path).unwrap(), "pal.png").unwrap();
        for lazy in [&mut lazy_file, &mut lazy_mem] {
            assert!(lazy.is_lazy());
            assert_eq!(lazy.color_table(), eager.color_table.as_slice());
            assert_eq!(lazy.nodata(), Some(1.0));
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
        }
    }

    /// A genuine Adam7 interlaced PNG falls back to the eager reader (`is_lazy() == false`) and
    /// still decodes every pixel accurately.
    #[test]
    fn interlaced_png_stays_eager_and_matches_values() {
        use std::io::Write;
        // 4x4 8-bit grayscale grid with pixel (r, c) = r * 10 + c.
        let px = |r: u8, c: u8| r * 10 + c;
        // Adam7 passes for 4x4:
        // Pass 1: (0,0)
        // Pass 4: (0,2)
        // Pass 5: (2,0), (2,2)
        // Pass 6: (0,1),(0,3) and (2,1),(2,3)
        // Pass 7: (1,0..4) and (3,0..4)
        let raw_idat = vec![
            0,
            px(0, 0),
            0,
            px(0, 2),
            0,
            px(2, 0),
            px(2, 2),
            0,
            px(0, 1),
            px(0, 3),
            0,
            px(2, 1),
            px(2, 3),
            0,
            px(1, 0),
            px(1, 1),
            px(1, 2),
            px(1, 3),
            0,
            px(3, 0),
            px(3, 1),
            px(3, 2),
            px(3, 3),
        ];
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw_idat).unwrap();
        let compressed = z.finish().unwrap();

        let mut png_bytes = PNG_MAGIC.to_vec();
        let ihdr = [0, 0, 0, 4, 0, 0, 0, 4, 8, 0, 0, 0, 1]; // 4x4, 8-bit gray, interlace=1 (Adam7)
        chunk(b"IHDR", &ihdr, &mut png_bytes);
        chunk(b"IDAT", &compressed, &mut png_bytes);
        chunk(b"IEND", &[], &mut png_bytes);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adam7.png");
        std::fs::write(&path, &png_bytes).unwrap();
        let expected: Vec<f64> = (0..4u8).flat_map(|r| (0..4u8).map(move |c| px(r, c) as f64)).collect();

        let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(!lazy.is_lazy(), "interlaced PNG should stay eager");
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), expected);
        // Read whole at open, it is returned read (see `crate::open_raster_by_window`).
        assert!(crate::open_raster_by_window(path.to_str().unwrap()).is_some_and(|r| !r.is_lazy()));

        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(png_bytes, "adam7.png").unwrap();
        assert!(!lazy_mem.is_lazy(), "in-memory interlaced PNG should stay eager");
        assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), expected);
    }

    /// A band-subset strip read of a multi-band PNG caches the strip's scanlines for the other
    /// bands, and a later read past that strip streams rows and releases the strip buffer.
    #[test]
    fn png_strip_cache_is_released_by_a_read_past_the_strip() {
        use crate::cog::WindowSource;
        let (cols, rows) = (16usize, 12usize);
        let mut encoded = Vec::new();
        let mut enc = png::Encoder::new(&mut encoded, cols as u32, rows as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let pixels: Vec<u8> = (0..cols * rows * 3).map(|i| (i % 251) as u8).collect();
        enc.write_header().unwrap().write_image_data(&pixels).unwrap();
        let (mut window, _) = PngWindow::open(ByteSource::Bytes(SharedBytes(Arc::new(encoded)))).unwrap().unwrap();
        let line_size = cols * 3;
        let buffer_len = |w: &mut PngWindow| w.stream.get_mut().unwrap().as_ref().map(|s| (s.row_buf.len(), s.row_buf.capacity()));

        let band = |b: usize, y: usize| (0..cols).map(|x| pixels[(y * cols + x) * 3 + b - 1] as f64).collect::<Vec<_>>();
        let strip = window.read(0, crate::Window::new(0, 0, cols, 6), &[1]).unwrap();
        assert_eq!(&strip.to_f64_vec()[..cols], band(1, 0).as_slice());
        assert_eq!(buffer_len(&mut window).unwrap().0, 6 * line_size);
        let green = window.read(0, crate::Window::new(0, 0, cols, 6), &[2]).unwrap();
        assert_eq!(&green.to_f64_vec()[5 * cols..], band(2, 5).as_slice());
        assert_eq!(window.decoder_opens.load(std::sync::atomic::Ordering::Relaxed), 1, "the second band reads the cached strip");

        let next = window.read(0, crate::Window::new(0, 6, cols, 2), &[1, 2, 3]).unwrap();
        assert_eq!(&next.to_f64_vec()[..cols], band(1, 6).as_slice());
        assert_eq!(buffer_len(&mut window).unwrap(), (line_size, line_size), "the strip buffer is released");
    }

    /// When the in-memory lazy PNG probe declines (an Adam7 PNG), it returns the caller's original
    /// `Vec<u8>` buffer without copying.
    #[test]
    fn in_memory_interlaced_png_fallback_returns_original_buffer_without_copying() {
        use std::io::Write;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&[0, 1]).unwrap();
        let compressed = z.finish().unwrap();
        let mut adam7 = PNG_MAGIC.to_vec();
        chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 1], &mut adam7);
        chunk(b"IDAT", &compressed, &mut adam7);
        chunk(b"IEND", &[], &mut adam7);
        let png_ptr = adam7.as_ptr();
        let returned_png = match open_lazy_png_bytes(adam7).unwrap() {
            LazyOpen::Lazy(_) => panic!("Adam7 PNG should decline lazy open"),
            LazyOpen::Eager(buf) => buf,
        };
        assert_eq!(returned_png.as_ptr(), png_ptr, "Adam7 fallback must return the original Vec without copying");
    }

    /// Deferred PNG and JPEG reads (including PNG reopens on backward seeks and JPEG overview
    /// switches) stay bound to the file opened at `LazyRaster::open` time even if the path is
    /// later replaced on disk.
    #[cfg(unix)]
    #[test]
    fn deferred_png_and_jpeg_reads_stay_bound_to_opened_file_after_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (300usize, 300usize);

        // PNG: original filled with 25, replacement filled with 210.
        let png_path = dir.path().join("img.png");
        let png_repl = dir.path().join("repl.png");
        let write_gray_png = |path: &Path, val: u8| {
            let file = std::fs::File::create(path).unwrap();
            let mut enc = png::Encoder::new(file, cols as u32, rows as u32);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&vec![val; cols * rows]).unwrap();
        };
        write_gray_png(&png_path, 25);
        write_gray_png(&png_repl, 210);
        let mut png_lazy = crate::LazyRaster::open(png_path.to_str().unwrap()).unwrap();
        assert!(png_lazy.is_lazy());
        std::fs::rename(&png_repl, &png_path).unwrap();

        let w1 = png_lazy.read_window(crate::Window::new(0, 100, 16, 16), &crate::WindowOptions::default()).unwrap();
        let w2 = png_lazy.read_window(crate::Window::new(0, 0, 16, 16), &crate::WindowOptions::default()).unwrap();
        assert!(w1.raster.data.to_f64_vec().iter().all(|&v| v == 25.0));
        assert!(w2.raster.data.to_f64_vec().iter().all(|&v| v == 25.0));
        let mut png_new = crate::LazyRaster::open(png_path.to_str().unwrap()).unwrap();
        let w_new = png_new.read_window(crate::Window::new(0, 0, 16, 16), &crate::WindowOptions::default()).unwrap();
        assert!(w_new.raster.data.to_f64_vec().iter().all(|&v| v == 210.0));

        // JPEG (300x300 -> overview 0 at 150x150): original filled with 30, replacement with 220.
        let jpg_path = dir.path().join("img.jpg");
        let jpg_repl = dir.path().join("repl.jpg");
        let write_gray_jpg = |path: &Path, val: u8| {
            let enc = jpeg_encoder::Encoder::new_file(path, 95).unwrap();
            enc.encode(&vec![val; cols * rows], cols as u16, rows as u16, jpeg_encoder::ColorType::Luma).unwrap();
        };
        write_gray_jpg(&jpg_path, 30);
        write_gray_jpg(&jpg_repl, 220);
        let mut jpg_lazy = crate::LazyRaster::open(jpg_path.to_str().unwrap()).unwrap();
        assert!(jpg_lazy.is_lazy());
        assert_eq!(jpg_lazy.overviews(), vec![(150, 150)]);
        std::fs::rename(&jpg_repl, &jpg_path).unwrap();

        let full = jpg_lazy.read_window(crate::Window::new(0, 0, 16, 16), &crate::WindowOptions::default()).unwrap();
        let ovr =
            jpg_lazy.read_window(crate::Window::new(0, 0, 16, 16), &crate::WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
        assert!(full.raster.data.to_f64_vec().iter().all(|&v| (v - 30.0).abs() <= 2.0));
        assert!(ovr.raster.data.to_f64_vec().iter().all(|&v| (v - 30.0).abs() <= 2.0));
        let mut jpg_new = crate::LazyRaster::open(jpg_path.to_str().unwrap()).unwrap();
        let new_full = jpg_new.read_window(crate::Window::new(0, 0, 16, 16), &crate::WindowOptions::default()).unwrap();
        assert!(new_full.raster.data.to_f64_vec().iter().all(|&v| (v - 220.0).abs() <= 2.0));
    }

    /// A PNG or JPEG copied by window to a GeoTIFF keeps its `.aux.xml` dataset metadata items,
    /// as its eager read gives them.
    #[test]
    fn png_and_jpeg_copied_by_window_keep_pam_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (16usize, 12usize);
        let pixels = vec![42u8; cols * rows];
        let pam_xml = "<PAMDataset><Metadata><MDI key=\"DS_KEY\">value</MDI></Metadata></PAMDataset>\n";
        let png_path = dir.path().join("meta.png");
        let mut enc = png::Encoder::new(std::fs::File::create(&png_path).unwrap(), cols as u32, rows as u32);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&pixels).unwrap();
        std::fs::write(dir.path().join("meta.png.aux.xml"), pam_xml).unwrap();
        let jpg_path = dir.path().join("meta.jpg");
        let enc = jpeg_encoder::Encoder::new_file(&jpg_path, 90).unwrap();
        enc.encode(&pixels, cols as u16, rows as u16, jpeg_encoder::ColorType::Luma).unwrap();
        std::fs::write(dir.path().join("meta.jpg.aux.xml"), pam_xml).unwrap();
        let item = ("DS_KEY".to_string(), "value".to_string());
        for (label, src) in [("png", &png_path), ("jpeg", &jpg_path)] {
            let src = src.to_str().unwrap();
            let eager = match crate::open(src).unwrap() {
                crate::Dataset::Raster(r) => r,
                _ => panic!("{label} is a raster"),
            };
            assert!(eager.raster.metadata.contains(&item), "{label} eager read");
            let mut r = crate::open_raster_by_window(src).expect("copied by window");
            let out = dir.path().join(format!("{label}.tif"));
            r.write(out.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
            let written = crate::LazyRaster::open(out.to_str().unwrap()).unwrap();
            assert!(written.header().raster.metadata.contains(&item), "{label} written by window");
        }
    }

    /// Lazy PNG and JPEG rasters whose geotransform comes only from a PAM `.aux.xml` sidecar
    /// (with no world file and no CRS) report `geotransform_present() == true` and preserve that
    /// transform when exported to GeoTIFF, while unreferenced sources stay unreferenced.
    #[test]
    fn lazy_png_and_jpeg_preserve_pam_geotransform_on_export() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (16usize, 12usize);
        let pixels = vec![42u8; cols * rows];
        let pam_gt = [500_000.0, 2.5, 0.0, 4_000_000.0, 0.0, -2.5];
        let pam_xml = "<PAMDataset><GeoTransform>500000.0, 2.5, 0.0, 4000000.0, 0.0, -2.5</GeoTransform></PAMDataset>\n";

        let png_pam = dir.path().join("pam.png");
        let png_plain = dir.path().join("plain.png");
        for path in [&png_pam, &png_plain] {
            let file = std::fs::File::create(path).unwrap();
            let mut enc = png::Encoder::new(file, cols as u32, rows as u32);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&pixels).unwrap();
        }
        std::fs::write(dir.path().join("pam.png.aux.xml"), pam_xml).unwrap();

        let jpg_pam = dir.path().join("pam.jpg");
        let jpg_plain = dir.path().join("plain.jpg");
        for path in [&jpg_pam, &jpg_plain] {
            let enc = jpeg_encoder::Encoder::new_file(path, 90).unwrap();
            enc.encode(&pixels, cols as u16, rows as u16, jpeg_encoder::ColorType::Luma).unwrap();
        }
        std::fs::write(dir.path().join("pam.jpg.aux.xml"), pam_xml).unwrap();

        for (label, src_path) in [("png", &png_pam), ("jpeg", &jpg_pam)] {
            let lazy = crate::LazyRaster::open(src_path.to_str().unwrap()).unwrap();
            assert!(lazy.is_lazy(), "{label} should open lazily");
            assert!(lazy.geotransform_present(), "{label} PAM transform must report geotransform_present");
            assert!(lazy.has_geo_transform(), "{label} PAM transform must report has_geo_transform");
            assert_eq!(lazy.geo_transform(), pam_gt, "{label} lazy geo_transform");

            let out_tif = dir.path().join(format!("{label}_pam_out.tif"));
            crate::ops::translate::translate_path_to_file(
                src_path.to_str().unwrap(),
                &crate::ops::translate::TranslateOptions::default(),
                crate::ops::overview::OverviewSelection::Auto,
                out_tif.to_str().unwrap(),
                &crate::RasterWriteOptions::default(),
            )
            .unwrap();
            let exported = crate::LazyRaster::open(out_tif.to_str().unwrap()).unwrap();
            assert!(exported.geotransform_present(), "{label} exported GeoTIFF must stay referenced");
            assert_eq!(exported.geo_transform(), pam_gt, "{label} exported GeoTIFF must keep PAM transform");
        }

        for (label, src_path) in [("png", &png_plain), ("jpeg", &jpg_plain)] {
            let lazy = crate::LazyRaster::open(src_path.to_str().unwrap()).unwrap();
            assert!(lazy.is_lazy(), "{label} plain should open lazily");
            assert!(!lazy.geotransform_present(), "{label} plain must report unreferenced");

            let out_tif = dir.path().join(format!("{label}_plain_out.tif"));
            crate::ops::translate::translate_path_to_file(
                src_path.to_str().unwrap(),
                &crate::ops::translate::TranslateOptions::default(),
                crate::ops::overview::OverviewSelection::Auto,
                out_tif.to_str().unwrap(),
                &crate::RasterWriteOptions::default(),
            )
            .unwrap();
            let exported = crate::LazyRaster::open(out_tif.to_str().unwrap()).unwrap();
            assert!(!exported.geotransform_present(), "{label} plain exported GeoTIFF must stay unreferenced");
        }
    }

    #[test]
    fn out_of_range_palette_indices_fall_back_to_grayscale() {
        // Pixel value 10 exceeds the 3-entry color table: falls through to a valid grayscale PNG
        // rather than writing an invalid PLTE index, and does not write a PAM <ColorTable> that
        // GDAL's PNG driver ignores.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("short_ct.png");
        let palette = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let r = common::make_raster(2, 2, 1, RasterData::U8(vec![0, 1, 2, 10]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        write(&r, None, &p, None, false, &[], &palette).unwrap();
        // Verify the PNG itself is valid grayscale (not Indexed with an out-of-range PLTE index).
        let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&p).unwrap()));
        let reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().color_type, png::ColorType::Grayscale);
        let ds = crate::open_raster(p.to_str().unwrap()).unwrap();
        let RasterData::U8(vals) = &ds.raster.data else { panic!("expected U8") };
        assert_eq!(vals, &[0, 1, 2, 10]);
        assert!(ds.color_table.is_empty());
    }

    #[test]
    fn indexed_png_preserves_explicit_nodata_when_another_entry_is_transparent() {
        // Palette entry 0 is transparent and explicit nodata is 2: both entries stay transparent
        // in tRNS, and PAM records NoDataValue=2 so reopening restores nodata=2 (matching GDAL 3.13.3).
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("two_trans.png");
        let palette = vec![[255, 0, 0, 0], [0, 255, 0, 255], [0, 0, 255, 255]];
        let r =
            common::make_raster(3, 1, 1, RasterData::U8(vec![0, 1, 2]), common::NO_GEOTRANSFORM, Default::default(), Some(2.0)).unwrap();
        write(&r, Some(2.0), &p, None, false, &[], &palette).unwrap();
        assert!(dir.path().join("two_trans.png.aux.xml").is_file());
        let ds = crate::open_raster(p.to_str().unwrap()).unwrap();
        assert_eq!(ds.nodata(), Some(2.0));
        assert_eq!(ds.color_table, vec![[255, 0, 0, 0], [0, 255, 0, 255], [0, 0, 255, 0]]);

        // Opaque palette with explicit nodata=2: tRNS alone uniquely identifies nodata, so no PAM
        // sidecar is needed (matching GDAL 3.13.3).
        let p2 = dir.path().join("one_trans.png");
        let opaque = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        write(&r, Some(2.0), &p2, None, false, &[], &opaque).unwrap();
        assert!(!dir.path().join("one_trans.png.aux.xml").exists());
        let ds2 = crate::open_raster(p2.to_str().unwrap()).unwrap();
        assert_eq!(ds2.nodata(), Some(2.0));
        assert_eq!(ds2.color_table, vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 0]]);
    }

    #[test]
    fn lazy_png_and_jpeg_preserve_pam_color_table_categories_and_rat() {
        let dir = tempfile::tempdir().unwrap();
        let palette = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let categories = vec!["water".to_string(), "forest".to_string(), "urban".to_string()];
        let rat = crate::RasterAttributeTable {
            table_type: crate::RatTableType::Thematic,
            linear_binning: None,
            columns: vec![
                crate::RatColumn { name: "Value".into(), field_type: crate::RatFieldType::Integer, usage: crate::RatFieldUsage::MinMax },
                crate::RatColumn { name: "Class".into(), field_type: crate::RatFieldType::String, usage: crate::RatFieldUsage::Name },
            ],
            rows: vec![
                vec![crate::RatValue::Integer(0), crate::RatValue::String("water".into())],
                vec![crate::RatValue::Integer(1), crate::RatValue::String("forest".into())],
            ],
        };
        let band_meta = vec![BandMetadata { categories: categories.clone(), rat: Some(rat.clone()), ..Default::default() }];

        // Grayscale PNG fallback (pixel value 10 outside 3-entry palette) stores CategoryNames and
        // the RAT in PAM; lazy open exposes them. GDAL's PNG driver reads no PAM ColorTable, so the
        // band has no color table, lazily or eagerly.
        let p_gray = dir.path().join("pam_gray.png");
        let r_gray =
            common::make_raster(2, 2, 1, RasterData::U8(vec![0, 1, 2, 10]), [100.0, 2.0, 0.0, 200.0, 0.0, -2.0], Default::default(), None)
                .unwrap();
        write(&r_gray, None, &p_gray, None, true, &band_meta, &palette).unwrap();
        let mut lazy_gray = crate::LazyRaster::open(p_gray.to_str().unwrap()).unwrap();
        assert!(lazy_gray.is_lazy());
        assert!(!lazy_gray.has_color_table_metadata());
        assert!(lazy_gray.geotransform_present());
        assert!(lazy_gray.color_table().is_empty());
        assert!(crate::open_raster(p_gray.to_str().unwrap()).unwrap().color_table.is_empty());
        assert_eq!(lazy_gray.band_categories(1), categories.as_slice());
        assert_eq!(lazy_gray.band_rat(1), Some(&rat));
        let full_gray = lazy_gray.read().unwrap();
        assert!(full_gray.color_table.is_empty());
        assert_eq!(full_gray.band_categories(1), categories.as_slice());
        assert_eq!(full_gray.band_rat(1), Some(&rat));

        // Indexed PNG with two transparent entries records explicit nodata alongside categories/RAT in PAM.
        let p_idx = dir.path().join("pam_idx.png");
        let idx_palette = vec![[255, 0, 0, 0], [0, 255, 0, 255], [0, 0, 255, 255]];
        let r_idx =
            common::make_raster(3, 1, 1, RasterData::U8(vec![0, 1, 2]), common::NO_GEOTRANSFORM, Default::default(), Some(2.0)).unwrap();
        write(&r_idx, Some(2.0), &p_idx, None, false, &band_meta, &idx_palette).unwrap();
        let lazy_idx = crate::LazyRaster::open(p_idx.to_str().unwrap()).unwrap();
        assert!(lazy_idx.is_lazy());
        assert!(lazy_idx.has_color_table_metadata());
        assert!(!lazy_idx.geotransform_present());
        assert_eq!(lazy_idx.nodata(), Some(2.0));
        assert_eq!(lazy_idx.color_table(), &[[255, 0, 0, 0], [0, 255, 0, 255], [0, 0, 255, 0]]);
        assert_eq!(lazy_idx.band_categories(1), categories.as_slice());
        assert_eq!(lazy_idx.band_rat(1), Some(&rat));

        // JPEG with PAM categories and RAT opens lazily and preserves them.
        let p_jpg = dir.path().join("pam.jpg");
        let r_jpg = common::make_raster(8, 8, 1, RasterData::U8(vec![42; 64]), [50.0, 1.0, 0.0, 80.0, 0.0, -1.0], Default::default(), None)
            .unwrap();
        crate::drivers::jpeg::write(&r_jpg, &p_jpg, Some("90"), true, &band_meta).unwrap();
        let mut lazy_jpg = crate::LazyRaster::open(p_jpg.to_str().unwrap()).unwrap();
        assert!(lazy_jpg.is_lazy());
        assert!(lazy_jpg.geotransform_present());
        assert_eq!(lazy_jpg.band_categories(1), categories.as_slice());
        assert_eq!(lazy_jpg.band_rat(1), Some(&rat));
        let full_jpg = lazy_jpg.read().unwrap();
        assert_eq!(full_jpg.band_categories(1), categories.as_slice());
        assert_eq!(full_jpg.band_rat(1), Some(&rat));
    }

    /// Completing a full-width read through the final row of a lazy PNG validates the end of the
    /// IDAT stream (CRC and zlib trailer) before dropping the decoder, rejecting corrupt or
    /// truncated trailing IDAT data just as the eager reader does.
    #[test]
    fn lazy_png_validates_trailing_idat_on_final_row() {
        let mut valid = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut valid, 8, 4);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&(0u8..32).collect::<Vec<_>>()).unwrap();
        }
        // Locate the IDAT chunk (right after 8-byte signature + 25-byte IHDR chunk = offset 33).
        assert_eq!(&valid[37..41], b"IDAT");
        let idat_len = u32::from_be_bytes(valid[33..37].try_into().unwrap()) as usize;
        let idat_crc_offset = 41 + idat_len;

        // 1. Corrupt the final IDAT chunk's CRC byte: the last pixel row still decompresses,
        //    so only finishing the IDAT stream catches the CRC error.
        let dir = tempfile::tempdir().unwrap();
        let mut bad_crc = valid.clone();
        bad_crc[idat_crc_offset + 3] ^= 0x01;
        let bad_crc_path = dir.path().join("bad_crc.png");
        std::fs::write(&bad_crc_path, &bad_crc).unwrap();
        let eager_err = read(&bad_crc_path).unwrap_err();
        assert!(matches!(eager_err, Error::InvalidData(_)));
        let mut lazy_crc = match open_lazy_png_bytes(bad_crc).unwrap() {
            LazyOpen::Lazy(r) => r,
            LazyOpen::Eager(_) => panic!("non-interlaced PNG should open lazily"),
        };
        let lazy_err = lazy_crc.read_window(crate::Window::new(0, 0, 8, 4), &crate::WindowOptions::default()).unwrap_err();
        assert!(matches!(lazy_err, Error::InvalidData(_)), "expected InvalidData for corrupt IDAT CRC, got {lazy_err:?}");

        // 2. Truncate the file inside the IDAT CRC / IEND trailer after the compressed rows.
        let truncated = valid[..idat_crc_offset + 2].to_vec();
        let trunc_path = dir.path().join("truncated.png");
        std::fs::write(&trunc_path, &truncated).unwrap();
        assert!(read(&trunc_path).is_err());
        let mut lazy_trunc = match open_lazy_png_bytes(truncated).unwrap() {
            LazyOpen::Lazy(r) => r,
            LazyOpen::Eager(_) => panic!("non-interlaced PNG should open lazily"),
        };
        let trunc_err = lazy_trunc.read_window(crate::Window::new(0, 0, 8, 4), &crate::WindowOptions::default()).unwrap_err();
        assert!(matches!(trunc_err, Error::InvalidData(_)), "expected InvalidData for truncated IDAT, got {trunc_err:?}");

        // 3. Partial-width horizontal reads across the final row still keep the decoder alive
        //    for the left tile and finish/validate once the right edge completes.
        let mut lazy_ok = match open_lazy_png_bytes(valid).unwrap() {
            LazyOpen::Lazy(r) => r,
            LazyOpen::Eager(_) => panic!("valid non-interlaced PNG should open lazily"),
        };
        let left = lazy_ok.read_window(crate::Window::new(0, 3, 4, 1), &crate::WindowOptions::default()).unwrap();
        let right = lazy_ok.read_window(crate::Window::new(4, 3, 4, 1), &crate::WindowOptions::default()).unwrap();
        assert_eq!(left.raster.data.to_f64_vec(), vec![24.0, 25.0, 26.0, 27.0]);
        assert_eq!(right.raster.data.to_f64_vec(), vec![28.0, 29.0, 30.0, 31.0]);
    }

    /// Band-by-band strip reads of a multi-band non-interlaced PNG (as a VRT performs when writing
    /// strips) decode each row once instead of restarting the PNG decoder from row 0 for bands 2+.
    #[test]
    fn lazy_png_multiband_strip_reads_decode_each_row_once() {
        use crate::cog::WindowSource;
        let (cols, rows) = (32usize, 64usize);
        let mut rgb = Vec::with_capacity(cols * rows * 3);
        for r in 0..rows {
            for c in 0..cols {
                rgb.push(((r * 5 + c) % 256) as u8);
                rgb.push(((r * 3 + c * 2) % 256) as u8);
                rgb.push(((r ^ (c * 7)) % 256) as u8);
            }
        }
        let mut encoded = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut encoded, cols as u32, rows as u32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        }
        let (mut win, _) = PngWindow::open(ByteSource::Bytes(SharedBytes(Arc::new(encoded)))).unwrap().unwrap();

        // Simulate VRT strip writes: 16-row strips, reading band 1, then band 2, then band 3.
        for y0 in (0..rows).step_by(16) {
            let h = 16.min(rows - y0);
            for band in 1..=3 {
                let data = win.read(0, crate::Window::new(0, y0, cols, h), &[band]).unwrap();
                let RasterData::U8(got) = data else { panic!("expected U8") };
                let expected: Vec<u8> =
                    (y0..y0 + h).flat_map(|r| (0..cols).map(|c| rgb[(r * cols + c) * 3 + (band - 1)]).collect::<Vec<_>>()).collect();
                assert_eq!(got, expected, "strip y0={y0} band={band}");
            }
        }
        assert_eq!(win.decoder_opens.load(std::sync::atomic::Ordering::Relaxed), 1, "PNG decoder must open only once");
        assert_eq!(win.rows_decoded.load(std::sync::atomic::Ordering::Relaxed), rows, "every PNG row must decode only once");
    }

    /// Extracts concatenated `IDAT` chunk payloads and decompresses them to raw filtered scanlines.
    fn extract_idat_and_filtered_rows(png_bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        assert!(png_bytes.starts_with(PNG_MAGIC));
        let mut pos = 8usize;
        let mut idat = Vec::new();
        while pos + 8 <= png_bytes.len() {
            let len = u32::from_be_bytes(png_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &png_bytes[pos + 4..pos + 8];
            if kind == b"IDAT" {
                idat.extend_from_slice(&png_bytes[pos + 8..pos + 8 + len]);
            }
            pos += 12 + len;
        }
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(idat.as_slice()).read_to_end(&mut decoded).unwrap();
        (idat, decoded)
    }

    #[test]
    fn paeth_predictor_matches_rfc_2083() {
        let samples: Vec<u8> =
            [0u8, 1, 2, 17, 63, 64, 127, 128, 129, 191, 192, 238, 253, 254, 255].into_iter().chain((0u8..=255).step_by(11)).collect();
        for &a in &samples {
            for &b in &samples {
                for &c in &samples {
                    let p = i32::from(a) + i32::from(b) - i32::from(c);
                    let pa = (p - i32::from(a)).abs();
                    let pb = (p - i32::from(b)).abs();
                    let pc = (p - i32::from(c)).abs();
                    let expected = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    assert_eq!(paeth_predictor(a, b, c), expected, "a={a} b={b} c={c}");
                }
            }
        }
    }

    /// All-zero rows pick filter None (0), ramps and empty tiles match compact IDAT sizes, and
    /// tie-breaking strictly prefers earlier filters in None, Sub, Up, Average, Paeth order
    /// (matching libpng 1.6).
    #[test]
    fn adaptive_filter_picks_none_for_zero_rows_and_compacts_idat() {
        let dir = tempfile::tempdir().unwrap();
        let side = 256usize;
        let stride = side * 4 + 1;

        // 1. Empty 256x256 RGBA tile: every row uses None (0), IDAT <= 300 B at ZLEVEL 1, 6, 9.
        let empty = common::make_raster(
            side,
            side,
            4,
            RasterData::U8(vec![0u8; 4 * side * side]),
            common::NO_GEOTRANSFORM,
            Default::default(),
            None,
        )
        .unwrap();
        for zlevel in ["1", "6", "9"] {
            let p = dir.path().join(format!("empty_z{zlevel}.png"));
            write(&empty, None, &p, Some(zlevel), false, &[], &[]).unwrap();
            let raw = std::fs::read(&p).unwrap();
            let (idat, filtered) = extract_idat_and_filtered_rows(&raw);
            assert_eq!(filtered.len(), side * stride);
            assert!(filtered.chunks_exact(stride).all(|row| row[0] == 0), "ZLEVEL {zlevel}: all-zero rows must use None filter");
            assert!(idat.len() <= 300, "ZLEVEL {zlevel}: empty RGBA IDAT was {} B", idat.len());
            assert_eq!(read(&p).unwrap().raster.data.to_f64_vec(), empty.data.to_f64_vec());
        }

        // 2. Sparse 256x256 RGBA tile with data only in an 80x80 corner: bottom 176 all-zero rows
        //    all get filter None (0), including row 80 immediately after non-zero row 79.
        let n = side * side;
        let mut sparse = vec![0u8; 4 * n];
        for y in 0..80 {
            for x in 0..80 {
                let i = y * side + x;
                sparse[i] = ((x * 3 + y) % 256) as u8;
                sparse[n + i] = ((x + y * 5) % 256) as u8;
                sparse[2 * n + i] = ((x ^ y) % 256) as u8;
                sparse[3 * n + i] = 255;
            }
        }
        let sparse_r =
            common::make_raster(side, side, 4, RasterData::U8(sparse), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let sparse_p = dir.path().join("sparse.png");
        write(&sparse_r, None, &sparse_p, Some("6"), false, &[], &[]).unwrap();
        let (_, sparse_filtered) = extract_idat_and_filtered_rows(&std::fs::read(&sparse_p).unwrap());
        for y in 80..side {
            assert_eq!(sparse_filtered[y * stride], 0, "all-zero row {y} must use None filter");
        }
        assert_eq!(read(&sparse_p).unwrap().raster.data.to_f64_vec(), sparse_r.data.to_f64_vec());

        // 3. Ramps RGBA (R = row, G = col, B = (row + col) / 4, A = 255): row 0 gets Sub (1),
        //    rows 1..256 get Paeth (4), ZLEVEL 6 IDAT <= 1,150 B (previously 2,123 B).
        let mut ramps = vec![0u8; 4 * n];
        for y in 0..side {
            for x in 0..side {
                let i = y * side + x;
                ramps[i] = y as u8;
                ramps[n + i] = x as u8;
                ramps[2 * n + i] = ((x + y) / 4) as u8;
                ramps[3 * n + i] = 255;
            }
        }
        let ramps_r = common::make_raster(side, side, 4, RasterData::U8(ramps), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let ramps_p6 = dir.path().join("ramps_z6.png");
        let ramps_p1 = dir.path().join("ramps_z1.png");
        write(&ramps_r, None, &ramps_p6, Some("6"), false, &[], &[]).unwrap();
        write(&ramps_r, None, &ramps_p1, Some("1"), false, &[], &[]).unwrap();
        let (idat6, ramps_filtered) = extract_idat_and_filtered_rows(&std::fs::read(&ramps_p6).unwrap());
        let (idat1, _) = extract_idat_and_filtered_rows(&std::fs::read(&ramps_p1).unwrap());
        assert_eq!(ramps_filtered[0], 1, "row 0 of ramps must use Sub (1)");
        assert!(ramps_filtered.chunks_exact(stride).skip(1).all(|row| row[0] == 4), "rows 1..256 of ramps must use Paeth (4)");
        assert!(idat6.len() <= 1_150, "ramps ZLEVEL 6 IDAT was {} B", idat6.len());
        assert!(idat1.len() <= 2_500, "ramps ZLEVEL 1 IDAT was {} B", idat1.len());
        assert_eq!(read(&ramps_p6).unwrap().raster.data.to_f64_vec(), ramps_r.data.to_f64_vec());
        assert_eq!(read(&ramps_p1).unwrap().raster.data.to_f64_vec(), ramps_r.data.to_f64_vec());

        // 4. Tie-breaking: strictly smaller wins, so earlier filter wins equal costs.
        let mut best_buf = vec![0u8; 4];
        let mut cand_buf = vec![0u8; 4];
        let mut dst = vec![0u8; 5];
        // Row [1, 0, 0, 0] with bpp=1 on row 0: None cost = 1, Sub = [1, 255, 0, 0] cost = 2 -> None (0).
        filter_row_adaptive(1, &[1, 0, 0, 0], None, &mut best_buf, &mut cand_buf, &mut dst);
        assert_eq!(dst[0], 0);
        // Row [5, 5, 5, 5] identical to prev [5, 5, 5, 5] with bpp=1: None cost = 20, Sub = [5,0,0,0] cost = 5,
        // Up = [0,0,0,0] cost = 0 -> Up (2) beats Sub (1).
        filter_row_adaptive(1, &[5, 5, 5, 5], Some(&[5, 5, 5, 5]), &mut best_buf, &mut cand_buf, &mut dst);
        assert_eq!(dst[0], 2);
        // Row [0, 1, 1, 1] with prev [0, 1, 2, 1] and bpp=1: Sub = [0, 1, 0, 0] cost = 1,
        // Up = [0, 0, 255, 0] cost = 1 -> tie keeps Sub (1).
        filter_row_adaptive(1, &[0, 1, 1, 1], Some(&[0, 1, 2, 1]), &mut best_buf, &mut cand_buf, &mut dst);
        assert_eq!(dst[0], 1);
    }

    /// Indexed (palette) PNGs use filter None (0) on every row (matching libpng 1.6) and
    /// round-trip palette, tRNS and pixel indices cleanly across ZLEVEL 1, 6 and 9.
    #[test]
    fn indexed_png_uses_none_filter_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (64usize, 64usize);
        let palette: Vec<[u8; 4]> =
            (0..16).map(|i| [(i * 15) as u8, (255 - i * 15) as u8, ((i * 37) % 256) as u8, if i == 3 { 0 } else { 255 }]).collect();
        let indices: Vec<u8> = (0..rows).flat_map(|y| (0..cols).map(move |x| ((x / 8 + y / 8) % 16) as u8)).collect();
        let r = common::make_raster(cols, rows, 1, RasterData::U8(indices.clone()), common::NO_GEOTRANSFORM, Default::default(), Some(3.0))
            .unwrap();
        for zlevel in ["1", "6", "9"] {
            let p = dir.path().join(format!("idx_z{zlevel}.png"));
            write(&r, Some(3.0), &p, Some(zlevel), false, &[], &palette).unwrap();
            let raw = std::fs::read(&p).unwrap();
            let (_, filtered) = extract_idat_and_filtered_rows(&raw);
            let stride = cols + 1;
            assert!(filtered.chunks_exact(stride).all(|row| row[0] == 0), "indexed PNG must use None filter");
            let back = read(&p).unwrap();
            assert_eq!(back.color_table, palette);
            assert_eq!(back.nodata(), Some(3.0));
            let RasterData::U8(got) = back.raster.data else { panic!("expected U8") };
            assert_eq!(got, indices);
        }
    }

    /// Pixel-exact round-trip across 1..=4 bands, 8-bit and 16-bit, edge widths/heights (1x1,
    /// odd, non-multiples of 32), grayscale tRNS nodata, and all ZLEVELs 1..=9.
    #[test]
    fn png_writer_roundtrips_all_formats_dimensions_and_zlevels() {
        let dir = tempfile::tempdir().unwrap();
        for &(cols, rows) in &[(1usize, 1usize), (1, 5), (5, 1), (3, 7), (33, 17), (64, 32)] {
            let n = cols * rows;
            for bands in 1..=4 {
                // 8-bit
                let u8_vals: Vec<u8> = (0..bands * n).map(|i| ((i * 73 + (i / cols) * 19) % 256) as u8).collect();
                let nd = if bands == 1 { Some(7.0) } else { None };
                let r8 = common::make_raster(
                    cols,
                    rows,
                    bands,
                    RasterData::U8(u8_vals.clone()),
                    common::NO_GEOTRANSFORM,
                    Default::default(),
                    nd,
                )
                .unwrap();
                let p8 = dir.path().join(format!("u8_{cols}x{rows}_b{bands}.png"));
                write(&r8, nd, &p8, Some("6"), false, &[], &[]).unwrap();
                let back8 = read(&p8).unwrap();
                assert_eq!(back8.nodata(), nd);
                let RasterData::U8(got8) = back8.raster.data else { panic!("expected U8") };
                assert_eq!(got8, u8_vals, "u8 {cols}x{rows} b={bands}");

                // 16-bit
                let u16_vals: Vec<u16> = (0..bands * n).map(|i| ((i * 1009 + (i / cols) * 257) % 65536) as u16).collect();
                let nd16 = if bands == 1 { Some(1234.0) } else { None };
                let r16 = common::make_raster(
                    cols,
                    rows,
                    bands,
                    RasterData::U16(u16_vals.clone()),
                    common::NO_GEOTRANSFORM,
                    Default::default(),
                    nd16,
                )
                .unwrap();
                let p16 = dir.path().join(format!("u16_{cols}x{rows}_b{bands}.png"));
                write(&r16, nd16, &p16, Some("6"), false, &[], &[]).unwrap();
                let back16 = read(&p16).unwrap();
                assert_eq!(back16.nodata(), nd16);
                let RasterData::U16(got16) = back16.raster.data else { panic!("expected U16") };
                assert_eq!(got16, u16_vals, "u16 {cols}x{rows} b={bands}");
            }
        }

        // All ZLEVELs 1..=9 for 16-bit RGB.
        let (cols, rows) = (35usize, 29usize);
        let u16_rgb: Vec<u16> = (0..3 * cols * rows).map(|i| ((i * 521 + 17) % 65536) as u16).collect();
        let r16 = common::make_raster(cols, rows, 3, RasterData::U16(u16_rgb.clone()), common::NO_GEOTRANSFORM, Default::default(), None)
            .unwrap();
        for z in 1..=9 {
            let p = dir.path().join(format!("u16_rgb_z{z}.png"));
            write(&r16, None, &p, Some(&z.to_string()), false, &[], &[]).unwrap();
            let RasterData::U16(got) = read(&p).unwrap().raster.data else { panic!("expected U16") };
            assert_eq!(got, u16_rgb, "u16 RGB ZLEVEL {z}");
        }
    }

    /// `encode_png_bytes` and `ops::render::Image::to_png` share the adaptive filter + deflate
    /// encoder, using None (0) for all-zero rows and round-tripping pixels exactly.
    #[test]
    fn shared_png_encoders_use_none_for_zero_rows_and_roundtrip() {
        let empty = crate::ops::render::Image { width: 256, height: 256, rgba: vec![0u8; 256 * 256 * 4] };
        let png = empty.to_png().unwrap();
        let (idat, filtered) = extract_idat_and_filtered_rows(&png);
        let stride = 256 * 4 + 1;
        assert!(filtered.chunks_exact(stride).all(|row| row[0] == 0));
        assert!(idat.len() <= 300, "render empty RGBA IDAT was {} B", idat.len());

        // Round-trip `encode_png_bytes` across 1..=4 channels and 8/16-bit depth.
        for &(color, channels) in
            &[(png::ColorType::Grayscale, 1usize), (png::ColorType::GrayscaleAlpha, 2), (png::ColorType::Rgb, 3), (png::ColorType::Rgba, 4)]
        {
            for &(depth, bps) in &[(png::BitDepth::Eight, 1usize), (png::BitDepth::Sixteen, 2)] {
                let (w, h) = (37usize, 13usize);
                let mut pixels: Vec<u8> = (0..w * h * channels * bps).map(|i| ((i * 29 + 3) % 256) as u8).collect();
                // Zero out row 5 completely to check None filter selection mid-image.
                let row_bytes = w * channels * bps;
                pixels[5 * row_bytes..6 * row_bytes].fill(0);
                let encoded = encode_png_bytes(w, h, color, depth, &pixels, |e| Error::InvalidData(e.to_string())).unwrap();
                let (_, filtered) = extract_idat_and_filtered_rows(&encoded);
                assert_eq!(filtered[5 * (row_bytes + 1)], 0, "zero row must use None filter for {color:?} {depth:?}");
                let mut dec = png::Decoder::new(Cursor::new(&encoded)).read_info().unwrap();
                let mut out = vec![0u8; dec.output_buffer_size().unwrap()];
                let info = dec.next_frame(&mut out).unwrap();
                assert_eq!(&out[..info.buffer_size()], pixels.as_slice(), "roundtrip {color:?} {depth:?}");
            }
        }

        // Invalid dimensions and 16-bit indexed color/depth combinations return errors rather than panicking.
        assert!(encode_png_bytes(0, 4, png::ColorType::Rgba, png::BitDepth::Eight, &[], |e| Error::InvalidData(e.to_string())).is_err());
        assert!(encode_png_bytes(4, 0, png::ColorType::Rgba, png::BitDepth::Eight, &[], |e| Error::InvalidData(e.to_string())).is_err());
        let bad_indexed = PngEncodeOptions {
            width: 2,
            height: 2,
            color_type: png::ColorType::Indexed,
            bit_depth: png::BitDepth::Sixteen,
            level: crate::deflate_compress::Level::DEFAULT,
            palette: Some(&[0, 0, 0]),
            trns: None,
        };
        let mut sink = Vec::new();
        assert!(matches!(
            write_png_rows(&mut sink, &bad_indexed, |_, _| {}, |e| Error::InvalidData(e.to_string())),
            Err(Error::Unsupported(_))
        ));
    }
}
