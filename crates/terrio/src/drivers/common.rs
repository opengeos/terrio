// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdalpamdataset.cpp
//     gcore/rawdataset.cpp
//     ogr/ogr_srs_esri.cpp
// No code is translated from these sources.

//! Helpers shared by terrio's own raster drivers: raw sample decoding and encoding, sidecar
//! files, and building rasters.

use crate::crs::SpatialRef;
use crate::raster::RasterData;
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig};
use crate::{Error, RasterDataset, Result};
use std::path::{Path, PathBuf};

/// A complete finite JPEG quality in 1..=100, truncating fractional values for the encoder.
/// Unlike GDAL 3.12.1's standalone JPEG parser, numeric prefixes are not accepted.
pub(crate) fn jpeg_quality(value: &str) -> Result<u8> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|q| q.is_finite() && (1.0..=100.0).contains(q))
        .map(|q| q as u8)
        .ok_or_else(|| Error::InvalidArgument(format!("QUALITY={value} is not a legal value in the range 1-100.")))
}

/// How the bands of a raw raster are interleaved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interleave {
    /// Band sequential: every row of band 1, then band 2.
    Bsq,
    /// Band interleaved by line: row 1 of every band, then row 2.
    Bil,
    /// Band interleaved by pixel.
    Bip,
}

impl Interleave {
    /// The byte offset of sample `(band, row, col)` in a file with this layout, in samples.
    fn index(self, band: usize, row: usize, col: usize, cols: usize, rows: usize, bands: usize) -> usize {
        match self {
            Self::Bsq => (band * rows + row) * cols + col,
            Self::Bil => (row * bands + band) * cols + col,
            Self::Bip => (row * cols + col) * bands + band,
        }
    }
}

/// A raw pixel layout.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layout {
    pub cols: usize,
    pub rows: usize,
    pub bands: usize,
    pub data_type: DataType,
    pub little_endian: bool,
    pub interleave: Interleave,
    /// Bytes to skip at the start of the file.
    pub offset: usize,
    /// Whether rows are stored bottom-up (SAGA).
    pub bottom_up: bool,
}

macro_rules! typed {
    ($dt:expr, $mac:ident) => {
        match $dt {
            DataType::U8 => $mac!(u8, U8),
            DataType::I8 => $mac!(i8, I8),
            DataType::U16 => $mac!(u16, U16),
            DataType::I16 => $mac!(i16, I16),
            DataType::U32 => $mac!(u32, U32),
            DataType::I32 => $mac!(i32, I32),
            DataType::U64 => $mac!(u64, U64),
            DataType::I64 => $mac!(i64, I64),
            DataType::F32 => $mac!(f32, F32),
            DataType::F64 => $mac!(f64, F64),
        }
    };
}

/// Decodes raw samples into band-major raster data.
pub(crate) fn decode(bytes: &[u8], l: &Layout) -> Result<RasterData> {
    let size = l.data_type.size_bytes();
    let n = l
        .cols
        .checked_mul(l.rows)
        .and_then(|v| v.checked_mul(l.bands))
        .ok_or_else(|| Error::InvalidData("raster dimensions overflow".into()))?;
    let need = n.checked_mul(size).ok_or_else(|| Error::InvalidData("raster byte length overflow".into()))?;
    let body = bytes.get(l.offset..).unwrap_or_default();
    if body.len() < need {
        return Err(Error::InvalidData(format!("expected {need} bytes of pixels, found {}", body.len())));
    }
    macro_rules! go {
        ($t:ty, $v:ident) => {{
            let mut out: Vec<$t> = vec![Default::default(); n];
            for b in 0..l.bands {
                for r in 0..l.rows {
                    let file_row = if l.bottom_up { l.rows - 1 - r } else { r };
                    for c in 0..l.cols {
                        let i = l.interleave.index(b, file_row, c, l.cols, l.rows, l.bands) * size;
                        let a: [u8; size_of::<$t>()] = body[i..i + size].try_into().unwrap_or_default();
                        out[(b * l.rows + r) * l.cols + c] = if l.little_endian { <$t>::from_le_bytes(a) } else { <$t>::from_be_bytes(a) };
                    }
                }
            }
            RasterData::$v(out)
        }};
    }
    Ok(typed!(l.data_type, go))
}

/// Encodes a raster's samples in a raw layout (the layout's size and type must be the raster's).
pub(crate) fn encode(r: &Raster, l: &Layout) -> Vec<u8> {
    let size = r.data_type.size_bytes();
    let n = r.cols * r.rows * r.bands;
    let mut out = vec![0u8; l.offset + n * size];
    macro_rules! go {
        ($t:ty, $v:ident) => {{
            if let RasterData::$v(v) = &r.data {
                for b in 0..r.bands {
                    for row in 0..r.rows {
                        let file_row = if l.bottom_up { r.rows - 1 - row } else { row };
                        if l.interleave != Interleave::Bip {
                            // A row's samples are next to each other in the file: copied as a run.
                            let src = &v[(b * r.rows + row) * r.cols..][..r.cols];
                            let start = l.offset + l.interleave.index(b, file_row, 0, r.cols, r.rows, r.bands) * size;
                            // Arrays of the type's size, not slices of `size` bytes: the compiler then
                            // vectorizes the copy whether or not it works out `size`.
                            let (dst, _) = out[start..start + r.cols * size].as_chunks_mut::<{ size_of::<$t>() }>();
                            if l.little_endian {
                                dst.iter_mut().zip(src).for_each(|(d, x)| *d = x.to_le_bytes());
                            } else {
                                dst.iter_mut().zip(src).for_each(|(d, x)| *d = x.to_be_bytes());
                            }
                            continue;
                        }
                        for c in 0..r.cols {
                            let x = v[(b * r.rows + row) * r.cols + c];
                            let i = l.offset + l.interleave.index(b, file_row, c, r.cols, r.rows, r.bands) * size;
                            let bytes = if l.little_endian { x.to_le_bytes() } else { x.to_be_bytes() };
                            out[i..i + size].copy_from_slice(&bytes);
                        }
                    }
                }
            }
        }};
    }
    typed!(r.data_type, go);
    out
}

/// A raw raster opened for its header: the dataset without pixels, and its samples' layout and
/// file, from which a window reads only the rows it covers.
pub(crate) struct RawRaster {
    /// The dataset without pixels.
    pub header: RasterDataset,
    window: RawWindow,
}

/// Where the samples of a raw raster are read from.
#[derive(Clone)]
enum RawSource {
    File(PathBuf),
    #[cfg(remote)]
    Http(crate::http::RangeReader),
}

/// A raw raster read by window, as GDAL's raw drivers read it: each row of each band a window
/// covers is read at its offset in the data file, rows next to each other in one read.
#[derive(Clone)]
struct RawWindow {
    source: RawSource,
    layout: Layout,
    /// The band stored for each band of the dataset, numbered from 0, when they differ (Idrisi
    /// RGB24 stores blue first).
    stored_bands: Option<Vec<usize>>,
    /// The local files the raster is read from: its header and data files.
    inputs: Vec<String>,
}

/// The most bytes read at once: rows next to each other are read together up to this size (a row
/// is never split, so a row longer than this is read alone), so that a whole raster is read
/// without holding its file in memory.
const RAW_READ_BYTES: usize = 16 << 20;

/// What the buffer of a raw raster's samples is called in an allocation's refusal.
const RAW_SAMPLES: &str = "a raw raster's samples";

#[cfg(test)]
thread_local! {
    /// The bytes of raw data files read by this thread, for tests.
    pub(crate) static RAW_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl RawRaster {
    /// A raw raster whose samples are in `data` with `layout`, described by `header` (a dataset
    /// without pixels), read from the files `inputs` besides `data`. Fails, as reading it whole
    /// would, when the file is too short to hold the samples.
    pub(crate) fn open(header: RasterDataset, data: &Path, layout: Layout, inputs: &[&Path]) -> Result<Self> {
        check_len(&layout, std::fs::metadata(data)?.len())?;
        let mut files: Vec<String> =
            std::iter::once(data).chain(inputs.iter().copied()).map(|p| p.to_string_lossy().into_owned()).collect();
        files.dedup();
        let source = RawSource::File(data.to_path_buf());
        Ok(Self { header, window: RawWindow { source, layout, stored_bands: None, inputs: files } })
    }

    /// A raw raster whose samples are in a remote file, read with range requests.
    #[cfg(remote)]
    pub(crate) fn open_remote(header: RasterDataset, reader: crate::http::RangeReader, layout: Layout) -> Result<Self> {
        check_len(&layout, reader.len())?;
        Ok(Self { header, window: RawWindow { source: RawSource::Http(reader), layout, stored_bands: None, inputs: Vec::new() } })
    }

    /// The band stored for each band of the dataset, numbered from 0.
    pub(crate) fn with_stored_bands(mut self, bands: Vec<usize>) -> Self {
        self.window.stored_bands = Some(bands);
        self
    }

    /// Reads every sample: the dataset as read whole.
    pub(crate) fn read(self) -> Result<RasterDataset> {
        // What the header declares, before the samples are read (see `crate::declared`).
        crate::declared::check_dataset(&self.header)?;
        let mut ds = self.header;
        let l = &self.window.layout;
        let all: Vec<usize> = (1..=l.bands).collect();
        ds.raster.data = self.window.read_window(crate::Window { x: 0, y: 0, width: l.cols, height: l.rows }, &all)?;
        Ok(ds)
    }

    /// The raster to be read by window.
    pub(crate) fn into_lazy(self) -> crate::LazyRaster {
        crate::LazyRaster::from_source(self.header, Box::new(self.window))
    }
}

/// Fails, as [`decode`] does, when a file of `len` bytes is too short for a layout's samples.
fn check_len(l: &Layout, len: u64) -> Result<()> {
    let too_large = || Error::InvalidData(format!("{} x {} x {} samples are too many", l.cols, l.rows, l.bands));
    let n = l.cols.checked_mul(l.rows).and_then(|n| n.checked_mul(l.bands)).ok_or_else(too_large)?;
    let bytes = n.checked_mul(l.data_type.size_bytes()).ok_or_else(too_large)? as u64;
    let body = len.saturating_sub(l.offset as u64);
    if body < bytes {
        return Err(Error::InvalidData(format!("expected {bytes} bytes of pixels, found {body}")));
    }
    Ok(())
}

impl RawWindow {
    /// Reads a window of some bands (numbered from 1), band after band.
    fn read_window(&self, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        let l = &self.layout;
        let size = l.data_type.size_bytes();
        // The samples' buffer, sized from the file's header: checked against the memory the
        // process can use, then allocated fallibly (an error rather than an abort).
        let n = crate::dataset::fallible::len(&[window.width, window.height, bands.len()], RAW_SAMPLES)?;
        crate::dataset::fallible::check_usable(n.checked_mul(size), || {
            format!("{RAW_SAMPLES} ({} x {} x {})", window.width, window.height, bands.len())
        })
        .map_err(|message| Error::Io(std::io::Error::new(std::io::ErrorKind::OutOfMemory, message)))?;
        // The samples of a row of the window are `stride` samples apart in the file.
        let stride = if l.interleave == Interleave::Bip { l.bands } else { 1 };
        let span = if window.width == 0 { 0 } else { ((window.width - 1) * stride + 1) * size };
        // Each row of each band read: its offset in the file and in the window, in file order.
        // A window with no samples (zero width, or no bands) reads nothing, whatever its height: its
        // rows are not listed, so a huge height cannot size the list. Otherwise every row is at
        // most `n` (the width is at least 1), so `height * bands` is within the checked sample count.
        let mut rows = Vec::new();
        if n > 0 {
            rows.reserve_exact(window.height * bands.len());
            for (i, &b) in bands.iter().enumerate() {
                let stored = self.stored_bands.as_ref().and_then(|s| s.get(b - 1).copied()).unwrap_or(b - 1);
                for r in 0..window.height {
                    let row = window.y + r;
                    let file_row = if l.bottom_up { l.rows - 1 - row } else { row };
                    let sample = l.interleave.index(stored, file_row, window.x, l.cols, l.rows, l.bands);
                    rows.push((l.offset as u64 + (sample * size) as u64, (i * window.height + r) * window.width));
                }
            }
        }
        rows.sort_unstable();
        macro_rules! go {
            ($t:ty, $v:ident) => {{
                let mut out: Vec<$t> = crate::dataset::fallible::filled(n, <$t>::default(), RAW_SAMPLES)?;
                if span > 0 {
                    self.for_each_row(&rows, span, |bytes, at| {
                        for (k, v) in out[at..at + window.width].iter_mut().enumerate() {
                            let i = k * stride * size;
                            let a: [u8; size_of::<$t>()] = bytes[i..i + size].try_into().unwrap_or_default();
                            *v = if l.little_endian { <$t>::from_le_bytes(a) } else { <$t>::from_be_bytes(a) };
                        }
                    })?;
                }
                RasterData::$v(out)
            }};
        }
        Ok(typed!(l.data_type, go))
    }

    /// Reads the rows `(offset, index)` (sorted by offset) of `span` bytes each, calling `f` with
    /// each row's bytes and index: rows next to each other in one read, up to `RAW_READ_BYTES`.
    fn for_each_row(&self, rows: &[(u64, usize)], span: usize, mut f: impl FnMut(&[u8], usize)) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        // Runs of rows that follow one another (or overlap, as the bands of a BIP row do).
        let mut runs = Vec::new();
        let mut i = 0;
        while i < rows.len() {
            let start = rows[i].0;
            let mut end = start + span as u64;
            let mut j = i + 1;
            while j < rows.len() && rows[j].0 <= end && rows[j].0 + span as u64 - start <= RAW_READ_BYTES as u64 {
                end = end.max(rows[j].0 + span as u64);
                j += 1;
            }
            runs.push((i..j, start, end));
            i = j;
        }
        let mut reader: Box<dyn ReadSeek> = match &self.source {
            RawSource::File(p) => Box::new(std::fs::File::open(p)?),
            #[cfg(remote)]
            RawSource::Http(r) => Box::new(r.clone()),
        };
        let mut fetched = 0;
        let mut buf = Vec::new();
        for (k, (range, start, end)) in runs.iter().cloned().enumerate() {
            if k >= fetched {
                fetched = self.prefetch(&runs[k..])? + k;
            }
            // A run is at most `RAW_READ_BYTES`, or one row (as long as the header says): a row
            // longer than the memory the process can use is refused, and the buffer allocated
            // fallibly.
            let len = usize::try_from(end - start).ok();
            let len = crate::dataset::fallible::check_usable(len, || "a raw raster's row".to_string())
                .map_err(|message| Error::Io(std::io::Error::new(std::io::ErrorKind::OutOfMemory, message)))?;
            if len > buf.capacity() {
                buf.clear();
                crate::dataset::fallible::reserve(&mut buf, len, "a raw raster's rows")?;
            }
            buf.resize(len, 0);
            reader.seek(SeekFrom::Start(start))?;
            reader.read_exact(&mut buf)?;
            #[cfg(test)]
            RAW_BYTES_READ.with(|c| c.set(c.get() + buf.len() as u64));
            for &(offset, at) in &rows[range] {
                let o = (offset - start) as usize;
                f(&buf[o..o + span], at);
            }
        }
        Ok(())
    }

    /// Fetches the blocks of a remote file's next runs, over up to `RAW_READ_BYTES`, together
    /// (runs a few blocks apart in one request) before they are read. Returns how many runs it
    /// fetched: all of them for a local file.
    fn prefetch(&self, runs: &[(std::ops::Range<usize>, u64, u64)]) -> Result<usize> {
        #[cfg(remote)]
        if let RawSource::Http(r) = &self.source {
            let start = runs.first().map_or(0, |(_, s, _)| *s);
            let next = runs.iter().take_while(|(_, _, e)| e - start <= RAW_READ_BYTES as u64).count().max(1);
            let ranges: Vec<(u64, u64)> = runs[..next].iter().map(|(_, s, e)| (*s, e - s)).collect();
            r.prefetch(&ranges)?;
            return Ok(next);
        }
        Ok(runs.len())
    }
}

trait ReadSeek: std::io::Read + std::io::Seek {}
impl<T: std::io::Read + std::io::Seek> ReadSeek for T {}

impl crate::cog::WindowSource for RawWindow {
    /// Raw reads open the file anew.
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        Some(Box::new(self.clone()))
    }

    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }

    /// A row, as GDAL's raw drivers' blocks.
    fn block_size(&self) -> Option<(usize, usize)> {
        Some((self.layout.cols, 1))
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.inputs.clone())
    }

    fn streamed(&self) -> Option<&dyn crate::cog::StreamedSource> {
        Some(self)
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        if level != 0 {
            return Err(Error::InvalidArgument(format!("no overview {}", level - 1)));
        }
        self.read_window(window, bands)
    }
}

impl crate::cog::StreamedSource for RawWindow {
    fn inputs(&self) -> Vec<String> {
        self.inputs.clone()
    }

    fn read_rows(&self, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_window(window, bands)
    }
}

/// Builds a raster from band-major data and a north-up GDAL geotransform.
pub(crate) fn make_raster(
    cols: usize,
    rows: usize,
    bands: usize,
    data: RasterData,
    gt: [f64; 6],
    crs: CrsInfo,
    nodata: Option<f64>,
) -> Result<Raster> {
    let cfg = raster_config(cols, rows, bands, data.data_type(), gt, crs, nodata)?;
    let mut r = crate::pixel::raster_from_data(cfg, data)?;
    // A south-up grid (positive pixel height) keeps its origin at the top.
    if gt[5] > 0.0 {
        r.y_min = gt[3];
    }
    Ok(r)
}

/// The raster [`make_raster`] builds from samples of `data_type`, without them: its data buffer
/// is empty.
pub(crate) fn raster_header(
    cols: usize,
    rows: usize,
    bands: usize,
    data_type: DataType,
    gt: [f64; 6],
    crs: CrsInfo,
    nodata: Option<f64>,
) -> Result<Raster> {
    if bands == 0 {
        // The error (or empty raster) of a raster without bands.
        return make_raster(cols, rows, 0, RasterData::new_filled(data_type, 0, 0.0), gt, crs, nodata);
    }
    let cfg = raster_config(cols, rows, bands, data_type, gt, crs, nodata)?;
    Ok(Raster {
        cols: cfg.cols,
        rows: cfg.rows,
        bands: cfg.bands,
        x_min: cfg.x_min,
        // A south-up grid (positive pixel height) keeps its origin at the top.
        y_min: if gt[5] > 0.0 { gt[3] } else { cfg.y_min },
        cell_size_x: cfg.cell_size,
        cell_size_y: gt[5].abs(),
        nodata: cfg.nodata,
        data_type,
        crs: cfg.crs,
        metadata: cfg.metadata,
        data: RasterData::new_filled(data_type, 0, 0.0),
    })
}

fn raster_config(
    cols: usize,
    rows: usize,
    bands: usize,
    data_type: DataType,
    gt: [f64; 6],
    crs: CrsInfo,
    nodata: Option<f64>,
) -> Result<RasterConfig> {
    if gt[2] != 0.0 || gt[4] != 0.0 {
        return Err(Error::Unsupported("rotated geotransforms are not supported".into()));
    }
    Ok(RasterConfig {
        cols,
        rows,
        bands,
        x_min: gt[0],
        y_min: gt[3] + gt[5] * rows as f64,
        cell_size: gt[1],
        cell_size_y: Some(gt[5].abs()),
        nodata: nodata.unwrap_or(-9999.0),
        data_type,
        crs,
        metadata: Vec::new(),
    })
}

/// A raster's data converted to another type (values rounded and saturated for integers).
pub(crate) fn convert(r: &Raster, to: DataType) -> Raster {
    if r.data_type == to {
        return r.clone();
    }
    let mut out = r.clone();
    out.data = RasterData::from_f64_vec(to, r.data.to_f64_vec().into_iter().map(|v| if is_int(to) { v.round() } else { v }).collect());
    out.data_type = to;
    out
}

/// `r` converted to `to` (rounded and saturated, see [`convert`]), with a warning that
/// names the type `driver` cannot hold and the type written. GDAL 3.13.3's PNG and JPEG drivers
/// warn before they convert a type they cannot write. They differ from terrio in the type written:
/// GDAL writes those PNG types as Byte where terrio writes UInt16, and writes Int16 and UInt16
/// JPEGs as 12-bit (UInt16 with no type warning) where terrio writes Byte.
pub(crate) fn convert_with_warning(r: &Raster, to: DataType, driver: &str) -> Raster {
    let name = crate::info::gdal_type_name;
    crate::warnings::warn(format!(
        "{driver} driver doesn't support data type {}: written as {}, rounded and saturated to its range",
        name(r.data_type),
        name(to)
    ));
    convert(r, to)
}

/// Whether a type is an integer type.
pub(crate) fn is_int(t: DataType) -> bool {
    !matches!(t, DataType::F32 | DataType::F64)
}

/// The file next to `path` with another extension, matching the extension's case when a file
/// with either case exists.
pub(crate) fn sibling(path: &Path, ext: &str) -> PathBuf {
    let lower = path.with_extension(ext.to_ascii_lowercase());
    if lower.exists() {
        return lower;
    }
    let upper = path.with_extension(ext.to_ascii_uppercase());
    if upper.exists() { upper } else { lower }
}

/// The CRS in a `.prj` file next to `path`, if there is one.
pub(crate) fn read_prj(path: &Path) -> Option<CrsInfo> {
    let text = std::fs::read_to_string(sibling(path, "prj")).ok()?;
    crs_from_text(&text)
}

/// A literal CRS from stored metadata: WKT, a PROJ string or an authority reference.
/// Dataset text must not name a local file to read for a definition.
pub(crate) fn crs_from_text(text: &str) -> Option<CrsInfo> {
    let text = text.trim();
    // Kept without a code, as its transformations are refused.
    if terrio_crs::has_operation_extension(text) {
        return Some(CrsInfo { epsg: None, wkt: Some(text.to_string()), proj4: None });
    }
    // A WKT whose outermost node carries an EPSG identifier (WKT2 `ID`, WKT1 `AUTHORITY`).
    if let Some(code) = root_epsg(text) {
        // The registry's WKT for the code when the stored text is wbraster's or the registry's;
        // otherwise the stored text, as for other WKT a file holds with a code.
        let stored = CrsInfo { epsg: Some(code), wkt: Some(text.to_string()), proj4: None };
        return Some(CrsInfo { epsg: Some(code), wkt: crate::crs::raster_crs_wkt(&stored), proj4: None });
    }
    let mut s = SpatialRef::parse_literal(text).ok()?;
    if s.is_unknown() {
        return None;
    }
    // The registry misidentifies some ESRI names (GCS_North_American_1983 as NAD83(2011)).
    if let Some(code) = esri_name_epsg(text) {
        s.epsg = Some(code);
    } else if let Some(code) = s.epsg {
        // ...and matches some custom CRSs to registered ones of another kind: keep a match only
        // when both are projected, or both geographic.
        let head = text.split('[').next().unwrap_or_default().trim().to_ascii_uppercase();
        let projected = head.starts_with("PROJ");
        let geographic = head.starts_with("GEOG");
        if !crate::crs_fallback::registered_kind_matches(code, projected, geographic) {
            s.epsg = None;
        }
    }
    Some(CrsInfo { epsg: s.epsg, wkt: s.wkt.or_else(|| s.epsg.and_then(|c| crate::raster::CrsInfo::from_epsg(c).wkt)), proj4: s.proj4 })
}

/// The EPSG code in the identifier that closes a WKT's outermost node.
fn root_epsg(wkt: &str) -> Option<u32> {
    let body = wkt.trim_end().strip_suffix(']')?;
    for key in ["ID[\"EPSG\",", "AUTHORITY[\"EPSG\",\""] {
        if let Some(i) = body.rfind(key) {
            let rest = &body[i + key.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let after = rest[digits.len()..].trim_start_matches('"');
            // Only the identifier's closing bracket may follow.
            if !digits.is_empty() && after.trim() == "]" {
                return digits.parse().ok();
            }
        }
    }
    None
}

/// The EPSG code of a WKT whose outermost name is a common ESRI name, as GDAL writes them in
/// `.prj` files.
fn esri_name_epsg(wkt: &str) -> Option<u32> {
    let start = wkt.find('"')? + 1;
    let name = &wkt[start..start + wkt[start..].find('"')?];
    let geographic = match name {
        "GCS_WGS_1984" => Some(4326),
        "GCS_North_American_1983" => Some(4269),
        "GCS_North_American_1927" => Some(4267),
        "GCS_ETRS_1989" => Some(4258),
        "WGS_1984_Web_Mercator_Auxiliary_Sphere" => Some(3857),
        _ => None,
    };
    if geographic.is_some() {
        return geographic;
    }
    let utm = |prefix: &str| -> Option<(u32, bool)> {
        let rest = name.strip_prefix(prefix)?;
        let (zone, hemi) = rest.split_at(rest.len().checked_sub(1)?);
        Some((zone.parse().ok()?, hemi == "N"))
    };
    match (utm("WGS_1984_UTM_Zone_"), utm("NAD_1983_UTM_Zone_"), utm("NAD_1927_UTM_Zone_")) {
        (Some((z, true)), _, _) => Some(32600 + z),
        (Some((z, false)), _, _) => Some(32700 + z),
        (_, Some((z, true)), _) => Some(26900 + z),
        (_, _, Some((z, true))) => Some(26700 + z),
        _ => None,
    }
}

/// A raster's CRS, identifying its EPSG code from its WKT only when the match is plausible (or
/// else its ESRI code).
pub(crate) fn spatial_ref(crs: &CrsInfo) -> SpatialRef {
    let epsg = crs.epsg.or_else(|| crs.wkt.as_deref().and_then(crs_from_text).and_then(|c| c.epsg));
    SpatialRef { epsg, wkt: crate::crs::raster_crs_wkt(crs), proj4: crs.proj4.clone(), esri: None }.with_esri()
}

/// The CRS as WKT that GDAL recognizes.
pub(crate) fn esri_wkt(crs: &CrsInfo) -> Option<String> {
    let crs = spatial_ref(crs);
    compound_wkt1(&crs).or_else(|| super::wkt::gdal_wkt(&crs))
}

/// The WKT 1 of a WKT 2 compound CRS without a code, made of two registered CRSs: GDAL 3.13.4 reads
/// no CRS from a WKT 2 `.prj`. `None` for one with a datum shift of its own, which its codes leave
/// out.
fn compound_wkt1(crs: &SpatialRef) -> Option<String> {
    let wkt = crs.wkt.as_deref().filter(|_| crs.epsg.is_none())?.trim_start().to_ascii_uppercase();
    if !wkt.starts_with("COMPOUNDCRS") || wkt.contains("BOUNDCRS") {
        return None;
    }
    crs.to_wkt1_strict().or_else(|| {
        let (horizontal, vertical) = crs.compound_parts()?;
        SpatialRef::compound(horizontal, vertical).ok()?.to_wkt1_strict()
    })
}

/// Writes a `.prj` file next to `path` when the CRS is known.
pub(crate) fn write_prj(path: &Path, crs: &CrsInfo) -> Result<()> {
    if let Some(w) = esri_wkt(crs) {
        std::fs::write(path.with_extension("prj"), w)?;
    }
    Ok(())
}

/// Parses a number as GDAL does, accepting `nan` and `inf`.
pub(crate) fn parse_f64(s: &str) -> Option<f64> {
    let s = s.trim();
    match s.to_ascii_lowercase().as_str() {
        "nan" | "-nan" | "+nan" => Some(f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        _ => s.parse().ok(),
    }
}

/// Formats a value so that it parses back to the same number of the raster's type.
pub(crate) fn format_value(v: f64, t: DataType) -> String {
    if v.is_nan() {
        "nan".into()
    } else if v.is_infinite() {
        if v > 0.0 { "inf".into() } else { "-inf".into() }
    } else if t == DataType::F32 {
        format!("{}", v as f32)
    } else {
        format!("{v}")
    }
}

/// Formats a nodata value with the digits [`format_value`] gives pixels of type `t`, or those of a
/// Float64 when the type cannot hold it: `1e39` is not a Float32 infinity.
pub(crate) fn format_nodata(v: f64, t: DataType) -> String {
    format_value(v, if crate::cog::nodata_for_data_type(v, t).is_some() { t } else { DataType::F64 })
}

/// Formats a number as C's `printf("%.<precision>g")` does (GDAL's metadata and histograms):
/// `precision` significant digits, trailing zeros removed, scientific notation for exponents
/// below -4 or from `precision` up.
pub(crate) fn fmt_g(v: f64, precision: usize) -> String {
    if v.is_nan() {
        return if v.is_sign_negative() { "-nan".into() } else { "nan".into() };
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let p = precision.max(1);
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    // The exponent after rounding to `p` significant digits.
    let sci = format!("{:.*e}", p - 1, v);
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim =
        |s: &str| -> String { if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() } };
    if exp < -4 || exp >= p as i32 {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exp.abs())
    } else {
        trim(&format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, v))
    }
}

/// What GDAL's `.aux.xml` sidecar (PAM) holds for formats that cannot store it themselves.
#[derive(Debug, Default)]
pub(crate) struct Pam {
    /// The CRS.
    pub crs: Option<CrsInfo>,
    /// The geotransform.
    pub geo_transform: Option<[f64; 6]>,
    /// The first band's nodata value.
    pub nodata: Option<f64>,
    /// Direct dataset-level fallback, distinct from a band-1 declaration.
    pub dataset_nodata: Option<f64>,
    /// Exact 64-bit integer dataset-level nodata when `<NoDataValue>` holds an exact integer.
    pub dataset_integer_nodata: Option<i128>,
    /// Explicit band nodata, with one-based band indices.
    pub band_nodata: Vec<(usize, f64)>,
    /// Exact 64-bit integer band nodata, with one-based band indices.
    pub band_integer_nodata: Vec<(usize, i128)>,
    /// Band color interpretations (`ColorInterp`) other than `Undefined`, with one-based band
    /// indices, as GDAL names them: `Alpha`, `Red`...
    pub band_color_interp: Vec<(usize, String)>,
    /// Band color tables (`<ColorTable>`), with one-based band indices.
    pub band_color_table: Vec<(usize, Vec<[u8; 4]>)>,
    /// Band category names (`<CategoryNames>`), with one-based band indices.
    pub band_categories: Vec<(usize, Vec<String>)>,
    /// Band raster attribute tables (`<GDALRasterAttributeTable>`), with one-based band indices.
    pub band_rat: Vec<(usize, crate::RasterAttributeTable)>,
    /// Dataset metadata (`<Metadata>`): the default domain's items, named `""`, and the other
    /// domains', as [`pam_metadata`] reads them.
    pub metadata: Vec<PamDomain>,
    /// Band descriptions, scales, offsets, units and metadata, with one-based band indices.
    pub band_properties: Vec<(usize, PamBand)>,
}

/// A metadata domain of a PAM dataset or band: its name (`""` for the default one) and items.
pub(crate) type PamDomain = (String, Vec<(String, String)>);

/// What a `<PAMRasterBand>` holds besides nodata and class metadata: its `<Description>`,
/// `<Scale>`, `<Offset>`, `<UnitType>` and `<Metadata>`. `None` and empty fields are elements the
/// sidecar does not give (or gives empty), which leave the file's own values.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct PamBand {
    pub description: Option<String>,
    pub scale: Option<f64>,
    pub offset: Option<f64>,
    pub unit: Option<String>,
    pub metadata: Vec<PamDomain>,
}

/// An element's text as CPL MiniXML gives it to GDAL (GDAL 3.13.2): without leading whitespace.
fn pam_text(element: &crate::drivers::vector::xml::Element) -> &str {
    element.text.trim_start_matches([' ', '\t', '\r', '\n'])
}

/// A number as C's `atof` reads a decimal one, as GDAL's `CPLAtof` does for PAM `<Scale>` and
/// `<Offset>` (GDAL 3.13.2): the longest leading decimal number after whitespace, 0 without one.
/// Hexadecimal floats (`0x1A`), which `strtod` also accepts, are not read: GDAL writes these
/// elements with `%.16g`, so a sidecar holding one is not GDAL's.
pub(crate) fn c_atof(text: &str) -> f64 {
    let s = text.trim_start();
    if let Some(v) = parse_f64(s) {
        return v;
    }
    let bytes = s.as_bytes();
    let mut end = 0;
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let digits = |i: &mut usize| {
        let start = *i;
        while bytes.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i > start
    };
    let mut any = digits(&mut i);
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        any |= digits(&mut i);
    }
    if any {
        end = i;
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            let mut j = i + 1 + usize::from(matches!(bytes.get(i + 1), Some(b'+' | b'-')));
            if digits(&mut j) {
                end = j;
            }
        }
    }
    s[..end].parse().unwrap_or(0.0)
}

/// Orders metadata items as GDAL's sorted `CPLStringList` holds them (GDAL 3.13.2): by key,
/// comparing the keys' upper-cased bytes.
pub(crate) fn sort_metadata_items(items: &mut [(String, String)]) {
    items.sort_by(|(a, _), (b, _)| a.bytes().map(|c| c.to_ascii_uppercase()).cmp(b.bytes().map(|c| c.to_ascii_uppercase())));
}

/// Sets metadata items over others as GDAL's `CPLStringList::SetNameValue` does (GDAL 3.13.2):
/// an item replaces the one of the same key, compared without case, taking its spelling of the
/// key; the result is sorted as GDAL's lists are ([`sort_metadata_items`]). Does nothing when
/// there is nothing to set, leaving `items` in its order.
pub(crate) fn set_metadata_items(items: &mut Vec<(String, String)>, overrides: &[(String, String)]) {
    if overrides.is_empty() {
        return;
    }
    for (key, value) in overrides {
        match items.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            Some(item) => *item = (key.clone(), value.clone()),
            None => items.push((key.clone(), value.clone())),
        }
    }
    sort_metadata_items(items);
}

/// Sets the items of a sidecar's named metadata domains over a dataset's (`band` from 0, `None`
/// for the dataset), domain by domain and item by item, as GDAL reads a file's metadata under its
/// `.aux.xml` (GDAL 3.13.2). The sidecar's `IMAGE_STRUCTURE` domain is left out: terrio takes how
/// a file is stored (`NBITS` among it, which writers keep) from the file itself, where GDAL would
/// report a sidecar's items over the driver's.
pub(crate) fn set_metadata_domains(domains: &mut Vec<crate::dataset::MetadataDomain>, band: Option<usize>, sidecar: &[PamDomain]) {
    for (name, items) in sidecar.iter().filter(|(name, _)| !name.is_empty() && !name.eq_ignore_ascii_case("IMAGE_STRUCTURE")) {
        match domains.iter_mut().find(|(b, d, _)| *b == band && d.eq_ignore_ascii_case(name)) {
            Some((_, _, existing)) => set_metadata_items(existing, items),
            None => domains.push((band, name.clone(), items.clone())),
        }
    }
}

/// Sets a sidecar's dataset and band metadata, descriptions, scales, offsets and units over a
/// dataset's `items`, `bands` and `domains`, as GDAL reads a file under its `.aux.xml` (GDAL
/// 3.13.2, measured): item by item (keys compared without case) and domain by domain; the
/// elements a band of the sidecar leaves out keep the file's values. Sidecar bands beyond `bands`
/// are skipped.
pub(crate) fn apply_pam_metadata(
    metadata: &[PamDomain],
    band_properties: &[(usize, PamBand)],
    items: &mut Vec<(String, String)>,
    bands: &mut [crate::BandMetadata],
    domains: &mut Vec<crate::dataset::MetadataDomain>,
) {
    set_metadata_items(items, pam_default_items(metadata));
    set_metadata_domains(domains, None, metadata);
    for (band, sidecar) in band_properties {
        let Some(target) = band.checked_sub(1).and_then(|i| bands.get_mut(i)) else { continue };
        set_band_properties(target, sidecar);
        set_metadata_domains(domains, Some(band - 1), &sidecar.metadata);
    }
}

/// Sets a sidecar band's description, scale, offset, unit and default-domain items over a band's.
fn set_band_properties(band: &mut crate::BandMetadata, pam: &PamBand) {
    if let Some(description) = &pam.description {
        band.description = Some(description.clone());
    }
    if let Some(scale) = pam.scale {
        band.scale = Some(scale);
    }
    if let Some(offset) = pam.offset {
        band.offset = Some(offset);
    }
    if let Some(unit) = &pam.unit {
        band.unit = Some(unit.clone());
    }
    set_metadata_items(&mut band.items, pam_default_items(&pam.metadata));
}

/// The items of the default domain among a sidecar's metadata domains.
pub(crate) fn pam_default_items(domains: &[PamDomain]) -> &[(String, String)] {
    domains.iter().find(|(name, _)| name.is_empty()).map_or(&[], |(_, items)| items.as_slice())
}

/// The `<Metadata>` domains of a PAM dataset or band element, the default one named `""`, as
/// GDAL's `GDALMultiDomainMetadata::XMLInit` reads them (GDAL 3.13.2): the elements of a domain
/// (named without regard to case) merge, an item replacing an earlier one of the same key (compared without case); `MDI`s
/// without a key are skipped; items are sorted by key ([`sort_metadata_items`]). Domains given as
/// an XML or JSON document (`format="xml"`, `format="json"`) hold no items and are left out, as
/// are domains left empty.
pub(crate) fn pam_metadata(element: &crate::drivers::vector::xml::Element) -> Vec<PamDomain> {
    let mut domains: Vec<PamDomain> = Vec::new();
    for metadata in element.children_named("Metadata") {
        if metadata.attr("format").is_some_and(|f| f.eq_ignore_ascii_case("xml") || f.eq_ignore_ascii_case("json")) {
            continue;
        }
        let domain = metadata.attr("domain").unwrap_or("");
        let index = domains.iter().position(|(d, _)| d.eq_ignore_ascii_case(domain)).unwrap_or_else(|| {
            domains.push((domain.to_string(), Vec::new()));
            domains.len() - 1
        });
        let items: Vec<(String, String)> =
            metadata.children_named("MDI").filter_map(|mdi| Some((mdi.attr("key")?.to_string(), pam_text(mdi).to_string()))).collect();
        set_metadata_items(&mut domains[index].1, &items);
    }
    domains.retain(|(_, items)| !items.is_empty());
    domains
}

/// A `<PAMRasterBand>`'s description, scale, offset, unit and metadata (see [`PamBand`]). As
/// GDAL's `GDALPamRasterBand::XMLInit` (GDAL 3.13.2), a band with a `<Scale>` or an `<Offset>`
/// has both, 1 and 0 standing for the one left out (or empty).
fn pam_band(element: &crate::drivers::vector::xml::Element) -> PamBand {
    let text = |name: &str| element.child(name).map(pam_text).filter(|t| !t.is_empty()).map(str::to_string);
    // An empty (or blank) `<Scale>` or `<Offset>` counts as left out, as `CPLGetXMLValue` gives
    // GDAL its default for it (GDAL 3.12.1, measured).
    let number = |name: &str| text(name).map(|t| c_atof(&t));
    let (scale, offset) = match (number("Scale"), number("Offset")) {
        (None, None) => (None, None),
        (scale, offset) => (Some(scale.unwrap_or(1.0)), Some(offset.unwrap_or(0.0))),
    };
    PamBand { description: text("Description"), scale, offset, unit: text("UnitType"), metadata: pam_metadata(element) }
}

/// The path of the `.aux.xml` sidecar for `path`.
pub(crate) fn pam_path(path: &Path) -> PathBuf {
    let mut aux = path.as_os_str().to_owned();
    aux.push(".aux.xml");
    PathBuf::from(aux)
}

/// Reads the `.aux.xml` sidecar of a dataset, returning the sidecar path and parsed contents when
/// sidecars are enabled and the file exists.
pub(crate) fn read_pam_with_path(path: &Path) -> Option<(PathBuf, Pam)> {
    if crate::config::sidecars_disabled() {
        return None;
    }
    let aux = pam_path(path);
    let text = String::from_utf8(crate::memfs::read(&aux).ok()?).ok()?;
    Some((aux, parse_pam(&text)))
}

/// Reads the `.aux.xml` sidecar of a dataset, if there is one.
pub(crate) fn read_pam(path: &Path) -> Option<Pam> {
    read_pam_with_path(path).map(|(_, pam)| pam)
}

/// Parses a `<ColorTable>` XML element from a PAM `.aux.xml` band.
fn parse_pam_color_table(el: &crate::drivers::vector::xml::Element) -> Vec<[u8; 4]> {
    let channel = |entry: &crate::drivers::vector::xml::Element, name: &str, default: u8| -> u8 {
        entry.attr(name).and_then(|v| v.trim().parse::<i32>().ok()).map_or(default, |v| v.clamp(0, 255) as u8)
    };
    el.children_named("Entry")
        .map(|entry| [channel(entry, "c1", 0), channel(entry, "c2", 0), channel(entry, "c3", 0), channel(entry, "c4", 255)])
        .collect()
}

/// Parses the text of a `.aux.xml` sidecar.
pub(crate) fn parse_pam(xml: &str) -> Pam {
    let element = |name: &str| -> Option<String> {
        let start = xml.find(&format!("<{name}"))?;
        let body = &xml[start..];
        let open_end = body.find('>')? + 1;
        let close = body.find(&format!("</{name}>"))?;
        Some(xml_unescape(body[open_end..close].trim()))
    };
    let crs = element("SRS").and_then(|w| crs_from_text(&w));
    let geo_transform = element("GeoTransform").and_then(|g| {
        let v: Vec<f64> = g.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        <[f64; 6]>::try_from(v).ok()
    });
    let parse_exact_i128 = |text: &str| text.trim().parse::<i128>().ok().filter(|&v| i64::try_from(v).is_ok() || u64::try_from(v).is_ok());
    let root = crate::drivers::vector::xml::parse(xml).ok();
    let band_nodata: Vec<(usize, f64)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| Some((e.attr("band")?.parse::<usize>().ok()?, parse_f64(&e.child("NoDataValue")?.text)?)))
                .collect()
        })
        .unwrap_or_default();
    let band_integer_nodata: Vec<(usize, i128)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| Some((e.attr("band")?.parse::<usize>().ok()?, parse_exact_i128(&e.child("NoDataValue")?.text)?)))
                .collect()
        })
        .unwrap_or_default();
    let band_color_interp: Vec<(usize, String)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| {
                    // GDAL keeps the file's interpretation over an `Undefined` one.
                    let name = crate::geotiff::color_interpretation(&e.child("ColorInterp")?.text);
                    (name != "Undefined").then_some(())?;
                    Some((e.attr("band")?.parse::<usize>().ok()?, name.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let band_color_table: Vec<(usize, Vec<[u8; 4]>)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| {
                    let band = e.attr("band")?.parse::<usize>().ok()?;
                    let table = parse_pam_color_table(e.child("ColorTable")?);
                    (!table.is_empty()).then_some((band, table))
                })
                .collect()
        })
        .unwrap_or_default();
    let band_categories: Vec<(usize, Vec<String>)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| {
                    let band = e.attr("band")?.parse::<usize>().ok()?;
                    let cats: Vec<String> = e.child("CategoryNames")?.children_named("Category").map(|c| c.text.clone()).collect();
                    (!cats.is_empty()).then_some((band, cats))
                })
                .collect()
        })
        .unwrap_or_default();
    let band_rat: Vec<(usize, crate::RasterAttributeTable)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| {
                    let band = e.attr("band")?.parse::<usize>().ok()?;
                    let rat_el = e.child("GDALRasterAttributeTable")?;
                    match crate::rat::parse_rat_xml(rat_el) {
                        Ok(Some(rat)) => Some((band, rat)),
                        Ok(None) => None,
                        Err(err) => {
                            crate::warnings::warn(err.to_string());
                            None
                        }
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let dataset_nodata = root.as_ref().and_then(|root| root.child("NoDataValue").and_then(|e| parse_f64(&e.text)));
    let dataset_integer_nodata = root.as_ref().and_then(|root| root.child("NoDataValue").and_then(|e| parse_exact_i128(&e.text)));
    let nodata = band_nodata.iter().find(|(b, _)| *b == 1).map(|(_, v)| *v).or(dataset_nodata);
    let metadata = root.as_ref().map(pam_metadata).unwrap_or_default();
    let band_properties: Vec<(usize, PamBand)> = root
        .as_ref()
        .map(|root| {
            root.children
                .iter()
                .filter(|e| e.name == "PAMRasterBand")
                .filter_map(|e| Some((e.attr("band")?.parse::<usize>().ok()?, pam_band(e))))
                .filter(|(_, band)| *band != PamBand::default())
                .collect()
        })
        .unwrap_or_default();
    Pam {
        crs,
        geo_transform,
        nodata,
        dataset_nodata,
        dataset_integer_nodata,
        band_nodata,
        band_integer_nodata,
        band_color_interp,
        band_color_table,
        band_categories,
        band_rat,
        metadata,
        band_properties,
    }
}

/// Whether GDAL's driver for `driver` reads and writes a PAM `.aux.xml` `<ColorTable>` on
/// one-based `band` (matching GDAL 3.13.2 `gdalinfo -json`).
///
/// Only drivers whose raster bands defer `GetColorTable()` to `GDALPamRasterBand` expose sidecar
/// color tables: GeoTIFF/COG (band 1), JPEG 2000 (band 1), AAIGrid, GSBG, and XYZ. Drivers that
/// override `GetColorTable()` (PNG, EHdr, ENVI, ERS, JPEG, WebP, RST, HFA, etc.) ignore `.aux.xml`
/// `<ColorTable>` entries.
pub(crate) fn pam_supports_color_table(driver: crate::formats::RasterDriver, band: usize) -> bool {
    band == 1
        && matches!(
            driver,
            crate::formats::RasterDriver::GTiff
                | crate::formats::RasterDriver::Cog
                | crate::formats::RasterDriver::JP2
                | crate::formats::RasterDriver::AAIGrid
                | crate::formats::RasterDriver::GSBG
                | crate::formats::RasterDriver::XYZ
        )
}

/// Records differing band nodata for TIFF, which has only one embedded nodata tag.
#[cfg(test)]
pub(crate) fn write_band_nodata_pam(path: &Path, values: &[Option<f64>]) -> Result<()> {
    write_band_pam(path, Some(values), None, None, None, false)
}

/// Updates or creates a GeoTIFF/COG's `.aux.xml` sidecar with per-band nodata, optional band-1
/// color table (when TIFF cannot embed a `ColorMap`), and/or category names, clearing any stale
/// `ColorTable`, `CategoryNames`, or `GDALRasterAttributeTable` elements on those bands while
/// preserving unrelated PAM elements. `replacing`: the file at `path` is one this write
/// replaced, so its sidecar describes other pixels and nothing of it is kept.
pub(crate) fn write_band_pam(
    path: &Path,
    nodata: Option<&[Option<f64>]>,
    integer_nodata: Option<&[Option<i128>]>,
    band_metadata: Option<&[crate::BandMetadata]>,
    band1_color_table: Option<&[[u8; 4]]>,
    replacing: bool,
) -> Result<()> {
    let mut aux = path.as_os_str().to_owned();
    aux.push(".aux.xml");
    let aux = Path::new(&aux);
    crate::memfs::write(aux, band_pam_xml(&read_pam_bytes(aux, replacing)?, nodata, integer_nodata, band_metadata, band1_color_table)?)?;
    Ok(())
}

/// The `.aux.xml` at `aux`, or an empty one when there is none or `replacing`: the sidecar of a
/// file that is replaced describes the old file (GDAL deletes it).
pub(crate) fn read_pam_bytes(aux: &Path, replacing: bool) -> Result<Vec<u8>> {
    if replacing {
        return Ok(b"<PAMDataset/>".to_vec());
    }
    match crate::memfs::read(aux) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(b"<PAMDataset/>".to_vec()),
        Err(e) => Err(e.into()),
    }
}

/// [`write_band_pam`]'s sidecar: the `existing` one with the bands' nodata, color table and
/// category names replaced.
pub(crate) fn band_pam_xml(
    existing: &[u8],
    nodata: Option<&[Option<f64>]>,
    integer_nodata: Option<&[Option<i128>]>,
    band_metadata: Option<&[crate::BandMetadata]>,
    band1_color_table: Option<&[[u8; 4]]>,
) -> Result<Vec<u8>> {
    use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
    let band1_ct = band1_color_table.filter(|t| !t.is_empty());
    let band_count = nodata
        .map_or(0, <[Option<f64>]>::len)
        .max(band_metadata.map_or(0, <[crate::BandMetadata]>::len))
        .max(usize::from(band1_ct.is_some()));
    let mut reader = quick_xml::Reader::from_reader(existing);
    reader.config_mut().expand_empty_elements = true;
    let mut writer = quick_xml::Writer::new(Vec::new());
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut band = None;
    let mut seen = vec![false; band_count];
    let invalid = |e: quick_xml::Error| crate::Error::InvalidArgument(format!("invalid PAM XML: {e}"));
    let write_nodata = |writer: &mut quick_xml::Writer<Vec<u8>>, value: Option<f64>, exact: Option<i128>| -> Result<()> {
        if let Some(value) = value {
            let formatted = match crate::dataset::exact_nodata(exact, Some(value)) {
                Some(v) => v.to_string(),
                None => super::gtiff_write::format_nodata(value),
            };
            writer.write_event(Event::Start(BytesStart::new("NoDataValue")))?;
            writer.write_event(Event::Text(BytesText::new(&formatted)))?;
            writer.write_event(Event::End(BytesEnd::new("NoDataValue")))?;
        }
        Ok(())
    };
    let write_color_table = |writer: &mut quick_xml::Writer<Vec<u8>>, table: &[[u8; 4]]| -> Result<()> {
        if !table.is_empty() {
            writer.write_event(Event::Start(BytesStart::new("ColorTable")))?;
            for c in table {
                let mut entry = BytesStart::new("Entry");
                let (c1, c2, c3, c4) = (c[0].to_string(), c[1].to_string(), c[2].to_string(), c[3].to_string());
                entry.push_attribute(("c1", c1.as_str()));
                entry.push_attribute(("c2", c2.as_str()));
                entry.push_attribute(("c3", c3.as_str()));
                entry.push_attribute(("c4", c4.as_str()));
                writer.write_event(Event::Empty(entry))?;
            }
            writer.write_event(Event::End(BytesEnd::new("ColorTable")))?;
        }
        Ok(())
    };
    let write_categories = |writer: &mut quick_xml::Writer<Vec<u8>>, categories: &[String]| -> Result<()> {
        if !categories.is_empty() {
            writer.write_event(Event::Start(BytesStart::new("CategoryNames")))?;
            for cat in categories {
                writer.write_event(Event::Start(BytesStart::new("Category")))?;
                writer.write_event(Event::Text(BytesText::new(cat)))?;
                writer.write_event(Event::End(BytesEnd::new("Category")))?;
            }
            writer.write_event(Event::End(BytesEnd::new("CategoryNames")))?;
        }
        Ok(())
    };
    loop {
        let event = reader.read_event().map_err(invalid)?;
        match &event {
            Event::Start(e) if nodata.is_some() && (depth == 1 || depth == 2 && band.is_some()) && e.name().as_ref() == "NoDataValue" => {
                reader.read_to_end(e.name()).map_err(invalid)?;
                continue;
            }
            Event::Start(e)
                if band_metadata.is_some()
                    && depth == 2
                    && band.is_some()
                    && matches!(e.name().as_ref(), "CategoryNames" | "ColorTable" | "GDALRasterAttributeTable") =>
            {
                reader.read_to_end(e.name()).map_err(invalid)?;
                continue;
            }
            Event::Start(e) => {
                if depth == 0 {
                    if seen_root || e.name().as_ref() != "PAMDataset" {
                        return Err(Error::InvalidData("expected one PAMDataset root".into()));
                    }
                    seen_root = true;
                }
                if depth == 1 && e.name().as_ref() == "PAMRasterBand" {
                    band = e
                        .attributes()
                        .filter_map(std::result::Result::ok)
                        .find(|a| a.key.as_ref() == "band")
                        .and_then(|a| a.value.parse::<usize>().ok())
                        .and_then(|b| b.checked_sub(1))
                        .filter(|b| *b < band_count);
                    if let Some(b) = band {
                        seen[b] = true;
                    }
                }
                depth += 1;
            }
            Event::End(_) => {
                if depth == 2 {
                    if let Some(b) = band.take() {
                        if let Some(values) = nodata
                            && let Some(&value) = values.get(b)
                        {
                            let exact = integer_nodata.and_then(|v| v.get(b).copied().flatten());
                            write_nodata(&mut writer, value, exact)?;
                        }
                        if b == 0
                            && let Some(ct) = band1_ct
                        {
                            write_color_table(&mut writer, ct)?;
                        }
                        if let Some(meta) = band_metadata
                            && let Some(m) = meta.get(b)
                        {
                            write_categories(&mut writer, &m.categories)?;
                        }
                    }
                } else if depth == 1 {
                    for b in (0..band_count).filter(|b| !seen[*b]) {
                        let nd = nodata.and_then(|v| v.get(b).copied().flatten());
                        let exact = integer_nodata.and_then(|v| v.get(b).copied().flatten());
                        let ct = if b == 0 { band1_ct.unwrap_or(&[]) } else { &[] };
                        let cats = band_metadata.and_then(|m| m.get(b)).map_or(&[][..], |m| m.categories.as_slice());
                        if nodata.is_none() && ct.is_empty() && cats.is_empty() {
                            continue;
                        }
                        let mut element = BytesStart::new("PAMRasterBand");
                        let number = (b + 1).to_string();
                        element.push_attribute(("band", number.as_str()));
                        writer.write_event(Event::Start(element))?;
                        write_nodata(&mut writer, nd, exact)?;
                        write_color_table(&mut writer, ct)?;
                        write_categories(&mut writer, cats)?;
                        writer.write_event(Event::End(BytesEnd::new("PAMRasterBand")))?;
                    }
                }
                depth = depth.checked_sub(1).ok_or_else(|| Error::InvalidData("unbalanced PAM XML".into()))?;
            }
            Event::Eof => break,
            _ => {}
        }
        writer.write_event(event)?;
    }
    if depth != 0 || !seen_root {
        return Err(Error::InvalidData("unclosed or missing PAMDataset root".into()));
    }
    Ok(writer.into_inner())
}

/// Writes a `.aux.xml` sidecar with CRS, nodata, dataset metadata items, band descriptions,
/// scales, offsets, units, metadata items, category names, raster attribute tables and optional
/// band-1 color table. When there is nothing to record, a sidecar already there is removed
/// instead: it describes an image written earlier at `path`, and its CRS or nodata value would be
/// read as the new image's. The sidecar is named after the whole file name, so no other image
/// shares it.
pub(crate) fn write_pam_with_bands(
    path: &Path,
    crs: Option<&CrsInfo>,
    nodata: Option<f64>,
    bands: usize,
    dataset_items: &[(String, String)],
    band_metadata: &[crate::BandMetadata],
    color_table: &[[u8; 4]],
) -> Result<()> {
    let mut aux = path.as_os_str().to_owned();
    aux.push(".aux.xml");
    match pam_xml_with_bands(crs, nodata, bands, dataset_items, band_metadata, color_table) {
        Some(xml) => std::fs::write(aux, xml)?,
        None => match std::fs::remove_file(aux) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(pam_cleanup_error(path, e)),
            _ => {}
        },
    }
    Ok(())
}

/// Do not leave a newly replaced image readable beside stale PAM metadata on cleanup failure.
/// Removing the output normally suffices. A directory may permit overwriting an existing file
/// but not removing it; in that case truncate the writable output. Report mitigation failures too.
fn pam_cleanup_error(path: &Path, cleanup: std::io::Error) -> Error {
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => return cleanup.into(),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return cleanup.into(),
        Err(error) => {
            return Error::Io(std::io::Error::new(
                cleanup.kind(),
                format!("{cleanup}; could not inspect the new output to invalidate it ({error})"),
            ));
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => cleanup.into(),
        Err(remove) if remove.kind() == std::io::ErrorKind::NotFound => cleanup.into(),
        Err(remove) => match std::fs::OpenOptions::new().write(true).truncate(true).open(path) {
            Ok(_) => cleanup.into(),
            Err(invalidate) => Error::Io(std::io::Error::new(
                cleanup.kind(),
                format!("{cleanup}; could not remove the new output ({remove}) or invalidate it ({invalidate})"),
            )),
        },
    }
}

/// The dataset metadata items a sidecar records: not terrio's own (`TERRIO#`) nor the
/// subdatasets, which GDAL keeps in a domain of their own.
pub(crate) fn pam_dataset_items(items: &[(String, String)]) -> impl Iterator<Item = &(String, String)> {
    items.iter().filter(|(k, _)| {
        !k.starts_with(crate::info::INTERNAL) && !(k.starts_with("SUBDATASET_") && (k.ends_with("_NAME") || k.ends_with("_DESC")))
    })
}

/// Whether a band has what a sidecar records of its description, scale, offset, unit and items,
/// as GDAL's `GDALPamRasterBand::SerializeToXML` writes them (GDAL 3.13.2): a scale of 1 and an
/// offset of 0 are not written.
fn pam_band_properties(meta: &crate::BandMetadata) -> bool {
    meta.description.as_deref().is_some_and(|d| !d.is_empty())
        || meta.unit.as_deref().is_some_and(|u| !u.is_empty())
        || meta.offset.is_some_and(|o| o != 0.0)
        || meta.scale.is_some_and(|s| s != 1.0)
        || !meta.items.is_empty()
}

/// Appends a `<Metadata>` element of `items` (GDAL's default domain) indented by `indent` spaces.
fn push_pam_metadata<'a>(xml: &mut String, items: impl IntoIterator<Item = &'a (String, String)>, indent: usize) {
    let pad = " ".repeat(indent);
    let mut items = items.into_iter().peekable();
    if items.peek().is_none() {
        return;
    }
    xml.push_str(&format!("{pad}<Metadata>\n"));
    for (k, v) in items {
        xml.push_str(&format!("{pad}  <MDI key=\"{}\">{}</MDI>\n", xml_escape(k), xml_escape(v)));
    }
    xml.push_str(&format!("{pad}</Metadata>\n"));
}

/// The text of a `.aux.xml` sidecar with optional CRS, dataset metadata items, per-band nodata,
/// description, scale, offset, unit and metadata items, optional band-1 color table, category
/// names and raster attribute tables; `None` when there is nothing to record.
pub(crate) fn pam_xml_with_bands(
    crs: Option<&CrsInfo>,
    nodata: Option<f64>,
    bands: usize,
    dataset_items: &[(String, String)],
    band_metadata: &[crate::BandMetadata],
    color_table: &[[u8; 4]],
) -> Option<String> {
    let wkt = crs.and_then(esri_wkt);
    let band_count = bands.max(band_metadata.len()).max(usize::from(!color_table.is_empty()));
    let band_ct = |i: usize| (i == 0 && !color_table.is_empty()).then_some(color_table);
    let has_band_data = (0..band_count).any(|i| {
        let meta = band_metadata.get(i);
        (nodata.is_some() && i < bands)
            || band_ct(i).is_some()
            || meta.is_some_and(|m| !m.categories.is_empty() || m.rat.as_ref().is_some_and(|r| !r.is_empty()) || pam_band_properties(m))
    });
    let has_items = pam_dataset_items(dataset_items).next().is_some();
    if wkt.is_none() && !has_band_data && !has_items {
        return None;
    }
    let mut xml = String::from("<PAMDataset>\n");
    if let Some(wkt) = wkt {
        let wkt = xml_escape(&wkt);
        xml.push_str(&format!("  <SRS dataAxisToSRSAxisMapping=\"1,2\">{wkt}</SRS>\n"));
    }
    push_pam_metadata(&mut xml, pam_dataset_items(dataset_items), 2);
    for i in 0..band_count {
        let nd = nodata.filter(|_| i < bands);
        let ct = band_ct(i);
        let meta = band_metadata.get(i);
        let cats = meta.map_or(&[][..], |m| m.categories.as_slice());
        let rat = meta.and_then(|m| m.rat.as_ref()).filter(|r| !r.is_empty());
        let properties = meta.filter(|m| pam_band_properties(m));
        if nd.is_none() && ct.is_none() && cats.is_empty() && rat.is_none() && properties.is_none() {
            continue;
        }
        xml.push_str(&format!("  <PAMRasterBand band=\"{}\">\n", i + 1));
        if let Some(d) = properties.and_then(|m| m.description.as_deref()).filter(|d| !d.is_empty()) {
            xml.push_str(&format!("    <Description>{}</Description>\n", xml_escape(d)));
        }
        if let Some(nd) = nd {
            xml.push_str(&format!("    <NoDataValue>{}</NoDataValue>\n", super::gtiff_write::format_nodata(nd)));
        }
        if let Some(m) = properties {
            if let Some(u) = m.unit.as_deref().filter(|u| !u.is_empty()) {
                xml.push_str(&format!("    <UnitType>{}</UnitType>\n", xml_escape(u)));
            }
            if let Some(o) = m.offset.filter(|o| *o != 0.0) {
                xml.push_str(&format!("    <Offset>{}</Offset>\n", fmt_g(o, 16)));
            }
            if let Some(s) = m.scale.filter(|s| *s != 1.0) {
                xml.push_str(&format!("    <Scale>{}</Scale>\n", fmt_g(s, 16)));
            }
        }
        if let Some(ct) = ct {
            xml.push_str("    <ColorTable>\n");
            for c in ct {
                xml.push_str(&format!("      <Entry c1=\"{}\" c2=\"{}\" c3=\"{}\" c4=\"{}\"/>\n", c[0], c[1], c[2], c[3]));
            }
            xml.push_str("    </ColorTable>\n");
        }
        if !cats.is_empty() {
            xml.push_str("    <CategoryNames>\n");
            for cat in cats {
                xml.push_str(&format!("      <Category>{}</Category>\n", xml_escape(cat)));
            }
            xml.push_str("    </CategoryNames>\n");
        }
        if let Some(m) = properties {
            push_pam_metadata(&mut xml, &m.items, 4);
        }
        if let Some(rat) = rat {
            xml.push_str(&crate::rat::format_rat_xml(rat, 4));
        }
        xml.push_str("  </PAMRasterBand>\n");
    }
    xml.push_str("</PAMDataset>\n");
    Some(xml)
}

/// Decodes the five predefined XML entities.
pub(crate) fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Escapes `&`, `<`, `>` and `"` for XML text and attribute values; `'` is kept, as GDAL's
/// metadata writers keep it. [`crate::drivers::vector::xml::escape`] also escapes `'`.
pub(crate) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A raster whose geotransform is GDAL's default (no georeferencing).
pub(crate) const NO_GEOTRANSFORM: [f64; 6] = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

/// Whether creation options leave a raster its geotransform: not with terrio's
/// `GEOREFERENCED=NO`, given to a raster that has none (any value but `YES`, `TRUE`, `ON` or `1`,
/// the last one given counting). Without a geotransform and without a CRS, a writer writes no
/// georeferencing: no GeoTIFF tie point, GeoJP2 box or world file.
pub(crate) fn georeferenced(creation_options: &[(String, String)]) -> bool {
    creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("GEOREFERENCED")).is_none_or(|(_, v)| crate::config::is_yes(v))
}

/// Preserve a source's absent transform unless the output explicitly assigns one.
pub(crate) fn keep_unreferenced(options: &mut crate::RasterWriteOptions, path: &str, present: bool) {
    let driver = options.driver.or_else(|| crate::formats::RasterDriver::for_extension(path));
    keep_unreferenced_as(options, driver, present);
}

/// [`keep_unreferenced`] for an output of a known driver.
pub(crate) fn keep_unreferenced_as(options: &mut crate::RasterWriteOptions, driver: Option<crate::formats::RasterDriver>, present: bool) {
    if matches!(
        driver,
        Some(
            crate::formats::RasterDriver::GTiff
                | crate::formats::RasterDriver::Cog
                | crate::formats::RasterDriver::JP2
                | crate::formats::RasterDriver::PNG
                | crate::formats::RasterDriver::JPEG
                | crate::formats::RasterDriver::WEBP
        )
    ) && !present
        && options.geo_transform.is_none()
        && !options.creation_options.iter().any(|(key, _)| key.eq_ignore_ascii_case("GEOREFERENCED"))
    {
        options.creation_options.push(("GEOREFERENCED".into(), "NO".into()));
    }
}

/// Whether a raster written to a format that keeps its georeferencing beside the pixels (a
/// GeoJP2 box, a world file) gets it: unless it has no geotransform (`georeferenced` false) and
/// no CRS. A CRS alone is still written, with the raster's unit-pixel grid.
pub(crate) fn writes_georeferencing(r: &Raster, georeferenced: bool) -> bool {
    georeferenced || !spatial_ref(&r.crs).is_unknown()
}

/// GDAL's WKT of WGS 84 in latitude, longitude order (`SRS_WKT_WGS84_LAT_LONG`), which it gives
/// the geolocation arrays of swaths.
pub(crate) const WGS84_LAT_LONG_WKT: &str = "GEOGCS[\"WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563,AUTHORITY[\"EPSG\",\"7030\"]],AUTHORITY[\"EPSG\",\"6326\"]],PRIMEM[\"Greenwich\",0,AUTHORITY[\"EPSG\",\"8901\"]],UNIT[\"degree\",0.0174532925199433,AUTHORITY[\"EPSG\",\"9122\"]],AXIS[\"Latitude\",NORTH],AXIS[\"Longitude\",EAST],AUTHORITY[\"EPSG\",\"4326\"]]";

/// Opens the file `path` for writing, creating it, without truncating a file already there: the
/// writer overwrites it and ends it with [`Rewrite::finish`]. Truncating first would wait for the
/// kernel to finish writing back the old pages, which stalls a write replacing a file written
/// moments before; the file (its permissions, links and open handles) stays the same. A path that
/// is not a regular file (`/dev/null`, a FIFO) is written as it was before, with no truncation.
/// On Windows the file is still truncated when opened: a file another process maps cannot be
/// shortened, so it is refused there, unchanged, rather than after its bytes are overwritten.
///
/// The file's first [`HEAD`] bytes, where formats with a signature put it (TIFF, BigTIFF, PNG,
/// SQLite), are zeroed at once and written last, by [`Rewrite::finish`]: a write interrupted before
/// (the process killed, the disk full) leaves no such file that opens as a raster of old and new
/// bytes. Headerless data files rely on their header sidecar instead ([`write_headerless`]).
pub(crate) fn create_replacing(path: impl AsRef<std::path::Path>) -> std::io::Result<Rewrite> {
    rewrite(open_replacing(path)?)
}

/// The file `path` opened as [`create_replacing`] opens it, not yet changed (except on Windows,
/// where the open truncates it).
fn open_replacing(path: impl AsRef<std::path::Path>) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(cfg!(windows)).open(path)
}

/// [`create_replacing`] of a file [`open_replacing`] opened.
fn rewrite(file: std::fs::File) -> std::io::Result<Rewrite> {
    use std::io::Write;
    let meta = file.metadata()?;
    let regular = meta.is_file();
    let mut rewrite = Rewrite { file, regular, finished: false, head: [0; HEAD], head_len: 0, pos: 0, end: 0, synced: false };
    if regular && meta.len() > 0 {
        // Dropped on a failure here, the rewrite empties the file, as for any failed write.
        rewrite.file.write_all(&[0; HEAD][..meta.len().min(HEAD as u64) as usize])?;
    }
    Ok(rewrite)
}

/// The leading bytes [`Rewrite`] holds back until [`Rewrite::finish`].
const HEAD: usize = 16;

/// A file being written over ([`create_replacing`]). Dropped before [`Self::finish`] (a failed
/// write), a regular file is emptied, so no mix of new and old bytes is left that could read as a
/// raster.
pub(crate) struct Rewrite {
    file: std::fs::File,
    /// A regular file, which can be cut to length; a device or a FIFO cannot.
    regular: bool,
    finished: bool,
    /// The bytes written at offsets below [`HEAD`], written to the file by [`Self::finish`].
    head: [u8; HEAD],
    head_len: usize,
    /// The writer's position.
    pos: u64,
    /// The end of the bytes written so far, where [`Self::finish`] ends the file if the writer
    /// sought back from it.
    end: u64,
    /// Whether the file's own position is `pos` (not after a write or a seek within the head).
    synced: bool,
}

impl Rewrite {
    /// Ends the file at the furthest byte written (or the current position, past it), dropping what
    /// remains of the previous file, and writes its first bytes.
    pub(crate) fn finish(&mut self) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        if self.regular && !self.finished {
            let end = self.pos.max(self.end);
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&self.head[..self.head_len])?;
            self.file.set_len(end)?;
            self.file.seek(SeekFrom::Start(end))?;
            self.synced = true;
        }
        self.finished = true;
        Ok(())
    }

    /// Writes the file's data so far to its device: its pages can then be reclaimed without
    /// writing them, where dirty pages count against a memory limit (a cgroup's). A no-op for a
    /// device or a FIFO, which have no pages of their own to write back.
    pub(crate) fn sync_data(&self) -> std::io::Result<()> {
        if self.regular { self.file.sync_data() } else { Ok(()) }
    }

    /// Whether writes go to the file as they come: a device or FIFO, or a finished file.
    fn direct(&self) -> bool {
        !self.regular || self.finished
    }
}

impl Drop for Rewrite {
    fn drop(&mut self) {
        if self.regular && !self.finished {
            let _ = self.file.set_len(0);
        }
    }
}

impl std::io::Write for Rewrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use std::io::{Seek, SeekFrom};
        if !self.direct() && self.pos < HEAD as u64 {
            let at = self.pos as usize;
            let n = buf.len().min(HEAD - at);
            self.head[at..at + n].copy_from_slice(&buf[..n]);
            self.head_len = self.head_len.max(at + n);
            self.pos += n as u64;
            self.end = self.end.max(self.pos);
            self.synced = false;
            return Ok(n);
        }
        if !self.direct() && !self.synced {
            self.file.seek(SeekFrom::Start(self.pos))?;
            self.synced = true;
        }
        let n = self.file.write(buf)?;
        self.pos += n as u64;
        self.end = self.end.max(self.pos);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl std::io::Seek for Rewrite {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let to = match pos {
            _ if self.direct() => self.file.seek(pos)?,
            SeekFrom::Start(n) => n,
            SeekFrom::Current(d) => self
                .pos
                .checked_add_signed(d)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before the start"))?,
            SeekFrom::End(_) => {
                return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "seek from the end of a file being written over"));
            }
        };
        self.pos = to;
        self.synced = self.direct();
        Ok(to)
    }
}

/// The header sidecar at `path` opened for writing, unchanged, to be emptied before the new data of
/// its headerless data file is written: a write interrupted in the data then leaves no header that
/// would open the file as a raster of old and new bytes. `None` when there is none to empty
/// (missing, or not a regular file).
fn open_header(path: impl AsRef<std::path::Path>) -> std::io::Result<Option<std::fs::File>> {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(f) if f.metadata()?.is_file() => Ok(Some(f)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`write_replacing`] for a headerless data file at `path` whose header sidecar `header` the
/// caller writes after it. The header, then the data file, are first opened, so a write refused
/// there (a read-only file) leaves both as they were; the header is then emptied and the data goes
/// over the old. Elsewhere than on Windows the data file opens unchanged, so the
/// header is emptied before any of its bytes change; on Windows that open truncates it, as
/// [`create_replacing`] does, so a data file another process maps is refused before the header
/// is emptied.
pub(crate) fn write_headerless(
    path: impl AsRef<std::path::Path>,
    header: impl AsRef<std::path::Path>,
    bytes: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    use std::io::Write;
    let header = open_header(header)?;
    // One open for the probe and the write: a second would wait on a FIFO whose reader left.
    let data = open_replacing(path)?;
    if let Some(f) = header {
        f.set_len(0)?;
    }
    let mut file = rewrite(data)?;
    file.write_all(bytes.as_ref())?;
    file.finish()
}

/// [`std::fs::write`] through [`create_replacing`]: `bytes` written over the file at `path`.
pub(crate) fn write_replacing(path: impl AsRef<std::path::Path>, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = create_replacing(path)?;
    file.write_all(bytes.as_ref())?;
    file.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn georeferenced_reads_the_last_value_as_gdal_words_untrimmed() {
        let opts = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        assert!(georeferenced(&opts(&[])), "absent means georeferenced");
        assert!(georeferenced(&opts(&[("COMPRESS", "NO")])));
        for word in ["YES", "true", "On", "1"] {
            assert!(georeferenced(&opts(&[("georeferenced", word)])), "{word}");
        }
        for word in ["NO", "False", "off", "0", "", "y", "2", " YES", "YES "] {
            assert!(!georeferenced(&opts(&[("GEOREFERENCED", word)])), "{word:?}");
        }
        // The last value given counts.
        assert!(georeferenced(&opts(&[("GEOREFERENCED", "NO"), ("GEOREFERENCED", "YES")])));
        assert!(!georeferenced(&opts(&[("GEOREFERENCED", "YES"), ("GEOREFERENCED", "NO")])));
    }

    /// A window with no samples reads nothing, however tall it is: a huge height does not size its
    /// row list (the fuzzer's `raster_headers` target found this as a capacity overflow).
    #[test]
    fn a_window_without_samples_reads_nothing_however_tall() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.bin");
        std::fs::write(&path, [0u8; 4]).unwrap();
        let window = RawWindow {
            source: RawSource::File(path),
            layout: Layout {
                cols: 2,
                rows: 2,
                bands: 1,
                data_type: DataType::U8,
                little_endian: true,
                interleave: Interleave::Bsq,
                offset: 0,
                bottom_up: false,
            },
            stored_bands: None,
            inputs: Vec::new(),
        };
        let data = window.read_window(crate::Window { x: 0, y: 0, width: 0, height: usize::MAX / 2 }, &[1]).unwrap();
        assert!(matches!(&data, RasterData::U8(samples) if samples.is_empty()));
    }

    /// A WKT whose root names an EPSG code is kept as stored, not replaced by the registry's text,
    /// unless the stored text is the registry's or wbraster's generated WKT.
    #[test]
    fn a_root_epsg_wkt_keeps_its_stored_text() {
        let stored = "GEOGCS[\"my WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],\
            PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433],AUTHORITY[\"EPSG\",\"4326\"]]";
        let info = crs_from_text(stored).unwrap();
        assert_eq!(info.epsg, Some(4326));
        assert_eq!(info.wkt.as_deref(), Some(stored));
    }

    /// Until finished, a file written over holds zeros where its signature goes, so an interrupted
    /// write leaves nothing that opens as a raster; a patch of the header lands in the held bytes.
    #[test]
    fn a_rewrite_writes_its_signature_last() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.tif");
        std::fs::write(&path, [b"II*\0".as_slice(), &[7u8; 60]].concat()).unwrap();
        let mut w = create_replacing(&path).unwrap();
        w.write_all(b"II*\0\0\0\0\0").unwrap();
        w.write_all(&[1u8; 24]).unwrap();
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(&on_disk[..HEAD], &[0u8; HEAD]);
        assert_eq!(&on_disk[HEAD..32], &[1u8; 16]);
        w.seek(SeekFrom::Start(4)).unwrap();
        w.write_all(&[9, 0, 0, 0]).unwrap();
        w.seek(SeekFrom::Start(32)).unwrap();
        w.finish().unwrap();
        let mut want = b"II*\0\x09\0\0\0".to_vec();
        want.extend([1u8; 24]);
        assert_eq!(std::fs::read(&path).unwrap(), want);
    }

    /// A header sidecar is emptied before its data file is written over; a missing one is fine.
    #[test]
    fn clearing_a_header_empties_it_and_skips_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, hdr) = (dir.path().join("a.bin"), dir.path().join("a.hdr"));
        std::fs::write(&hdr, "NROWS 2\nNCOLS 2\n").unwrap();
        write_headerless(&bin, &hdr, [2u8; 4]).unwrap();
        assert_eq!(std::fs::metadata(&hdr).unwrap().len(), 0);
        let missing = dir.path().join("missing.hdr");
        write_headerless(&bin, &missing, [3u8; 4]).unwrap();
        assert_eq!(std::fs::read(&bin).unwrap(), [3u8; 4]);
        assert!(!missing.exists());
    }

    /// A data file that cannot be opened for writing, or a header that cannot be emptied, leaves
    /// both as they were, so the old raster still opens; writable ones get the new data and an
    /// emptied header (written again after).
    #[test]
    fn a_refused_data_file_or_header_keeps_both() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, hdr) = (dir.path().join("a.bin"), dir.path().join("a.hdr"));
        std::fs::write(&bin, [1u8; 4]).unwrap();
        std::fs::write(&hdr, "NROWS 2\nNCOLS 2\n").unwrap();
        let read_only = |path: &std::path::Path, on: bool| {
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(on);
            std::fs::set_permissions(path, perms).unwrap();
        };
        for refused in [&bin, &hdr] {
            read_only(refused, true);
            if std::fs::OpenOptions::new().write(true).open(refused).is_ok() {
                return; // root, or a file system ignoring permissions: nothing is refused
            }
            assert!(write_headerless(&bin, &hdr, [2u8; 4]).is_err());
            assert_eq!(std::fs::read_to_string(&hdr).unwrap(), "NROWS 2\nNCOLS 2\n");
            assert_eq!(std::fs::read(&bin).unwrap(), [1u8; 4]);
            read_only(refused, false);
        }
        write_headerless(&bin, &hdr, [2u8; 4]).unwrap();
        assert_eq!(std::fs::read(&bin).unwrap(), [2u8; 4]);
        assert_eq!(std::fs::metadata(&hdr).unwrap().len(), 0);
    }

    /// On Windows a file written over is truncated when it is opened, as `File::create` did: a file
    /// another process maps cannot be shortened, so it is refused there before any byte changes.
    #[cfg(windows)]
    #[test]
    fn a_rewrite_on_windows_truncates_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, hdr) = (dir.path().join("a.bil"), dir.path().join("a.hdr"));
        std::fs::write(&bin, vec![7u8; 1000]).unwrap();
        let rewrite = create_replacing(&bin).unwrap();
        assert_eq!(std::fs::metadata(&bin).unwrap().len(), 0);
        drop(rewrite);
        std::fs::write(&bin, vec![7u8; 1000]).unwrap();
        std::fs::write(&hdr, "NROWS 1\n").unwrap();
        write_headerless(&bin, &hdr, [2u8; 4]).unwrap();
        assert_eq!(std::fs::read(&bin).unwrap(), [2u8; 4]);
    }

    /// A writer that seeks back to patch earlier bytes and finishes there keeps what it wrote past
    /// that point: the file ends at the furthest byte written.
    #[test]
    fn a_rewrite_finished_after_seeking_back_keeps_its_end() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.bin");
        std::fs::write(&path, vec![7u8; 100]).unwrap();
        let mut w = create_replacing(&path).unwrap();
        w.write_all(&[1u8; 40]).unwrap();
        w.seek(SeekFrom::Start(20)).unwrap();
        w.write_all(&[2u8; 2]).unwrap();
        w.finish().unwrap();
        let mut want = vec![1u8; 40];
        want[20..22].copy_from_slice(&[2, 2]);
        assert_eq!(std::fs::read(&path).unwrap(), want);
    }

    /// A headerless raster written to a FIFO opens it once: a reader sees all of its bytes, not the
    /// end of file a second open would leave it waiting after.
    #[cfg(unix)]
    #[test]
    fn a_headerless_raster_streams_to_a_fifo_through_one_open() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let (fifo, hdr) = (dir.path().join("a.bil"), dir.path().join("a.hdr"));
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let reader = {
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                std::fs::File::open(fifo).unwrap().read_to_end(&mut bytes).unwrap();
                bytes
            })
        };
        let (done, wrote) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(write_headerless(&fifo, &hdr, [5u8; 8]).is_ok()));
        assert_eq!(wrote.recv_timeout(std::time::Duration::from_secs(10)), Ok(true), "the write did not end");
        assert_eq!(reader.join().unwrap(), [5u8; 8]);
    }

    /// A device is written over as before, with no truncation to fail on.
    #[cfg(unix)]
    #[test]
    fn writes_replacing_a_device_need_no_truncation() {
        write_replacing("/dev/null", b"terrio").unwrap();
    }

    #[test]
    fn a_rewrite_dropped_unfinished_is_emptied() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.tif");
        std::fs::write(&path, vec![7u8; 1000]).unwrap();
        let mut rewrite = create_replacing(&path).unwrap();
        rewrite.write_all(b"new").unwrap();
        drop(rewrite);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        std::fs::write(&path, vec![7u8; 1000]).unwrap();
        let mut rewrite = create_replacing(&path).unwrap();
        rewrite.write_all(b"new").unwrap();
        rewrite.finish().unwrap();
        drop(rewrite);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    /// `<Metadata>`, `<Description>`, `<Scale>`, `<Offset>` and `<UnitType>` as GDAL 3.13.2 reads
    /// them from a PNG's sidecar (`GetMetadata_List`, `GetMetadataDomainList`, band getters).
    #[test]
    fn pam_metadata_and_band_properties_read_as_gdal() {
        let pairs = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let pam = parse_pam(
            r#"<PAMDataset><Metadata><MDI key="Z">1</MDI><MDI key="a">2</MDI><MDI key="B">3</MDI><MDI key="z">4</MDI><MDI>nokey</MDI><MDI key="E">  lead</MDI></Metadata>
<Metadata domain="D"><MDI key="Z">1</MDI><MDI key="A">2</MDI></Metadata>
<Metadata><MDI key="Y">9</MDI><MDI key="A_B">x</MDI><MDI key="AB">y</MDI><MDI key="a1">y</MDI></Metadata>
<Metadata domain="xml:X" format="xml"><Foo/></Metadata>
<Metadata domain="EMPTY"></Metadata>
<PAMRasterBand band="1"><Scale>abc</Scale><Offset> 3.5e1 </Offset><UnitType>  m </UnitType><Description>  d e  </Description></PAMRasterBand>
<PAMRasterBand band="2"><Description></Description><Scale>-2.5e-1x</Scale></PAMRasterBand>
<PAMRasterBand band="3"><NoDataValue>0</NoDataValue></PAMRasterBand></PAMDataset>"#,
        );
        // Sorted by upper-cased key, a later key replacing an earlier one in its spelling; key-less
        // items skipped, leading whitespace dropped.
        assert_eq!(
            pam.metadata,
            vec![
                (
                    String::new(),
                    pairs(&[("a", "2"), ("a1", "y"), ("AB", "y"), ("A_B", "x"), ("B", "3"), ("E", "lead"), ("Y", "9"), ("z", "4")])
                ),
                ("D".to_string(), pairs(&[("A", "2"), ("Z", "1")])),
            ]
        );
        let band1 = PamBand {
            description: Some("d e  ".into()),
            scale: Some(0.0),
            offset: Some(35.0),
            unit: Some("m ".into()),
            metadata: Vec::new(),
        };
        // A scale without an offset comes with offset 0.
        let band2 = PamBand { scale: Some(-0.25), offset: Some(0.0), ..Default::default() };
        assert_eq!(pam.band_properties, vec![(1, band1), (2, band2)]);
        assert_eq!([c_atof("1e"), c_atof("-.5e+2z"), c_atof("+")], [1.0, -50.0, 0.0]);
    }

    /// An empty or blank `<Scale>`/`<Offset>` is left out, as GDAL 3.12.1 reads it (measured over a
    /// GeoTIFF with scale 2 and offset 5): alone it keeps the file's values; beside the other
    /// element it stands for 1 or 0.
    #[test]
    fn empty_pam_scale_and_offset_are_left_out() {
        let band = |inner: &str| {
            let pam = parse_pam(&format!(r#"<PAMDataset><PAMRasterBand band="1">{inner}</PAMRasterBand></PAMDataset>"#));
            pam.band_properties.first().map(|(_, b)| (b.scale, b.offset))
        };
        assert_eq!(band("<Scale></Scale>"), None);
        assert_eq!(band("<Scale>  </Scale><Offset/>"), None);
        assert_eq!(band("<Scale></Scale><Offset>3</Offset>"), Some((Some(1.0), Some(3.0))));
    }

    /// A sidecar's `IMAGE_STRUCTURE` domain does not reach a dataset's domains, so the stored width
    /// a file gives (`NBITS`) stays the only one; other domains merge by name.
    #[test]
    fn sidecar_image_structure_domain_is_left_out() {
        let mut domains = vec![(Some(0), "IMAGE_STRUCTURE".to_string(), vec![("NBITS".to_string(), "9".to_string())])];
        let sidecar = vec![
            ("image_structure".to_string(), vec![("NBITS".to_string(), "4".to_string())]),
            ("CAL".to_string(), vec![("SOURCE".to_string(), "B".to_string())]),
        ];
        set_metadata_domains(&mut domains, Some(0), &sidecar);
        assert_eq!(
            domains,
            vec![
                (Some(0), "IMAGE_STRUCTURE".to_string(), vec![("NBITS".to_string(), "9".to_string())]),
                (Some(0), "CAL".to_string(), vec![("SOURCE".to_string(), "B".to_string())]),
            ]
        );
    }

    #[test]
    fn pam_nodata_preserves_dataset_fallback_and_other_xml() {
        let xml =
            "<PAMDataset><NoDataValue>-9</NoDataValue><PAMRasterBand band=\"2\"><NoDataValue>-2</NoDataValue></PAMRasterBand></PAMDataset>";
        assert_eq!(parse_pam(xml).nodata, Some(-9.));
        assert_eq!(parse_pam(&xml.replace("<NoDataValue>-9</NoDataValue>", "")).nodata, None);
        let metadata = "<Metadata domain=\"xml:test\">before<b attr=\"v\"/>after<![CDATA[<literal>]]><!--keep--></Metadata>";
        let existing = format!(
            "<PAMDataset>{metadata}<PAMRasterBand band=\"1\"><Description>band</Description><NoDataValue>-1</NoDataValue></PAMRasterBand><PAMRasterBand band=\"2\"/></PAMDataset>"
        );
        let dir = tempfile::tempdir().unwrap();
        let mount = crate::memfs::Mount::new(Vec::new()).unwrap();
        for root in [dir.path(), mount.path()] {
            let path = root.join("output.tif");
            let aux = root.join("output.tif.aux.xml");
            crate::memfs::write(&aux, &existing).unwrap();
            write_band_nodata_pam(&path, &[None, Some(0.1), Some(-3.)]).unwrap();
            let updated = String::from_utf8(crate::memfs::read(&aux).unwrap()).unwrap();
            assert!(updated.contains(&metadata.replace("<b attr=\"v\"/>", "<b attr=\"v\"></b>")));
            assert!(updated.contains("<Description>band</Description>"));
            assert!(!updated.contains("<NoDataValue>-1</NoDataValue>"));
            assert_eq!(parse_pam(&updated).band_nodata, vec![(2, 0.1), (3, -3.)]);
            assert_eq!(parse_pam(&updated).nodata, None);
            crate::memfs::write(&aux, "<PAMDataset/>").unwrap();
            write_band_nodata_pam(&path, &[Some(-8.)]).unwrap();
            assert_eq!(read_pam(&path).unwrap().nodata, Some(-8.));
        }
        let broken = dir.path().join("broken.tif");
        crate::memfs::write(&dir.path().join("broken.tif.aux.xml"), "<PAMDataset><Metadata>").unwrap();
        assert!(write_band_nodata_pam(&broken, &[Some(1.)]).is_err());

        // Passing band_metadata clears stale ColorTable and GDALRasterAttributeTable elements
        // alongside CategoryNames, while keeping unrelated PAM metadata intact.
        let stale_path = dir.path().join("stale.tif");
        let stale_aux = dir.path().join("stale.tif.aux.xml");
        let stale = "<PAMDataset><Metadata domain=\"xml:test\">keep</Metadata><PAMRasterBand band=\"1\">\
            <Description>keep_desc</Description>\
            <ColorTable><Entry c1=\"1\" c2=\"2\" c3=\"3\" c4=\"255\"/></ColorTable>\
            <CategoryNames><Category>old</Category></CategoryNames>\
            <GDALRasterAttributeTable tableType=\"thematic\"><FieldDefn index=\"0\"><Name>Old</Name><Type>0</Type><Usage>0</Usage></FieldDefn><Row index=\"0\"><F>1</F></Row></GDALRasterAttributeTable>\
            </PAMRasterBand></PAMDataset>";
        crate::memfs::write(&stale_aux, stale).unwrap();
        write_band_pam(&stale_path, Some(&[None]), None, Some(&[]), None, false).unwrap();
        let updated = String::from_utf8(crate::memfs::read(&stale_aux).unwrap()).unwrap();
        assert!(updated.contains("keep_desc"), "{updated}");
        assert!(updated.contains("xml:test"), "{updated}");
        let parsed = parse_pam(&updated);
        assert!(parsed.band_color_table.is_empty());
        assert!(parsed.band_categories.is_empty());
        assert!(parsed.band_rat.is_empty());
    }

    #[test]
    fn formats_like_printf_g() {
        assert_eq!(fmt_g(0.1, 8), "0.1");
        assert_eq!(fmt_g(9.96921e36, 8), "9.96921e+36");
        assert_eq!(fmt_g(123456789.0, 8), "1.2345679e+08");
        assert_eq!(fmt_g(1e-5, 15), "1e-05");
        assert_eq!(fmt_g(0.0001, 15), "0.0001");
        assert_eq!(fmt_g(-2.5, 15), "-2.5");
        assert_eq!(fmt_g(100.0, 3), "100");
        assert_eq!(fmt_g(1000.0, 3), "1e+03");
        assert_eq!(fmt_g(0.1f32 as f64, 8), "0.1");
        assert_eq!(fmt_g(0.0, 15), "0");
    }

    #[test]
    fn raw_layouts_round_trip() {
        let data: Vec<i16> = (0..24).map(|i| i as i16 - 5).collect();
        let r = make_raster(4, 3, 2, RasterData::I16(data.clone()), [0.0, 1.0, 0.0, 3.0, 0.0, -1.0], CrsInfo::default(), None).unwrap();
        for interleave in [Interleave::Bsq, Interleave::Bil, Interleave::Bip] {
            for (little, bottom_up) in [(true, false), (false, true)] {
                let l = Layout {
                    cols: 4,
                    rows: 3,
                    bands: 2,
                    data_type: DataType::I16,
                    little_endian: little,
                    interleave,
                    offset: 3,
                    bottom_up,
                };
                let bytes = encode(&r, &l);
                let RasterData::I16(back) = decode(&bytes, &l).unwrap() else { panic!() };
                assert_eq!(back, data);
            }
        }
    }

    /// Marks `file` sparse on Windows so `set_len` to a multi-gigabyte length does not allocate
    /// disk blocks on NTFS. Returns `Ok(false)` only when the volume reports no sparse-file
    /// support, and returns any unexpected Win32 error so the test fails loudly.
    #[cfg(windows)]
    fn mark_sparse(file: &std::fs::File) -> std::io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
        use windows_sys::Win32::System::SystemServices::FILE_SUPPORTS_SPARSE_FILES;

        let handle = file.as_raw_handle();
        let mut flags = 0u32;
        // SAFETY: `handle` is open for the call; optional output pointers are null with zero
        // lengths, and `flags` is a valid writable `u32`.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if flags & FILE_SUPPORTS_SPARSE_FILES == 0 {
            return Ok(false);
        }

        let mut returned = 0u32;
        // SAFETY: `handle` is open for the call; null input/output buffers with zero sizes are
        // what `FSCTL_SET_SPARSE` expects to set the sparse attribute, and `returned` is a valid
        // writable `u32`.
        let ok = unsafe {
            DeviceIoControl(handle, FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut())
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(true)
    }

    /// The samples of a raw raster are allocated fallibly, after a check against the memory the
    /// process can use: a header whose grid holds more (a 64 GiB sparse data file here) is refused
    /// with an error naming the buffer, where an infallible allocation ends the process.
    #[test]
    #[cfg_attr(windows, ignore = "NTFS does not create sparse files with set_len, so the 64 GiB data file fills the runner's disk")]
    fn raw_samples_larger_than_the_usable_memory_are_refused() {
        let (cols, rows) = (1usize << 18, 1usize << 18);
        let usable = crate::dataset::fallible::usable_memory().unwrap_or(u64::MAX);
        if (cols * rows) as u64 <= usable {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.bin");
        let file = std::fs::File::create(&path).unwrap();
        #[cfg(windows)]
        if !mark_sparse(&file).unwrap() {
            return;
        }
        file.set_len((cols * rows) as u64).unwrap();
        let l = Layout {
            cols,
            rows,
            bands: 1,
            data_type: DataType::U8,
            little_endian: true,
            interleave: Interleave::Bsq,
            offset: 0,
            bottom_up: false,
        };
        let header = raster_header(cols, rows, 1, DataType::U8, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], CrsInfo::default(), None).unwrap();
        let raw = RawRaster::open(RasterDataset::with_driver(header, crate::formats::RasterDriver::EHdr, false), &path, l, &[]).unwrap();
        let err = raw.read().map(|_| ()).unwrap_err().to_string();
        assert!(err.contains("a raw raster's samples (262144 x 262144 x 1)") && err.contains("of memory the process can use"), "{err}");
    }

    /// Sets this process's soft limit `resource` to `bytes`, its hard limit kept (a process may not
    /// raise a finite hard limit).
    #[cfg(target_os = "linux")]
    fn set_soft_limit(resource: libc::__rlimit_resource_t, bytes: u64) {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid rlimit, written by the first call and read by the second.
        assert_eq!(unsafe { libc::getrlimit(resource, &mut limit) }, 0);
        limit.rlim_cur = bytes;
        // SAFETY: as above.
        assert_eq!(
            unsafe { libc::setrlimit(resource, &limit) },
            0,
            "a soft limit of {bytes} bytes under a hard limit of {}",
            limit.rlim_max
        );
    }

    /// The address space this process has mapped (`VmSize`).
    #[cfg(target_os = "linux")]
    fn mapped_bytes() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kb =
            status.lines().find_map(|l| l.strip_prefix("VmSize:")).and_then(|v| v.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
        kb.unwrap() * 1024
    }

    /// A raw raster of `cols` x `rows` x `bands` bytes in `interleave`, its data file at `path` sparse
    /// but for the bytes `set` (offset, value).
    #[cfg(target_os = "linux")]
    fn sparse_raw(path: &Path, (cols, rows, bands): (usize, usize, usize), interleave: Interleave, set: &[(u64, u8)]) -> RawRaster {
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::create(path).unwrap();
        file.set_len((cols * rows * bands) as u64).unwrap();
        for &(offset, value) in set {
            file.write_all_at(&[value], offset).unwrap();
        }
        let l = Layout { cols, rows, bands, data_type: DataType::U8, little_endian: true, interleave, offset: 0, bottom_up: false };
        let header = raster_header(cols, rows, bands, DataType::U8, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], CrsInfo::default(), None).unwrap();
        RawRaster::open(RasterDataset::with_driver(header, crate::formats::RasterDriver::EHdr, false), path, l, &[]).unwrap()
    }

    /// The samples' buffer of a raw raster is allocated fallibly: a size that the check against the
    /// usable memory lets through but the allocator cannot give is an error naming the buffer, where
    /// an infallible allocation aborts the process. In a process of its own whose address-space
    /// limit (the soft one, the hard one kept) leaves 64 MiB unmapped: a raster of as many samples
    /// as the memory the process can use (that limit, which counts what is mapped already), its data
    /// file sparse, is read whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn raw_samples_the_allocator_cannot_give_are_an_error() {
        crate::par::alone(120, || {
            let dir = tempfile::tempdir().unwrap();
            let limit = mapped_bytes() + (64 << 20);
            set_soft_limit(libc::RLIMIT_AS, limit);
            assert_eq!(crate::dataset::fallible::usable_memory(), Some(limit));
            let cols = 1 << 16;
            let rows = limit as usize / cols;
            let raw = sparse_raw(&dir.path().join("samples.bin"), (cols, rows, 1), Interleave::Bsq, &[]);
            let err = raw.read().map(|_| ()).unwrap_err().to_string();
            assert_eq!(err, format!("cannot allocate {} bytes for a raw raster's samples", cols * rows));
            true
        });
    }

    /// A run of a raw raster's rows longer than the memory the process can use is refused before its
    /// buffer is allocated: where the system overcommits memory, the allocation succeeds and the
    /// process is killed as the buffer is filled. Rows next to each other are read together up to
    /// 16 MiB, so a longer run is one row, and a band's row in a BIP raster spans the samples of every
    /// band from its first sample to its last. In a process of its own whose resident-set limit
    /// (which the usable memory counts, and Linux does not enforce) is 64 MiB: band 1 of the one row
    /// of 32,768 samples of 4,096 bands (134,213,633 bytes from its first sample to its last) is
    /// refused; of 1,024 bands (33,553,409 bytes), read. The data files are sparse.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_raw_row_longer_than_the_usable_memory_is_refused() {
        crate::par::alone(120, || {
            set_soft_limit(libc::RLIMIT_RSS, 64 << 20);
            assert_eq!(crate::dataset::fallible::usable_memory(), Some(64 << 20));
            let dir = tempfile::tempdir().unwrap();
            let cols = 1 << 15;
            let read = |bands: usize| -> Result<Vec<u8>> {
                // Band 1's first and last samples.
                let set = [(0, 7), (((cols - 1) * bands) as u64, 9)];
                let raw = sparse_raw(&dir.path().join(format!("{bands}.bin")), (cols, 1, bands), Interleave::Bip, &set);
                let options = crate::WindowOptions { bands: vec![1], overview: None };
                let RasterData::U8(samples) = raw.into_lazy().read_window(crate::Window::new(0, 0, cols, 1), &options)?.raster.data else {
                    panic!("bytes")
                };
                Ok(samples)
            };
            match read(4096) {
                Err(e) => assert_eq!(
                    e.to_string(),
                    "a raw raster's row: 134213633 bytes, more than the 67108864 bytes of memory the process can use"
                ),
                Ok(samples) => panic!("a row of 134213633 bytes read: {} samples", samples.len()),
            }
            let samples = read(1024).unwrap();
            assert_eq!((samples.len(), samples[0], samples[cols - 1]), (cols, 7, 9));
            assert_eq!(samples[1..cols - 1].iter().filter(|&&v| v != 0).count(), 0);
            true
        });
    }

    #[test]
    fn raw_windows_read_the_rows_they_cover() {
        let (cols, rows, bands) = (7, 5, 3);
        let data: Vec<i16> = (0..cols * rows * bands).map(|i| i as i16 * 3 - 50).collect();
        let gt = [10.0, 1.0, 0.0, 20.0, 0.0, -1.0];
        let r = make_raster(cols, rows, bands, RasterData::I16(data.clone()), gt, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw.bin");
        for interleave in [Interleave::Bsq, Interleave::Bil, Interleave::Bip] {
            for (little, bottom_up) in [(true, false), (false, true)] {
                let l = Layout { cols, rows, bands, data_type: DataType::I16, little_endian: little, interleave, offset: 5, bottom_up };
                std::fs::write(&path, encode(&r, &l)).unwrap();
                let open = || {
                    let header = raster_header(cols, rows, bands, DataType::I16, gt, CrsInfo::default(), None).unwrap();
                    RawRaster::open(RasterDataset::with_driver(header, crate::formats::RasterDriver::EHdr, false), &path, l, &[]).unwrap()
                };
                // Read whole, as `decode` reads it.
                let RasterData::I16(whole) = open().read().unwrap().raster.data else { panic!() };
                assert_eq!(whole, data, "{interleave:?}");
                let mut lazy = open().into_lazy();
                for (x, y, w, h) in [(0, 0, cols, rows), (2, 1, 3, 2), (6, 4, 1, 1), (0, 3, cols, 2)] {
                    for wanted in [vec![1, 2, 3], vec![3, 1], vec![2]] {
                        let options = crate::WindowOptions { bands: wanted.clone(), overview: None };
                        let RasterData::I16(got) = lazy.read_window(crate::Window::new(x, y, w, h), &options).unwrap().raster.data else {
                            panic!()
                        };
                        let want: Vec<i16> = wanted
                            .iter()
                            .flat_map(|b| (y..y + h).flat_map(move |row| (x..x + w).map(move |c| ((b - 1) * rows + row) * cols + c)))
                            .map(|i| data[i])
                            .collect();
                        assert_eq!(got, want, "{interleave:?} {little} {bottom_up} {x},{y} {w}x{h} {wanted:?}");
                    }
                }
                // A band sequential window reads its samples and nothing else.
                if interleave == Interleave::Bsq {
                    let before = RAW_BYTES_READ.with(|c| c.get());
                    lazy.read_window(crate::Window::new(2, 1, 3, 2), &crate::WindowOptions { bands: vec![2], overview: None }).unwrap();
                    assert_eq!(RAW_BYTES_READ.with(|c| c.get()) - before, 3 * 2 * 2);
                }
            }
        }
        // A file too short for its samples fails to open, as it fails to be read whole.
        let l = Layout {
            cols,
            rows,
            bands,
            data_type: DataType::I16,
            little_endian: true,
            interleave: Interleave::Bsq,
            offset: 0,
            bottom_up: false,
        };
        std::fs::write(&path, [0u8; 10]).unwrap();
        let header = raster_header(cols, rows, bands, DataType::I16, gt, CrsInfo::default(), None).unwrap();
        let err =
            RawRaster::open(RasterDataset::with_driver(header, crate::formats::RasterDriver::EHdr, false), &path, l, &[]).err().unwrap();
        assert_eq!(err.to_string(), decode(&[0u8; 10], &l).unwrap_err().to_string());
    }

    #[test]
    fn raster_headers_are_rasters_without_samples() {
        for gt in [[10.0, 2.0, 0.0, 20.0, 0.0, -3.0], [10.0, 2.0, 0.0, 20.0, 0.0, 3.0]] {
            let crs = CrsInfo::from_epsg(4326);
            let full = make_raster(4, 3, 2, RasterData::F32(vec![1.0; 24]), gt, crs.clone(), Some(-1.0)).unwrap();
            let mut header = raster_header(4, 3, 2, DataType::F32, gt, crs, Some(-1.0)).unwrap();
            assert_eq!(header.data.len(), 0);
            header.data = full.data.clone();
            assert_eq!(format!("{header:?}"), format!("{full:?}"));
        }
    }
}

#[cfg(test)]
mod band_pam_tests {
    #[test]
    fn updates_disk_and_virtual_pam_without_reordering_mixed_content() {
        let dir = tempfile::tempdir().unwrap();
        let mount = crate::memfs::Mount::new([]).unwrap();
        for root in [dir.path(), mount.path()] {
            let path = root.join("raster.tif");
            let aux = root.join("raster.tif.aux.xml");
            let content = r#"<PAMDataset><SRS>EPSG:4326</SRS><!--keep--><Metadata><MDI key="text">before<Part/>after</MDI></Metadata><PAMRasterBand band="1"><NoDataValue>9</NoDataValue><Metadata><MDI key="STATISTICS_MINIMUM">2</MDI></Metadata></PAMRasterBand></PAMDataset>"#;
            crate::memfs::write(&aux, content).unwrap();
            super::write_band_nodata_pam(&path, &[Some(-1.), Some(-2.)]).unwrap();
            let text = String::from_utf8(crate::memfs::read(&aux).unwrap()).unwrap();
            assert!(text.contains("before<Part></Part>after"));
            assert!(text.contains("<!--keep-->"));
            assert!(text.contains("STATISTICS_MINIMUM"));
            assert!(text.contains("<SRS>EPSG:4326</SRS>"));
            assert_eq!(super::parse_pam(&text).band_nodata, vec![(1, -1.), (2, -2.)]);
        }
    }
}

#[cfg(test)]
mod dataset_pam_fallback_tests {
    #[test]
    fn dataset_fallback_applies_to_missing_band_declarations() {
        let pam = super::parse_pam(
            "<PAMDataset><NoDataValue>-10</NoDataValue><PAMRasterBand band=\"2\"><NoDataValue>-20</NoDataValue></PAMRasterBand></PAMDataset>",
        );
        let mut ds = crate::ops::build_raster(
            crate::ops::Grid { width: 1, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
            vec![vec![1.], vec![2.]],
            crate::raster::DataType::F64,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        super::super::nodata::apply(pam, &mut ds);
        assert_eq!(ds.band_nodata, vec![Some(-10.), Some(-20.)]);
    }

    #[test]
    fn band_color_interpretations_apply_but_undefined_ones_do_not() {
        // As GDAL 3.13 reads them: names in any case, `Undefined` and bands beyond the raster's
        // left out.
        let pam = super::parse_pam(
            "<PAMDataset><PAMRasterBand band=\"1\"><ColorInterp>Undefined</ColorInterp></PAMRasterBand><PAMRasterBand band=\"2\"><ColorInterp>alpha</ColorInterp></PAMRasterBand><PAMRasterBand band=\"3\"><ColorInterp>Red</ColorInterp></PAMRasterBand></PAMDataset>",
        );
        assert_eq!(pam.band_color_interp, vec![(2, "Alpha".to_string()), (3, "Red".to_string())]);
        let mut ds = crate::ops::build_raster(
            crate::ops::Grid { width: 1, height: 1, geo_transform: [0., 1., 0., 1., 0., -1.] },
            vec![vec![1.], vec![2.]],
            crate::raster::DataType::F64,
            None,
            &Default::default(),
            crate::ops::convert_value,
        )
        .unwrap();
        super::super::nodata::apply(pam, &mut ds);
        let colors: Vec<Option<&str>> = ds.band_metadata.iter().map(|b| b.color_interp.as_deref()).collect();
        assert_eq!(colors, [None, Some("Alpha")]);
    }
}

/// `/proc/self/fd` is not unlinkable but its regular-file target can still be truncated.
#[cfg(all(test, target_os = "linux"))]
#[test]
fn failed_pam_cleanup_invalidates_an_output_that_cannot_be_unlinked() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let mut output = tempfile::tempfile().unwrap();
    output.write_all(b"new image with stale metadata").unwrap();
    let path = std::path::PathBuf::from(format!("/proc/self/fd/{}", output.as_raw_fd()));
    let error = pam_cleanup_error(&path, std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    assert!(matches!(error, Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied));
    assert_eq!(output.metadata().unwrap().len(), 0);
}
