// Written to match the behavior of:
//   GDAL v3.13.3:
//     frmts/png/pngdataset.cpp
//     frmts/jpeg/jpgdataset.cpp
// No code is translated from these sources.

//! PNG rasters, read and written as GDAL does: 8- or 16-bit, 1 to 4 bands (gray, gray and
//! alpha, RGB, RGBA; palette indices as one band, with GDAL's color table), a world file for the
//! georeferencing, the CRS in a `.aux.xml` sidecar, and a single-value `tRNS` chunk as the nodata
//! value.

use super::common;
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::{BandMetadata, Error, RasterDataset, Result};
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wbraster::raster::RasterData;
use wbraster::{DataType, Raster};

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
    fn has_color_table_metadata(&self) -> bool {
        self.has_color_table
    }

    /// The strip of scanlines kept for band-subset reads, beyond the one scanline a stream needs.
    fn retained_bytes(&self) -> usize {
        let stream = self.stream.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        stream.as_ref().map_or(0, |s| s.row_buf.capacity().saturating_sub(self.line_size))
    }

    /// Keeps the strip's last scanline as the cached row, so that the cached rows still end where
    /// the decoder stands (`cached_start + cached_len == next_row`, which reads rely on), and the
    /// stream's position.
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

/// The outcome of an in-memory lazy open: a row-streaming raster, or the caller's buffer handed
/// back for the eager reader.
pub(crate) enum LazyOpen {
    /// The stream is read lazily, by rows.
    Lazy(crate::LazyRaster),
    /// The stream is left to the eager reader; this is the original buffer, not a copy.
    Eager(Vec<u8>),
}

/// Opens an in-memory non-interlaced PNG for row-by-row lazy reading. Returns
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

fn jpeg_err(path: Option<&Path>, e: crate::jpeg::DecodeError) -> Error {
    if let crate::jpeg::DecodeError::Io(io) = e {
        let message = match path {
            Some(p) => format!("{}: {io}", p.display()),
            None => format!("JPEG: {io}"),
        };
        return Error::Io(std::io::Error::new(io.kind(), message));
    }
    let message = match path {
        Some(p) => format!("{}: {e}", p.display()),
        None => format!("JPEG: {e}"),
    };
    if crate::jpeg::is_resource_refusal(&e) { Error::ResourceLimit(message) } else { Error::InvalidData(message) }
}

/// Row-streaming [`crate::cog::WindowSource`] for baseline and progressive JPEG rasters, exposing
/// GDAL's DCT-scaled 1/2, 1/4 and 1/8 levels as overviews.
struct JpegWindow {
    file_path: Option<PathBuf>,
    cols: usize,
    rows: usize,
    bands: usize,
    /// `(scale_denom, width, height)` for each DCT-scaled overview, largest first.
    overviews: Vec<(usize, usize, usize)>,
    state: Mutex<crate::jpeg::LazyJpegState>,
}

impl JpegWindow {
    fn open(source: crate::jpeg::JpegSource, path: Option<&Path>) -> Result<Option<(Self, RasterDataset)>> {
        let header = match crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto) {
            Ok(h) => h,
            // Resource refusals stay errors. Any other header error (an unsupported coding mode,
            // or a stream this strict prefix parser rejects) is left to the eager reader, whose
            // `jpeg::decode_file` falls back to `jpeg-decoder`, so files that opened before keep
            // opening.
            Err(e) if crate::jpeg::is_resource_refusal(&e) => return Err(jpeg_err(path, e)),
            Err(_) => return Ok(None),
        };
        let gt = path.and_then(read_world_file);
        let raster = common::raster_header(
            header.width,
            header.height,
            header.components,
            DataType::U8,
            gt.unwrap_or(common::NO_GEOTRANSFORM),
            Default::default(),
            None,
        )?;
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::JPEG, false);
        ds.geotransform_present = Some(gt.is_some());
        let overviews = crate::jpeg::gdal_overviews(header.width, header.height);
        let window = Self {
            file_path: path.map(Path::to_path_buf),
            cols: header.width,
            rows: header.height,
            bands: header.components,
            overviews,
            state: Mutex::new(crate::jpeg::LazyJpegState::new(source, header)),
        };
        Ok(Some((window, ds)))
    }
}

impl crate::cog::WindowSource for JpegWindow {
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.overviews.iter().map(|&(_, w, h)| (w, h)).collect()
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        Some((self.cols, 1))
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.file_path.as_ref().map(|p| vec![p.to_string_lossy().into_owned()]).unwrap_or_default())
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        let (scale_denom, lw, lh) = if level == 0 {
            (1, self.cols, self.rows)
        } else {
            self.overviews.get(level - 1).copied().ok_or_else(|| {
                Error::InvalidArgument(format!("no overview {}: the raster has {} overview(s)", level - 1, self.overviews.len()))
            })?
        };
        window.check(lw, lh)?;
        let bands = crate::cog::read_bands(bands, self.bands)?;
        let state = self.state.get_mut().map_err(|_| Error::InvalidData("JPEG reader lock poisoned".into()))?;
        let data = state
            .read_window(scale_denom, window.x, window.y, window.width, window.height, &bands)
            .map_err(|e| jpeg_err(self.file_path.as_deref(), e))?;
        Ok(RasterData::U8(data))
    }
}

/// Whether `bytes` begin with the JPEG SOI marker (`0xFF 0xD8`).
pub(crate) fn is_jpeg_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8])
}

/// Returns `true` when `path` is a local JPEG whose headers are supported by the lazy
/// row-streaming reader (1- or 3-component 8-bit Huffman baseline, extended sequential or
/// progressive JPEG with integer component sampling ratios), without decoding image data.
pub(crate) fn local_jpeg_is_window_readable(path: &str) -> bool {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(&p) else {
        return false;
    };
    let mut head = [0u8; 2];
    if file.read_exact(&mut head).is_err() || !is_jpeg_bytes(&head) {
        return false;
    }
    let source = crate::jpeg::JpegSource::File(crate::geotiff::FileCursor::new(file));
    crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto).is_ok()
}

/// Opens a local baseline or progressive JPEG for row-by-row lazy reading and DCT-scaled
/// overviews. Returns `None` when `path` is not a local JPEG or uses an unsupported coding mode.
pub(crate) fn open_lazy_jpeg(path: &str) -> Option<Result<crate::LazyRaster>> {
    let crate::vfs::Location::Local(p) = crate::vfs::Location::parse(path) else { return None };
    let mut file = std::fs::File::open(&p).ok()?;
    let mut head = [0u8; 2];
    file.read_exact(&mut head).ok()?;
    if !is_jpeg_bytes(&head) {
        return None;
    }
    // Two bytes do not make a JPEG: the driver allow-list is checked only once the headers parse
    // (or fail for resources) as JPEG, so another raster starting `FF D8` falls through to its own
    // driver.
    let cursor = crate::geotiff::FileCursor::new(file);
    match JpegWindow::open(crate::jpeg::JpegSource::File(cursor), Some(&p)) {
        Ok(Some((reader, mut ds))) => {
            if let Err(e) = super::check_recognised(RasterDriver::JPEG, path) {
                return Some(Err(e));
            }
            super::nodata::apply_pam(path, &mut ds);
            Some(Ok(crate::LazyRaster::from_source(ds, Box::new(reader))))
        }
        Ok(None) => None,
        Err(e) => Some(super::check_recognised(RasterDriver::JPEG, path).and(Err(e))),
    }
}

/// Opens an in-memory baseline or progressive JPEG for row-by-row lazy reading and DCT-scaled
/// overviews. Returns [`LazyOpen::Eager`] for unsupported coding modes or headers the lazy
/// parser rejects (left to the eager reader), giving the original buffer back without copying.
pub(crate) fn open_lazy_jpeg_bytes(bytes: Vec<u8>) -> Result<LazyOpen> {
    let shared = Arc::new(bytes);
    match JpegWindow::open(crate::jpeg::JpegSource::Bytes(Arc::clone(&shared)), None)? {
        Some((reader, ds)) => Ok(LazyOpen::Lazy(crate::LazyRaster::from_source(ds, Box::new(reader)))),
        None => Ok(LazyOpen::Eager(Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone()))),
    }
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

/// The geotransform of a world file next to `path` (`.wld`, or `.pgw`-style).
/// Reads a JPEG file with its world file, decoded as GDAL's JPEG driver decodes it (libjpeg's
/// output, see [`crate::jpeg`]).
pub(crate) fn read_jpeg(path: &Path) -> Result<RasterDataset> {
    let bytes = std::fs::read(path)?;
    // What the frame header declares (any frame type, progressive included), before the scans
    // are decoded (see `crate::declared`).
    if let Ok((cols, rows, bands)) = crate::jpeg::declared_frame_dimensions(&bytes) {
        crate::declared::check(cols, rows, bands, DataType::U8, false)?;
    }
    let img = crate::jpeg::decode_file(&bytes).map_err(|e| {
        let message = format!("{}: {e}", path.display());
        if crate::jpeg::is_resource_refusal(&e) { Error::ResourceLimit(message) } else { Error::InvalidData(message) }
    })?;
    let (cols, rows, bands) = (img.width, img.height, img.components);
    let n = cols * rows;
    let mut data = fallible::filled(fallible::len(&[n, bands], "the JPEG raster")?, 0u8, "the JPEG raster")?;
    for (i, px) in img.data.chunks_exact(bands).enumerate() {
        for (b, v) in px.iter().enumerate() {
            data[b * n + i] = *v;
        }
    }
    let gt = read_world_file(path);
    let raster =
        common::make_raster(cols, rows, bands, RasterData::U8(data), gt.unwrap_or(common::NO_GEOTRANSFORM), Default::default(), None)?;
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::JPEG, false);
    ds.geotransform_present = Some(gt.is_some());
    Ok(ds)
}

/// Writes a JPEG file (see [`encode_jpeg`]), its world file and its CRS sidecar.
pub(crate) fn write_jpeg(
    r: &Raster,
    path: &Path,
    quality: Option<&str>,
    georeferenced: bool,
    band_metadata: &[BandMetadata],
) -> Result<()> {
    let bytes = encode_jpeg(r, quality)?;
    common::write_replacing(path, bytes)?;
    remove_stale_world_file(r, path, georeferenced)?;
    write_world_file(r, path, georeferenced)?;
    common::write_pam_with_bands(path, Some(&r.crs), None, r.bands, &r.metadata, band_metadata, &[])
}

/// Encodes a JPEG as GDAL's JPEG driver does (`JPGDataset::CreateCopy`, GDAL 3.12.1, with
/// libjpeg's defaults): 1 band as grayscale, 3 bands as YCbCr with 4:2:0 chroma subsampling (each
/// 2 x 2 block's chroma averaged, as libjpeg's `h2v2_downsample` averages it), the quantization
/// tables of the `QUALITY` creation option (1 to 100, default 75) scaled as libjpeg scales them,
/// and optimized Huffman tables (GDAL sets `optimize_coding`). Grayscale files hold only the
/// luminance table, as libjpeg's do. Other data types are rounded and saturated to Byte, with a
/// warning (see [`crate::warnings`]). GDAL also writes 4 bands (as CMYK) and 12-bit samples; terrio
/// does not.
pub(crate) fn encode_jpeg(r: &Raster, quality: Option<&str>) -> Result<Vec<u8>> {
    let quality = quality.map(common::jpeg_quality).transpose()?.unwrap_or(75);
    let color = match r.bands {
        1 => jpeg_encoder::ColorType::Luma,
        3 => jpeg_encoder::ColorType::Rgb,
        n => {
            return Err(Error::Unsupported(format!(
                "JPEG driver doesn't support {n} bands: terrio writes 1 (grey) or 3 (RGB) bands (GDAL also writes 4, as CMYK)"
            )));
        }
    };
    let (Ok(w), Ok(h)) = (u16::try_from(r.cols), u16::try_from(r.rows)) else {
        return Err(Error::Unsupported("JPEG files are at most 65535 pixels wide and high".into()));
    };
    let converted;
    let r = if r.data_type == DataType::U8 {
        r
    } else {
        converted = convert_with_warning(r, DataType::U8, "JPEG");
        &converted
    };
    let RasterData::U8(v) = &r.data else { unreachable!("converted above") };
    let n = r.cols * r.rows;
    let mut samples = fallible::filled(fallible::len(&[n, r.bands], "the JPEG image")?, 0u8, "the JPEG image")?;
    for (i, px) in samples.chunks_exact_mut(r.bands).enumerate() {
        for (b, s) in px.iter_mut().enumerate() {
            *s = v[b * n + i];
        }
    }
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, quality);
    if r.bands == 3 {
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        enc.set_chroma_subsampling_method(jpeg_encoder::ChromaSubsamplingMethod::Average);
    }
    enc.set_optimized_huffman_tables(true);
    enc.encode(&samples, w, h, color).map_err(|e| Error::InvalidData(format!("JPEG: {e}")))?;
    if r.bands == 1 {
        drop_chroma_table(&mut out);
    }
    Ok(out)
}

/// `r` converted to `to` (rounded and saturated, see [`common::convert`]), with a warning that
/// names the type `driver` cannot hold and the type written. GDAL 3.13.3's PNG and JPEG drivers
/// warn before they convert a type they cannot write. They differ from terrio in the type written:
/// GDAL writes those PNG types as Byte where terrio writes UInt16, and writes Int16 and UInt16
/// JPEGs as 12-bit (UInt16 with no type warning) where terrio writes Byte.
fn convert_with_warning(r: &Raster, to: DataType, driver: &str) -> Raster {
    let name = crate::info::gdal_type_name;
    crate::warnings::warn(format!(
        "{driver} driver doesn't support data type {}: written as {}, rounded and saturated to its range",
        name(r.data_type),
        name(to)
    ));
    common::convert(r, to)
}

/// Removes the chroma quantization table that jpeg-encoder writes for a grayscale image too, in a
/// DQT segment of its own that no component uses: 69 bytes that GDAL's files do not have.
fn drop_chroma_table(jpeg: &mut Vec<u8>) {
    let mut i = 2;
    while i + 4 < jpeg.len() && jpeg[i] == 0xFF && jpeg[i + 1] != 0xDA {
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        // One 8-bit table (precision 0, id 1): the marker's length, then 1 + 64 bytes.
        if jpeg[i + 1] == 0xDB && len == 67 && jpeg[i + 4] == 0x01 && i + 2 + len <= jpeg.len() {
            jpeg.drain(i..i + 2 + len);
            return;
        }
        i += 2 + len;
    }
}

pub(crate) fn read_world_file(path: &Path) -> Option<[f64; 6]> {
    if crate::config::sidecars_disabled() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mut candidates = vec!["wld".to_string()];
    if let (Some(first), Some(last)) = (ext.chars().next(), ext.chars().last()) {
        candidates.push(format!("{first}{last}w"));
        candidates.push(format!("{ext}w"));
    }
    let text = candidates.iter().find_map(|e| std::fs::read_to_string(common::sibling(path, e)).ok())?;
    let v: Vec<f64> = text.split_whitespace().filter_map(|s| s.parse().ok()).collect();
    if v.len() < 6 {
        return None;
    }
    // World files give the centre of the top-left pixel.
    Some([v[4] - v[0] / 2.0 - v[2] / 2.0, v[0], v[2], v[5] - v[1] / 2.0 - v[3] / 2.0, v[1], v[3]])
}

/// Removes any world file (`.wld`) beside `path` after an image without a geotransform
/// (`georeferenced` false, `GEOREFERENCED=NO`) and without a CRS is written there: one an earlier
/// write left would georeference the new image. World files are named after the image's stem, so
/// `a.png` and `a.jpg` share `a.wld`: this also removes a sibling image's shared file.
/// A removal that fails reports an error after the image has been written.
pub(crate) fn remove_stale_world_file(r: &Raster, path: &Path, georeferenced: bool) -> Result<()> {
    if common::writes_georeferencing(r, georeferenced) {
        return Ok(());
    }
    match std::fs::remove_file(path.with_extension("wld")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Writes a world file (`.wld`) for a raster, unless it has neither a geotransform
/// (`georeferenced` false, `GEOREFERENCED=NO`) nor a CRS (see [`remove_stale_world_file`]).
pub(crate) fn write_world_file(r: &Raster, path: &Path, georeferenced: bool) -> Result<()> {
    if !common::writes_georeferencing(r, georeferenced) {
        return Ok(());
    }
    let (dx, dy) = (r.cell_size_x, -r.cell_size_y);
    let text = format!("{dx}\n0\n0\n{dy}\n{}\n{}\n", r.x_min + dx / 2.0, r.y_max() + dy / 2.0);
    common::write_replacing(path.with_extension("wld"), text)?;
    Ok(())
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
        None => 6,
        Some(z) => z
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|z| (1..=9).contains(z))
            .ok_or_else(|| Error::InvalidArgument(format!("invalid ZLEVEL '{z}' (1 to 9)")))?,
    };
    let target = if matches!(r.data_type, DataType::U8 | DataType::I8) { DataType::U8 } else { DataType::U16 };
    let sixteen = target == DataType::U16;
    let converted;
    let r = if r.data_type == target {
        r
    } else {
        converted = convert_with_warning(r, target, "PNG");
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
    let n = r.cols * r.rows;
    let mut bytes = Vec::with_capacity(n * r.bands * if sixteen { 2 } else { 1 });
    for p in 0..n {
        for b in 0..r.bands {
            match &r.data {
                RasterData::U8(v) => bytes.push(v[b * n + p]),
                RasterData::U16(v) => bytes.extend(v[b * n + p].to_be_bytes()),
                _ => unreachable!("converted above"),
            }
        }
    }
    let mut file = std::io::BufWriter::new(common::create_replacing(path)?);
    let mut enc = png::Encoder::new(&mut file, r.cols as u32, r.rows as u32);
    enc.set_color(color);
    enc.set_depth(if sixteen { png::BitDepth::Sixteen } else { png::BitDepth::Eight });
    enc.set_deflate_compression(png::DeflateCompression::Level(level));
    let mut pam_nodata = None;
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
        enc.set_palette(plte);
        while trns.last() == Some(&255) {
            trns.pop();
        }
        if !trns.is_empty() {
            enc.set_trns(trns);
        }
    } else if let (Some(nd), png::ColorType::Grayscale) = (nodata, color)
        && nd >= 0.0
        && nd <= if sixteen { 65535.0 } else { 255.0 }
        && nd.fract() == 0.0
    {
        enc.set_trns((nd as u16).to_be_bytes().to_vec());
    }
    let mut w = enc.write_header().map_err(|e| png_err(Some(path), e))?;
    w.write_image_data(&bytes).map_err(|e| png_err(Some(path), e))?;
    w.finish().map_err(|e| png_err(Some(path), e))?;
    file.into_inner().map_err(std::io::IntoInnerError::into_error)?.finish()?;
    remove_stale_world_file(r, path, georeferenced)?;
    write_world_file(r, path, georeferenced)?;
    // GDAL's PNG driver does not read <ColorTable> from `.aux.xml` (only PLTE).
    common::write_pam_with_bands(path, Some(&r.crs), pam_nodata, r.bands, &r.metadata, band_metadata, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The eager JPEG reader checks what a progressive frame header declares before decoding: a
    /// header declaring 30000 x 20000 x 3 bytes is refused naming the bound, not decoded.
    #[test]
    fn read_jpeg_bounds_progressive_frames_from_their_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progressive.jpg");
        // SOF2 (progressive), 8-bit, 20000 rows x 30000 columns, 3 components; no scans.
        let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x4e, 0x20, 0x75, 0x30, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
        std::fs::write(&path, header).unwrap();
        let refused = crate::config::with_options(&[(crate::declared::MAX_DECLARED_BYTES_OPTION, "1000000")], || read_jpeg(&path));
        let declared = format!("{} bytes", 30000u64 * 20000 * 3);
        assert!(
            matches!(&refused, Err(Error::ResourceLimit(m)) if m.contains(crate::declared::MAX_DECLARED_BYTES_OPTION) && m.contains(&declared)),
            "{:?}",
            refused.err()
        );
    }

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

    /// The marker segments of a JPEG up to its first scan: `(marker, payload)`.
    fn segments(b: &[u8]) -> Vec<(u8, &[u8])> {
        let mut out = Vec::new();
        let mut i = 2;
        while i + 4 <= b.len() && b[i] == 0xFF {
            let marker = b[i + 1];
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            out.push((marker, &b[i + 4..i + 2 + len]));
            if marker == 0xDA {
                break;
            }
            i += 2 + len;
        }
        out
    }

    /// The quantization tables of a JPEG (8-bit, as baseline files have them), by table id.
    fn quant_tables(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        for (_, p) in segments(b).into_iter().filter(|(m, _)| *m == 0xDB) {
            for t in p.as_chunks::<65>().0.iter() {
                assert_eq!(t[0] >> 4, 0, "8-bit tables");
                out.push((t[0] & 0x0F, t[1..].to_vec()));
            }
        }
        out
    }

    /// The baseline frame header's components: `(id, sampling factors byte, table id)`.
    fn frame_components(b: &[u8]) -> Vec<(u8, u8, u8)> {
        let (_, sof) = segments(b).into_iter().find(|(m, _)| *m == 0xC0).expect("a baseline frame");
        sof[6..].as_chunks::<3>().0.iter().map(|c| (c[0], c[1], c[2])).collect()
    }

    /// Annex K's luminance table scaled as libjpeg scales it (`jpeg_quality_scaling`,
    /// `jpeg_add_quant_table` with baseline values), in zigzag order its first values are DC and
    /// the first AC coefficients: 16, 11, 12.
    fn libjpeg_luma(quality: u32) -> [u8; 3] {
        let scale = if quality < 50 { 5000 / quality } else { 200 - 2 * quality };
        [16u32, 11, 12].map(|v| ((v * scale + 50) / 100).clamp(1, 255) as u8)
    }

    fn rgb(cols: usize, rows: usize, v: Vec<u8>) -> Raster {
        common::make_raster(cols, rows, v.len() / (cols * rows), RasterData::U8(v), common::NO_GEOTRANSFORM, Default::default(), None)
            .unwrap()
    }

    /// `QUALITY` sets the tables as libjpeg scales them (GDAL's default 75 when not given), and
    /// three bands are YCbCr with 4:2:0 chroma, one band grayscale, as GDAL's JPEG driver writes
    /// them (`JPGDataset::CreateCopy`).
    #[test]
    fn jpeg_quality_and_chroma_subsampling_as_gdal() {
        let (cols, rows) = (40, 24);
        let v: Vec<u8> = (0..3 * cols * rows).map(|i| ((i * 37) % 256) as u8).collect();
        let r = rgb(cols, rows, v.clone());
        for (option, quality) in [(None, 75), (Some("50"), 50), (Some("75"), 75), (Some("90"), 90), (Some("95"), 95), (Some("85.9"), 85)] {
            let b = encode_jpeg(&r, option).unwrap();
            let tables = quant_tables(&b);
            let luma = &tables.iter().find(|(id, _)| *id == 0).expect("table 0").1;
            assert_eq!(luma[..3], libjpeg_luma(quality), "QUALITY={option:?}");
            // Y sampled 2 x 2, Cb and Cr 1 x 1: 4:2:0.
            let comps = frame_components(&b);
            assert_eq!(comps.iter().map(|c| c.1).collect::<Vec<_>>(), [0x22, 0x11, 0x11], "QUALITY={option:?}");
        }
        let gray = rgb(cols, rows, v[..cols * rows].to_vec());
        let b = encode_jpeg(&gray, Some("80")).unwrap();
        assert_eq!(frame_components(&b).iter().map(|c| c.1).collect::<Vec<_>>(), [0x11]);
        // The luminance table only, as libjpeg writes a grayscale file.
        let tables = quant_tables(&b);
        assert_eq!(tables.iter().map(|t| t.0).collect::<Vec<_>>(), [0]);
        assert_eq!(tables[0].1[..3], libjpeg_luma(80));
        let img = crate::jpeg::decode_file(&b).unwrap();
        assert_eq!((img.width, img.height, img.components), (cols, rows, 1));
    }

    /// The 4:2:0 chroma is each 2 x 2 block's average (libjpeg's `h2v2_downsample`), not one
    /// pixel's: on a checkerboard of red and blue pixels the decoded image keeps their mean, 127.5
    /// in red and in blue; taking the top-left (red) pixel's chroma gives a red mean near 230.
    #[test]
    fn jpeg_chroma_is_averaged_as_libjpeg_averages_it() {
        let (cols, rows) = (32, 32);
        let n = cols * rows;
        let red = |i: usize| (i / cols + i % cols).is_multiple_of(2);
        let mut v = vec![0u8; 3 * n];
        for i in 0..n {
            if red(i) {
                v[i] = 255;
            } else {
                v[2 * n + i] = 255;
            }
        }
        let b = encode_jpeg(&rgb(cols, rows, v), Some("100")).unwrap();
        let img = crate::jpeg::decode_file(&b).unwrap();
        let mean = |c: usize| img.data.as_chunks::<3>().0.iter().map(|p| p[c] as f64).sum::<f64>() / n as f64;
        assert!((mean(0) - 127.5).abs() < 4.0 && (mean(2) - 127.5).abs() < 4.0, "mean red {} blue {}", mean(0), mean(2));
    }

    /// GDAL's refusals: a quality outside 1 to 100 (read with `atoi`), and band counts it does not
    /// write; terrio does not write GDAL's 4-band CMYK either.
    #[test]
    fn jpeg_refuses_what_gdal_refuses() {
        let r = rgb(4, 4, vec![9; 48]);
        for q in ["0", "101", "-5", "abc"] {
            let err = encode_jpeg(&r, Some(q)).unwrap_err().to_string();
            assert!(err.contains(&format!("QUALITY={q} is not a legal value in the range 1-100.")), "{err}");
        }
        for bands in [2, 4, 5] {
            let err = encode_jpeg(&rgb(4, 4, vec![9; 16 * bands]), None).unwrap_err().to_string();
            assert!(err.contains(&format!("doesn't support {bands} bands")), "{err}");
        }
    }

    /// Through the public write path, as `terrio.rio` writes it: the `QUALITY` creation option
    /// reaches the encoder, and the pixels decode close to the source.
    #[test]
    fn jpeg_write_path_takes_the_quality_option() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (48, 32);
        let v: Vec<u8> = (0..3 * cols * rows).map(|i| ((i % cols) * 4 + (i / cols % rows) * 2) as u8).collect();
        let ds = RasterDataset::with_driver(rgb(cols, rows, v.clone()), RasterDriver::GTiff, false);
        for quality in [60u32, 90] {
            let p = dir.path().join(format!("q{quality}.jpg"));
            let options = crate::RasterWriteOptions {
                driver: Some(RasterDriver::JPEG),
                creation_options: vec![("quality".into(), quality.to_string())],
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, p.to_str().unwrap(), &options).unwrap();
            let b = std::fs::read(&p).unwrap();
            assert_eq!(quant_tables(&b)[0].1[..3], libjpeg_luma(quality), "QUALITY={quality}");
            let back = read_jpeg(&p).unwrap();
            let RasterData::U8(got) = &back.raster.data else { panic!("Byte bands") };
            let mse = got.iter().zip(&v).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / v.len() as f64;
            assert!(10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10() > 30.0, "QUALITY={quality}: MSE {mse}");
        }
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
            let back = if driver == RasterDriver::PNG { read(&p) } else { read_jpeg(&p) }.unwrap();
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

    #[test]
    fn read_world_file_handles_non_ascii_and_empty_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("map.é");
        std::fs::write(&img, b"").unwrap();
        assert_eq!(read_world_file(&img), None);
        let img2 = dir.path().join("map.图");
        std::fs::write(&img2, b"").unwrap();
        assert_eq!(read_world_file(&img2), None);
        // Empty extension still resolves a sibling `.wld` file.
        let empty_ext = dir.path().join("emptyext.");
        std::fs::write(&empty_ext, b"").unwrap();
        std::fs::write(dir.path().join("emptyext.wld"), "1.0\n0.0\n0.0\n-1.0\n10.5\n20.5\n").unwrap();
        assert_eq!(read_world_file(&empty_ext), Some([10.0, 1.0, 0.0, 21.0, 0.0, -1.0]));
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

        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(png_bytes, "adam7.png").unwrap();
        assert!(!lazy_mem.is_lazy(), "in-memory interlaced PNG should stay eager");
        assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), expected);
    }

    /// Lazy JPEG reading for baseline and progressive files (including issue #1381's 2600x1800
    /// dimensions): exposes GDAL's DCT-scaled 1/2, 1/4 and 1/8 overviews, reads arbitrary windows
    /// and resampled reads, and matches eager full-resolution reads bit-for-bit.
    #[test]
    fn lazy_jpeg_overviews_windows_and_resampled_reads() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (1031usize, 773usize);
        let rgb_interleaved: Vec<u8> = (0..cols * rows)
            .flat_map(|i| {
                let (x, y) = (i % cols, i / cols);
                [((x * 3 + y * 5) % 256) as u8, ((x * 7 + y * 2) % 256) as u8, (255 - (x + y) % 256) as u8]
            })
            .collect();

        let base_path = dir.path().join("base.jpg");
        let prog_path = dir.path().join("prog.jpg");
        {
            let mut enc = jpeg_encoder::Encoder::new_file(&base_path, 80).unwrap();
            enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
            enc.encode(&rgb_interleaved, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        }
        {
            let mut enc = jpeg_encoder::Encoder::new_file(&prog_path, 80).unwrap();
            enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
            enc.set_progressive(true);
            enc.encode(&rgb_interleaved, cols as u16, rows as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        }
        std::fs::write(dir.path().join("base.jgw"), "0.5\n0.0\n0.0\n-0.5\n10.25\n20.75\n").unwrap();

        let eager_base = read_jpeg(&base_path).unwrap();
        let mut lazy_base = crate::LazyRaster::open(base_path.to_str().unwrap()).unwrap();
        let mut lazy_prog = crate::LazyRaster::open(prog_path.to_str().unwrap()).unwrap();
        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(std::fs::read(&prog_path).unwrap(), "prog.jpg").unwrap();

        let expected_ovrs = vec![(516, 387), (258, 194), (129, 97)];
        assert!(lazy_base.is_lazy() && lazy_base.reads_by_window());
        assert!(lazy_prog.is_lazy() && lazy_prog.reads_by_window());
        assert!(lazy_mem.is_lazy() && lazy_mem.reads_by_window());
        assert_eq!(lazy_base.overviews(), expected_ovrs);
        assert_eq!(lazy_prog.overviews(), expected_ovrs);
        assert_eq!(lazy_mem.overviews(), expected_ovrs);
        assert!(lazy_base.geotransform_present());
        assert_eq!(lazy_base.geo_transform(), eager_base.geo_transform());
        assert_eq!(lazy_base.file_list().unwrap(), vec![base_path.to_string_lossy().into_owned()]);
        assert!(lazy_mem.file_list().unwrap().is_empty());

        // Full resolution matches eager read bit-for-bit.
        let full_base = lazy_base.read().unwrap();
        let full_prog = lazy_prog.read().unwrap();
        assert_eq!(full_base.raster.data.to_f64_vec(), eager_base.raster.data.to_f64_vec());
        assert_eq!(full_prog.raster.data.to_f64_vec(), eager_base.raster.data.to_f64_vec());

        // Every overview level (1/2, 1/4, 1/8) matches between baseline, progressive, and in-memory bytes.
        for (i, &(ow, oh)) in expected_ovrs.iter().enumerate() {
            let opts = crate::WindowOptions { bands: vec![], overview: Some(i) };
            let ob = lazy_base.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            let op = lazy_prog.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            let om = lazy_mem.read_window(crate::Window::full(ow, oh), &opts).unwrap();
            assert_eq!(ob.raster.data.to_f64_vec(), op.raster.data.to_f64_vec(), "overview {i}");
            assert_eq!(ob.raster.data.to_f64_vec(), om.raster.data.to_f64_vec(), "overview {i} mem");
        }

        // Resampled read matching overview 1 (258x194) produces the exact overview 1 pixels.
        let ov1 =
            lazy_base.read_window(crate::Window::full(258, 194), &crate::WindowOptions { bands: vec![1], overview: Some(1) }).unwrap();
        let resampled =
            lazy_base.read_resampled(&crate::ResampledReadOptions { size: (258, 194), bands: vec![1], ..Default::default() }).unwrap();
        assert_eq!(resampled.raster.data.to_f64_vec(), ov1.raster.data.to_f64_vec());
    }

    /// 4-component CMYK/YCCK JPEGs fall back to the eager decoder so lazy and eager reads agree
    /// bit-for-bit (and progressive Adobe YCCK keeps `jpeg-decoder`'s conversion).
    #[test]
    fn four_component_jpeg_lazy_and_eager_reads_agree() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (24usize, 20usize);
        let cmyk: Vec<u8> = (0..cols * rows)
            .flat_map(|i| {
                let (x, y) = (i % cols, i / cols);
                [((x * 9) % 256) as u8, ((y * 11) % 256) as u8, (((x + y) * 7) % 256) as u8, ((255 - x * 5) % 256) as u8]
            })
            .collect();

        for (name, progressive, color_type) in
            [("prog_ycck.jpg", true, jpeg_encoder::ColorType::CmykAsYcck), ("base_cmyk.jpg", false, jpeg_encoder::ColorType::Cmyk)]
        {
            let path = dir.path().join(name);
            let mut enc = jpeg_encoder::Encoder::new_file(&path, 85).unwrap();
            enc.set_progressive(progressive);
            enc.encode(&cmyk, cols as u16, rows as u16, color_type).unwrap();

            let eager = read_jpeg(&path).unwrap();
            let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            assert!(!lazy.is_lazy(), "{name}: 4-component JPEG should stay eager");
            assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{name}");

            let mut lazy_mem = crate::memory::open_raster_lazy_bytes(std::fs::read(&path).unwrap(), name).unwrap();
            assert!(!lazy_mem.is_lazy(), "{name}: in-memory 4-component JPEG should stay eager");
            assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec(), "{name} mem");
        }
    }

    /// A JPEG whose headers the strict lazy parser rejects with an error other than a resource
    /// refusal (here a baseline scan declaring successive approximation `Ah = Al = 15`, which
    /// libjpeg-turbo 3.2.1 only warns about) still opens, local and in memory, through the eager
    /// reader, with the eager pixels, as it did before lazy JPEG reads.
    #[test]
    fn jpeg_rejected_by_lazy_header_parser_opens_eagerly() {
        let dir = tempfile::tempdir().unwrap();
        let (cols, rows) = (24u16, 16u16);
        let gray: Vec<u8> = (0..cols as usize * rows as usize).map(|i| (i * 7 % 251) as u8).collect();
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 90).encode(&gray, cols, rows, jpeg_encoder::ColorType::Luma).unwrap();
        let sos = jpg.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
        let len = u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let ah_al = sos + 2 + len - 1;
        assert_eq!(jpg[ah_al], 0);
        jpg[ah_al] = 0xff;

        let source = crate::jpeg::JpegSource::Bytes(Arc::new(jpg.clone()));
        let Err(err) = crate::jpeg::JpegHeader::parse(&source, crate::jpeg::Color::Auto) else {
            panic!("lazy header parser should reject Ah/Al = 15");
        };
        assert!(!crate::jpeg::is_resource_refusal(&err) && !crate::jpeg::is_unsupported(&err), "{err}");

        let path = dir.path().join("ah_al.jpg");
        std::fs::write(&path, &jpg).unwrap();
        let eager = read_jpeg(&path).unwrap();
        let mut lazy = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert!(!lazy.is_lazy());
        assert_eq!(lazy.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
        let mut lazy_mem = crate::memory::open_raster_lazy_bytes(jpg, "ah_al.jpg").unwrap();
        assert!(!lazy_mem.is_lazy());
        assert_eq!(lazy_mem.read().unwrap().raster.data.to_f64_vec(), eager.raster.data.to_f64_vec());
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

    /// The two-byte `FF D8` test alone does not refuse a raster under an allow-list without JPEG:
    /// a stream the lazy JPEG parser rejects falls through to the other drivers, as before lazy
    /// JPEG reads, while a real JPEG is still refused, locally and in memory.
    #[test]
    fn jpeg_allow_list_refuses_only_streams_parsed_as_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let mut not_jpeg = vec![0xffu8, 0xd8];
        not_jpeg.extend([0u8; 62]);
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 90).encode(&[7u8; 64], 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
        let (not_path, jpg_path) = (dir.path().join("not.bin"), dir.path().join("real.jpg"));
        std::fs::write(&not_path, &not_jpeg).unwrap();
        std::fs::write(&jpg_path, &jpg).unwrap();

        let option = ("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()));
        crate::config::push_scope(std::collections::HashMap::from([option]));
        let refused = |e: &Error| e.to_string().contains("JPEG driver is not allowed");
        let local_not = crate::LazyRaster::open(not_path.to_str().unwrap()).err();
        let mem_not = crate::memory::open_raster_lazy_bytes(not_jpeg, "not.bin").err();
        let local_jpg = crate::LazyRaster::open(jpg_path.to_str().unwrap()).err();
        let mem_jpg = crate::memory::open_raster_lazy_bytes(jpg, "real.jpg").err();
        crate::config::pop_scope();

        assert!(local_not.as_ref().is_none_or(|e| !refused(e)), "{local_not:?}");
        assert!(mem_not.as_ref().is_none_or(|e| !refused(e)), "{mem_not:?}");
        assert!(local_jpg.as_ref().is_some_and(refused), "{local_jpg:?}");
        assert!(mem_jpg.as_ref().is_some_and(refused), "{mem_jpg:?}");
    }

    /// A failed read of a lazily read JPEG is an I/O error, while running out of input is a
    /// truncated (invalid) stream.
    #[test]
    fn jpeg_read_failures_stay_io_errors_and_truncation_is_invalid_data() {
        let failed = crate::jpeg::DecodeError::from(std::io::Error::other("device error"));
        let err = jpeg_err(Some(Path::new("a.jpg")), failed);
        assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::Other && e.to_string() == "a.jpg: device error"), "{err:?}");
        let eof = crate::jpeg::DecodeError::from(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        assert!(matches!(jpeg_err(None, eof), Error::InvalidData(_)));
    }

    /// When in-memory lazy probes decline (Adam7 PNG or 4-component CMYK JPEG), they return the
    /// caller's original `Vec<u8>` buffer without copying.
    #[test]
    fn in_memory_lazy_fallback_returns_original_buffer_without_copying() {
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

        let mut cmyk_jpg = Vec::new();
        let enc = jpeg_encoder::Encoder::new(&mut cmyk_jpg, 85);
        enc.encode(&[10u8, 20, 30, 40].repeat(64), 8, 8, jpeg_encoder::ColorType::Cmyk).unwrap();
        let jpg_ptr = cmyk_jpg.as_ptr();
        let returned_jpg = match open_lazy_jpeg_bytes(cmyk_jpg).unwrap() {
            LazyOpen::Lazy(_) => panic!("4-component CMYK JPEG should decline lazy open"),
            LazyOpen::Eager(buf) => buf,
        };
        assert_eq!(returned_jpg.as_ptr(), jpg_ptr, "CMYK JPEG fallback must return the original Vec without copying");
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
        write_jpeg(&r_jpg, &p_jpg, Some("90"), true, &band_meta).unwrap();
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
}
