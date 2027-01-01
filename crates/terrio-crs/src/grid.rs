// SPDX-FileCopyrightText: Copyright (c) 2000, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2019, Even Rouault, <even.rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2022, Even Rouault, <even.rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   PROJ 9.8.1:
//     src/grids.cpp
//     src/transformations/gridshift.cpp

//! Datum shift and geoid grids, read and interpolated as PROJ (<https://proj.org>, MIT licence)
//! does: NTv2 (`.gsb`), GTX (`.gtx`) and the GeoTIFF grids of PROJ-data (`.tif`, from
//! <https://cdn.proj.org>), with their subgrids. PROJ's notice is in `NOTICE`.
//!
//! Grids are looked up by name in, in order: grids registered in memory ([`register_grid`]), the
//! directories of `TERRIO_GRID_DIR`, `PROJ_DATA` and `PROJ_LIB`, PROJ's user directory (where
//! `projsync` writes), and terrio's download cache. When `TERRIO_NETWORK` (or, when it is not set,
//! `PROJ_NETWORK`) is `ON`, a grid found nowhere is downloaded from the PROJ CDN
//! (`TERRIO_CDN_ENDPOINT`, `PROJ_NETWORK_ENDPOINT`, default `https://cdn.proj.org`): read in place
//! with HTTP range requests, as PROJ reads it, fetching only the header and the blocks of the
//! points transformed; or, with `TERRIO_GRID_DOWNLOAD=YES`, downloaded whole into the cache
//! (`TERRIO_GRID_CACHE`, default `~/.cache/terrio/grids`), where later runs find it.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::{
    Arc, Mutex, OnceLock, PoisonError,
    atomic::{AtomicU64, Ordering},
};

const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;
const SEC_TO_RAD: f64 = DEG_TO_RAD / 3600.0;
/// PROJ's relative tolerance at grid edges.
const REL_TOLERANCE: f64 = 1e-5;
const TWO_PI: f64 = 2.0 * std::f64::consts::PI;

/// The area a grid covers and its resolution, in radians (geographic grids) or metres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Extent {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub res_x: f64,
    pub res_y: f64,
    pub geographic: bool,
}

impl Extent {
    fn world() -> Self {
        Self {
            west: -std::f64::consts::PI,
            south: -std::f64::consts::FRAC_PI_2,
            east: std::f64::consts::PI,
            north: std::f64::consts::FRAC_PI_2,
            res_x: std::f64::consts::PI,
            res_y: std::f64::consts::FRAC_PI_2,
            geographic: true,
        }
    }

    fn full_world_longitude(&self) -> bool {
        self.geographic && self.east - self.west + self.res_x >= TWO_PI - 1e-10
    }

    fn contains(&self, o: &Extent) -> bool {
        o.west >= self.west && o.east <= self.east && o.south >= self.south && o.north <= self.north
    }

    /// Whether a point is in the extent, as PROJ's `isPointInExtent`.
    fn holds(&self, mut x: f64, y: f64, eps: f64) -> bool {
        if !(y + eps >= self.south && y - eps <= self.north) {
            return false;
        }
        if self.full_world_longitude() {
            return true;
        }
        if self.geographic {
            if x + eps < self.west {
                x += TWO_PI;
            } else if x - eps > self.east {
                x -= TWO_PI;
            }
        }
        x + eps >= self.west && x - eps <= self.east
    }
}

/// The values of one grid (an NTv2 subfile, a GTX file or a GeoTIFF image).
enum Values {
    /// Samples in memory, each row-major from the southern row, west to east.
    Mem(Vec<Vec<f32>>),
    /// A GeoTIFF image, decoded by block on first use.
    Tiff(TiffImage),
    /// PROJ's `null` grid: zero everywhere.
    Null,
}

/// A GeoTIFF image whose blocks are decoded when first read.
struct TiffImage {
    file: Arc<TiffFile>,
    ifd: usize,
    block_w: usize,
    block_h: usize,
    blocks_per_row: usize,
    blocks: usize,
    planar: bool,
    bottom_up: bool,
    /// Decoded blocks, by block id (planes after one another when planar), each decoded when
    /// first read: reading one afterwards takes no lock, as many threads read them at once.
    cache: Vec<OnceLock<Block>>,
}

/// A decoded block: its data width and raw values.
type Block = (usize, Vec<f64>);

/// Where a GeoTIFF grid's bytes are read from: memory, or a remote file read by range.
enum GridReader {
    Bytes(Cursor<Arc<[u8]>>),
    #[cfg(remote)]
    Remote(Box<dyn crate::network::GridStream>),
}

impl std::io::Read for GridReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            GridReader::Bytes(c) => c.read(buf),
            #[cfg(remote)]
            GridReader::Remote(r) => r.read(buf),
        }
    }
}

impl std::io::Seek for GridReader {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        match self {
            GridReader::Bytes(c) => c.seek(pos),
            #[cfg(remote)]
            GridReader::Remote(r) => r.seek(pos),
        }
    }
}

/// A TIFF decoder over a grid file.
type TiffDecoder = tiff::decoder::Decoder<GridReader>;

struct TiffFile {
    /// The decoder and the image it is on.
    decoder: Mutex<(TiffDecoder, usize)>,
    /// Name of a remote grid so lazy pixel-block I/O errors record `fetch_failed`.
    #[cfg(remote)]
    remote_name: Option<String>,
}

/// One grid with its metadata.
struct Source {
    values: Values,
    width: usize,
    height: usize,
    samples: usize,
    /// GDAL metadata items by (sample, name); sample -1 for the dataset's.
    meta: HashMap<(i32, String), String>,
    nodata: Option<f32>,
    scale_offset: Vec<(f64, f64)>,
    /// The file's first grid, whose metadata a grid without `TYPE` inherits (generic grids).
    first: Option<Arc<Source>>,
    subfile_type: u32,
    format: Format,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Format {
    Ntv2,
    Gtx,
    Tiff,
    Null,
}

impl Source {
    fn meta(&self, key: &str, sample: i32) -> &str {
        match self.meta.get(&(sample, key.to_string())) {
            Some(v) => v,
            None => self.first.as_ref().map(|f| f.meta(key, sample)).unwrap_or(""),
        }
    }

    /// The value of a sample at a column and a row counted from the south, scaled as GDAL's
    /// metadata says unless it is nodata (PROJ's `GTiffGrid::valueAt`).
    fn value(&self, sample: usize, x: usize, y: usize) -> Option<f32> {
        if x >= self.width || y >= self.height || sample >= self.samples {
            return None;
        }
        match &self.values {
            Values::Null => Some(0.0),
            Values::Mem(v) => v.get(sample)?.get(y.checked_mul(self.width)?.checked_add(x)?).copied(),
            Values::Tiff(img) => {
                let row = if img.bottom_up { y } else { self.height - 1 - y };
                let (bx, ox) = (x / img.block_w, x % img.block_w);
                let (by, oy) = (row / img.block_h, row % img.block_h);
                let mut block_idx = by.checked_mul(img.blocks_per_row)?.checked_add(bx)?;
                if img.planar {
                    block_idx = block_idx.checked_add(sample.checked_mul(img.blocks)?)?;
                }
                let id = u32::try_from(block_idx).ok()?;
                let block = img.block(id)?;
                let (w, data) = (&block.0, &block.1);
                let mut off = oy.checked_mul(*w)?.checked_add(ox)?;
                if !img.planar {
                    off = off.checked_mul(self.samples)?.checked_add(sample)?;
                }
                let raw = *data.get(off)?;
                match self.scale_offset.get(sample) {
                    Some(&(scale, offset)) if self.nodata != Some(raw as f32) => Some((raw * scale + offset) as f32),
                    _ => Some(raw as f32),
                }
            }
        }
    }

    fn is_nodata(&self, v: f32) -> bool {
        self.nodata == Some(v) || v.is_nan()
    }
}

impl TiffImage {
    fn block(&self, id: u32) -> Option<&Block> {
        let slot = self.cache.get(id as usize)?;
        if let Some(b) = slot.get() {
            return Some(b);
        }
        let record_io = |err: &tiff::TiffError| {
            #[cfg(remote)]
            if matches!(err, tiff::TiffError::IoError(_))
                && let Some(name) = self.file.remote_name.as_deref()
            {
                record_fetch_failure(name);
            }
            let _ = err;
        };
        let decoded = {
            let mut guard = self.file.decoder.lock().unwrap_or_else(PoisonError::into_inner);
            let (dec, current) = &mut *guard;
            if *current != self.ifd {
                if let Err(err) = dec.seek_to_image(self.ifd) {
                    record_io(&err);
                    return None;
                }
                *current = self.ifd;
            }
            let (w, _) = dec.chunk_data_dimensions(id);
            let chunk = match dec.read_chunk(id) {
                Ok(c) => c,
                Err(err) => {
                    record_io(&err);
                    return None;
                }
            };
            let values = match chunk {
                tiff::decoder::DecodingResult::F32(v) => v.into_iter().map(f64::from).collect(),
                tiff::decoder::DecodingResult::F64(v) => v,
                tiff::decoder::DecodingResult::I16(v) => v.into_iter().map(f64::from).collect(),
                tiff::decoder::DecodingResult::U16(v) => v.into_iter().map(f64::from).collect(),
                tiff::decoder::DecodingResult::I32(v) => v.into_iter().map(f64::from).collect(),
                tiff::decoder::DecodingResult::U32(v) => v.into_iter().map(f64::from).collect(),
                _ => return None,
            };
            (w as usize, values)
        };
        // A block decoded by two threads at once keeps the first.
        Some(slot.get_or_init(|| decoded))
    }
}

/// How a grid is read by the step that uses it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Use {
    /// Horizontal shifts (`hgridshift`): the samples of the latitude and longitude offsets, the
    /// factor to radians, whether longitudes are positive east, and NTv2's west-positive
    /// longitudes.
    H { lat: usize, lon: usize, to_rad: f64, east: bool, ntv2: bool },
    /// Vertical offsets (`vgridshift`): the sample.
    V { sample: usize },
    /// Any other grid (`gridshift`, `xyzgridshift`, `deformation`).
    Generic,
}

/// A grid with its subgrids, as PROJ nests them.
#[derive(Clone)]
pub(crate) struct Grid {
    pub ext: Extent,
    src: Arc<Source>,
    usage: Use,
    children: Vec<Grid>,
}

impl Grid {
    fn width(&self) -> usize {
        self.src.width
    }

    fn height(&self) -> usize {
        self.src.height
    }

    fn is_null(&self) -> bool {
        self.src.format == Format::Null
    }

    /// The type of a generic grid (`HORIZONTAL_OFFSET`, `GEOGRAPHIC_3D_OFFSET`...).
    fn grid_type(&self) -> &str {
        self.src.meta("TYPE", -1)
    }

    /// The most refined grid holding a point.
    fn at(&self, x: f64, y: f64, horizontal: bool) -> &Grid {
        for c in &self.children {
            let eps = if horizontal { (c.ext.res_x + c.ext.res_y) * REL_TOLERANCE } else { 0.0 };
            if c.ext.holds(x, y, eps) {
                return c.at(x, y, horizontal);
            }
        }
        self
    }

    /// The horizontal shift (longitude, latitude) in radians at a node, as PROJ's `valueAt` of
    /// horizontal grids (single precision, longitudes positive east).
    fn hshift(&self, x: usize, y: usize) -> Option<(f32, f32)> {
        if self.is_null() {
            return Some((0.0, 0.0));
        }
        let Use::H { lat, lon, to_rad, east, ntv2 } = self.usage else { return None };
        let la = self.src.value(lat, x, y)?;
        let lo = self.src.value(lon, x, y)?;
        let la = (la as f64 * to_rad) as f32;
        let mut lo = (lo as f64 * to_rad) as f32;
        if ntv2 || !east {
            lo = -lo;
        }
        Some((lo, la))
    }
}

/// The grids of one file, as a step uses them.
pub(crate) struct GridSet {
    grids: Vec<Grid>,
}

impl GridSet {
    fn at(&self, x: f64, y: f64, horizontal: bool) -> Option<&Grid> {
        for g in &self.grids {
            if g.is_null() {
                return Some(g);
            }
            let eps = if horizontal { (g.ext.res_x + g.ext.res_y) * REL_TOLERANCE } else { 0.0 };
            if g.ext.holds(x, y, eps) {
                return Some(g.at(x, y, horizontal));
            }
        }
        None
    }

    fn at_type(&self, kind: &str, x: f64, y: f64) -> Option<&Grid> {
        for g in &self.grids {
            if g.is_null() {
                return Some(g);
            }
            if g.grid_type() != kind {
                continue;
            }
            if g.ext.holds(x, y, 0.0) {
                return Some(g.at(x, y, false));
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Reading grid files.

/// A grid file read: its format and grids in file order.
struct GridFile {
    /// Each grid's extent and values, with its name and its parent's name (NTv2 subfile names,
    /// or GDAL metadata's `grid_name` and `parent_grid_name`).
    sources: Vec<(Extent, Arc<Source>, String, String)>,
    format: Format,
}

fn null_file() -> GridFile {
    let src = Arc::new(Source {
        values: Values::Null,
        width: 3,
        height: 3,
        samples: 3,
        meta: HashMap::new(),
        nodata: None,
        scale_offset: Vec::new(),
        first: None,
        subfile_type: 0,
        format: Format::Null,
    });
    GridFile { sources: vec![(Extent::world(), src, String::new(), String::new())], format: Format::Null }
}

fn f64_at(b: &[u8], off: usize, le: bool) -> Option<f64> {
    let s: [u8; 8] = b.get(off..off + 8)?.try_into().ok()?;
    Some(if le { f64::from_le_bytes(s) } else { f64::from_be_bytes(s) })
}

fn i32_at(b: &[u8], off: usize, le: bool) -> Option<i32> {
    let s: [u8; 4] = b.get(off..off + 4)?.try_into().ok()?;
    Some(if le { i32::from_le_bytes(s) } else { i32::from_be_bytes(s) })
}

fn f32_at(b: &[u8], off: usize, le: bool) -> Option<f32> {
    let s: [u8; 4] = b.get(off..off + 4)?.try_into().ok()?;
    Some(if le { f32::from_le_bytes(s) } else { f32::from_be_bytes(s) })
}

/// Reads an NTv2 file (`GS_TYPE=SECONDS`), as PROJ's `NTv2GridSet::open`.
fn read_ntv2(b: &[u8]) -> Option<GridFile> {
    if b.get(56..63)? != b"SECONDS" {
        return None;
    }
    let le = b[8] == 11;
    let subfiles = i32_at(b, 40, le)?.max(0) as usize;
    let mut pos = 176;
    let mut out = Vec::new();
    for _ in 0..subfiles {
        let h = b.get(pos..pos + 176)?;
        if &h[..8] != b"SUB_NAME" {
            return None;
        }
        let name = String::from_utf8_lossy(&h[8..16]).to_string();
        let parent = String::from_utf8_lossy(&h[24..32]).to_string();
        let g = |i: usize| f64_at(h, 72 + 16 * i, le);
        let ext = Extent {
            south: g(0)? * DEG_TO_RAD / 3600.0,
            north: g(1)? * DEG_TO_RAD / 3600.0,
            east: -g(2)? * DEG_TO_RAD / 3600.0,
            west: -g(3)? * DEG_TO_RAD / 3600.0,
            res_y: g(4)? * DEG_TO_RAD / 3600.0,
            res_x: g(5)? * DEG_TO_RAD / 3600.0,
            geographic: true,
        };
        if !(ext.west < ext.east && ext.south < ext.north && ext.res_x > 1e-10 && ext.res_y > 1e-10) {
            return None;
        }
        let cols_f = ((ext.east - ext.west) / ext.res_x + 0.5).abs();
        let rows_f = ((ext.north - ext.south) / ext.res_y + 0.5).abs();
        if !(cols_f < i32::MAX as f64 && rows_f < i32::MAX as f64) {
            return None;
        }
        let cols = cols_f as usize + 1;
        let rows = rows_f as usize + 1;
        let count = usize::try_from(i32_at(h, 168, le)?).ok()?;
        if cols.checked_mul(rows) != Some(count) {
            return None;
        }
        let data = pos.checked_add(176)?;
        let next_pos = data.checked_add(count.checked_mul(16)?)?;
        if next_pos > b.len() {
            return None;
        }
        let (mut lat, mut lon) = (vec![0f32; count], vec![0f32; count]);
        for y in 0..rows {
            for x in 0..cols {
                // Rows run east to west.
                let off = data + 16 * (y * cols + (cols - 1 - x));
                lat[y * cols + x] = f32_at(b, off, le)?;
                lon[y * cols + x] = f32_at(b, off + 4, le)?;
            }
        }
        let src = Arc::new(Source {
            values: Values::Mem(vec![lat, lon]),
            width: cols,
            height: rows,
            samples: 2,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Ntv2,
        });
        out.push((ext, src, name, parent));
        pos = next_pos;
    }
    Some(GridFile { sources: out, format: Format::Ntv2 })
}

/// Reads a GTX vertical grid, as PROJ's `GTXVerticalShiftGrid::open`.
fn read_gtx(b: &[u8]) -> Option<GridFile> {
    let (yo, mut xo, ys, xs) = (f64_at(b, 0, false)?, f64_at(b, 8, false)?, f64_at(b, 16, false)?, f64_at(b, 24, false)?);
    let (rows, cols) = (i32_at(b, 32, false)?, i32_at(b, 36, false)?);
    if cols <= 0
        || rows <= 0
        || !(xs > 0.0 && xs.is_finite() && ys > 0.0 && ys.is_finite())
        || !(-360.0..=360.0).contains(&xo)
        || !(-90.0..=90.0).contains(&yo)
    {
        return None;
    }
    if xo >= 180.0 {
        xo -= 360.0;
    }
    let (rows, cols) = (rows as usize, cols as usize);
    let count = rows.checked_mul(cols)?;
    if b.len() < 40usize.checked_add(count.checked_mul(4)?)? {
        return None;
    }
    let ext = Extent {
        west: xo * DEG_TO_RAD,
        south: yo * DEG_TO_RAD,
        res_x: xs * DEG_TO_RAD,
        res_y: ys * DEG_TO_RAD,
        east: (xo + xs * (cols - 1) as f64) * DEG_TO_RAD,
        north: (yo + ys * (rows - 1) as f64) * DEG_TO_RAD,
        geographic: true,
    };
    let v: Option<Vec<f32>> = (0..count).map(|i| f32_at(b, 40 + 4 * i, false)).collect();
    let src = Arc::new(Source {
        values: Values::Mem(vec![v?]),
        width: cols,
        height: rows,
        samples: 1,
        meta: HashMap::new(),
        nodata: None,
        scale_offset: Vec::new(),
        first: None,
        subfile_type: 0,
        format: Format::Gtx,
    });
    Some(GridFile { sources: vec![(ext, src, String::new(), String::new())], format: Format::Gtx })
}

/// Parses the items of a `GDAL_METADATA` tag as PROJ does.
fn parse_gdal_metadata(text: &str) -> HashMap<(i32, String), String> {
    let mut out = HashMap::new();
    let mut rest = text;
    while let Some(start) = rest.find("<Item ") {
        let item = &rest[start..];
        let Some(end_tag) = item.find('>') else { break };
        let Some(end_value) = item[end_tag..].find('<').map(|i| i + end_tag) else { break };
        let tag = &item[..end_tag];
        let value = &item[end_tag + 1..end_value];
        let attr = |name: &str| {
            let p = tag.find(&format!("{name}=\""))? + name.len() + 2;
            let q = tag[p..].find('"')?;
            Some(tag[p..p + q].to_string())
        };
        let Some(name) = attr("name") else {
            rest = &item[end_value + 1..];
            continue;
        };
        let sample = attr("sample").and_then(|s| s.parse().ok()).unwrap_or(-1);
        let value = value.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"");
        out.insert((sample, name), value);
        rest = &item[end_value + 1..];
    }
    out
}

/// The bounds of the TIFF decoder for grids: what one chunk (tile or strip) or one tag's value
/// may decode to (`decoding_buffer_size`, which tiff 0.11.3 also applies to tag values), and the
/// compressed bytes read for one chunk (`intermediate_buffer_size`). tiff 0.11.3 parses a file's
/// first IFD with its default limits, which have the same `decoding_buffer_size`. PROJ's GeoTIFF
/// grids are tiled 256 x 256, so a chunk of the largest (`de_lgl_bw_BWTA2017.tif`, 3 samples of
/// `Float32`) is 768 KiB; even the largest image (`us_nga_egm08_25.tif`, 8640 x 4321 `Float32`)
/// as one uncompressed strip, 149 MB, is within both bounds. Tag values hold at most a few hundred thousand chunk offsets.
fn grid_tiff_limits() -> tiff::decoder::Limits {
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = 256 << 20;
    limits.intermediate_buffer_size = 256 << 20;
    limits
}

/// Maximum samples per pixel accepted in a GeoTIFF grid. PROJ grids carry 1 to 4 samples
/// (vertical, horizontal, 3D or velocity shifts); capping bounds per-sample tables on malformed
/// TIFFs.
const MAX_GRID_SAMPLES: usize = 64;

/// Reads the images of a PROJ GeoTIFF grid, as PROJ's `GTiffDataset::nextGrid`.
fn read_tiff(reader: GridReader) -> Option<GridFile> {
    read_tiff_named(reader, None)
}

fn read_tiff_named(reader: GridReader, remote_name: Option<String>) -> Option<GridFile> {
    #[cfg(not(remote))]
    let _ = remote_name;
    use tiff::decoder::Decoder;
    use tiff::tags::Tag;
    let mut dec = Decoder::new(reader).ok()?.with_limits(grid_tiff_limits());
    let mut out = Vec::new();
    let mut infos = Vec::new();
    let mut ifd = 0usize;
    loop {
        let num = |dec: &mut TiffDecoder, t: Tag| dec.find_tag(t).ok().flatten().and_then(|v| v.into_u64().ok());
        let width = usize::try_from(num(&mut dec, Tag::ImageWidth)?).ok()?;
        let height = usize::try_from(num(&mut dec, Tag::ImageLength)?).ok()?;
        let samples = usize::try_from(num(&mut dec, Tag::SamplesPerPixel).unwrap_or(1)).ok()?;
        if samples == 0 || samples > MAX_GRID_SAMPLES {
            return None;
        }
        let planar = num(&mut dec, Tag::PlanarConfiguration).unwrap_or(1) == 2 && samples > 1;
        let subfile_type = u32::try_from(num(&mut dec, Tag::NewSubfileType).unwrap_or(0)).unwrap_or(0);
        let (block_w, block_h) = match num(&mut dec, Tag::TileWidth) {
            Some(tw) => (usize::try_from(tw).ok()?, usize::try_from(num(&mut dec, Tag::TileLength)?).ok()?),
            None => {
                let rows_per_strip = match num(&mut dec, Tag::RowsPerStrip) {
                    Some(0) => return None,
                    Some(r) => usize::try_from(r).unwrap_or(height).min(height),
                    None => height,
                };
                (width, rows_per_strip)
            }
        };
        if width == 0 || height == 0 || block_w == 0 || block_h == 0 {
            return None;
        }
        let geokeys = dec.find_tag(Tag::GeoKeyDirectoryTag).ok().flatten().and_then(|v| v.into_u16_vec().ok()).unwrap_or_default();
        let mut geographic = true;
        let mut pixel_is_area = false;
        let mut i = 4;
        while i + 3 < geokeys.len() {
            match geokeys[i] {
                1024 if geokeys[i + 3] == 1 => geographic = false,
                1025 if geokeys[i + 3] == 1 => pixel_is_area = true,
                _ => {}
            }
            i += 4;
        }
        let f64s = |dec: &mut TiffDecoder, t: Tag| dec.find_tag(t).ok().flatten().and_then(|v| v.into_f64_vec().ok());
        let (mut west, h_res, mut north, v_res);
        if let Some(m) = f64s(&mut dec, Tag::ModelTransformationTag).filter(|m| m.len() == 16) {
            if m[1] != 0.0 || m[4] != 0.0 {
                return None;
            }
            west = m[3];
            h_res = m[0];
            north = m[7];
            v_res = -m[5];
        } else {
            let scale = f64s(&mut dec, Tag::ModelPixelScaleTag).filter(|s| s.len() == 3)?;
            let tie = f64s(&mut dec, Tag::ModelTiepointTag).filter(|t| t.len() == 6)?;
            h_res = scale[0];
            v_res = scale[1];
            west = tie[3] - tie[0] * h_res;
            north = tie[4] + tie[1] * v_res;
        }
        // Reject nonfinite/degenerate resolution. PROJ 9.8.1's GTiffDataset::nextGrid
        // (src/grids.cpp) likewise requires west-to-east resolution and accepts either vertical
        // sign; its additional extent/minimum-resolution checks are not reproduced here.
        if !(h_res > 0.0 && h_res.is_finite() && v_res != 0.0 && v_res.is_finite()) {
            return None;
        }
        if pixel_is_area {
            west += 0.5 * h_res;
            north -= 0.5 * v_res;
        }
        let mul = if geographic { DEG_TO_RAD } else { 1.0 };
        let mut ext = Extent {
            west: west * mul,
            north: north * mul,
            res_x: h_res * mul,
            res_y: v_res.abs() * mul,
            east: (west + h_res * (width as f64 - 1.0)) * mul,
            south: (north - v_res * (height as f64 - 1.0)) * mul,
            geographic,
        };
        if v_res < 0.0 {
            std::mem::swap(&mut ext.north, &mut ext.south);
        }
        let text = dec.find_tag(Tag::Unknown(42112)).ok().flatten().and_then(|v| v.into_string().ok()).unwrap_or_default();
        let meta = parse_gdal_metadata(&text);
        let nodata = dec
            .find_tag(Tag::GdalNodata)
            .ok()
            .flatten()
            .and_then(|v| v.into_string().ok())
            .and_then(|s| s.trim_matches(char::from(0)).trim().parse::<f64>().ok())
            .map(|v| v as f32);
        let scale_offset = parse_scale_offset(&text, samples);
        let blocks_per_row = width.div_ceil(block_w);
        let blocks = blocks_per_row.checked_mul(height.div_ceil(block_h))?;
        // The chunks the file has: no more blocks than these can be decoded, whatever its size
        // tags say.
        let offsets = if dec.get_chunk_type() == tiff::decoder::ChunkType::Tile { Tag::TileOffsets } else { Tag::StripOffsets };
        let chunks = dec.find_tag(offsets).ok().flatten().and_then(|v| v.into_u64_vec().ok()).map_or(0, |v| v.len());
        infos.push((
            ext,
            width,
            height,
            samples,
            planar,
            subfile_type,
            block_w,
            block_h,
            blocks_per_row,
            blocks,
            v_res < 0.0,
            meta,
            nodata,
            scale_offset,
            ifd,
            chunks,
        ));
        ifd += 1;
        if !dec.more_images() || dec.next_image().is_err() {
            break;
        }
    }
    let file = Arc::new(TiffFile {
        decoder: Mutex::new((dec, ifd.saturating_sub(1))),
        #[cfg(remote)]
        remote_name,
    });
    let mut first: Option<Arc<Source>> = None;
    for (
        ext,
        width,
        height,
        samples,
        planar,
        subfile_type,
        block_w,
        block_h,
        blocks_per_row,
        blocks,
        bottom_up,
        meta,
        nodata,
        scale_offset,
        ifd,
        chunks,
    ) in infos
    {
        let grid_name = meta.get(&(-1, "grid_name".to_string())).cloned().unwrap_or_default();
        let parent = meta.get(&(-1, "parent_grid_name".to_string())).cloned().unwrap_or_default();
        let inherits = first
            .as_ref()
            .filter(|f| !meta.contains_key(&(-1, "TYPE".to_string())) && f.meta.contains_key(&(-1, "TYPE".to_string())))
            .cloned();
        let src = Arc::new(Source {
            values: Values::Tiff(TiffImage {
                file: file.clone(),
                ifd,
                block_w,
                block_h,
                blocks_per_row,
                blocks,
                planar,
                bottom_up,
                cache: (0..(if planar { blocks.saturating_mul(samples) } else { blocks }).min(chunks)).map(|_| OnceLock::new()).collect(),
            }),
            width,
            height,
            samples,
            meta,
            nodata,
            scale_offset,
            first: inherits,
            subfile_type,
            format: Format::Tiff,
        });
        if first.is_none() {
            first = Some(src.clone());
        }
        out.push((ext, src, grid_name, parent));
    }
    Some(GridFile { sources: out, format: Format::Tiff })
}

/// Parses per-sample `scale` and `offset` items from `GDAL_METADATA` in a single pass.
/// Keeps the first parseable value for each `(sample, role)`.
fn parse_scale_offset(text: &str, samples: usize) -> Vec<(f64, f64)> {
    let mut scales: Vec<Option<f64>> = vec![None; samples];
    let mut offsets: Vec<Option<f64>> = vec![None; samples];
    let mut any = false;
    let mut rest = text;
    while let Some(start) = rest.find("<Item ") {
        let item = &rest[start..];
        let Some(end_tag) = item.find('>') else { break };
        let Some(end_value) = item[end_tag..].find('<').map(|i| i + end_tag) else { break };
        let tag = &item[..end_tag];
        let attr = |name: &str| {
            let p = tag.find(&format!("{name}=\""))? + name.len() + 2;
            let q = tag[p..].find('"')?;
            Some(&tag[p..p + q])
        };
        if let (Some(sample), Some(role)) = (attr("sample").and_then(|s| s.parse::<usize>().ok()), attr("role"))
            && sample < samples
            && let Ok(v) = item[end_tag + 1..end_value].trim().parse::<f64>()
        {
            match role {
                "scale" if scales[sample].is_none() => {
                    scales[sample] = Some(v);
                    any = true;
                }
                "offset" if offsets[sample].is_none() => {
                    offsets[sample] = Some(v);
                    any = true;
                }
                _ => {}
            }
        }
        rest = &item[end_value + 1..];
    }
    if !any {
        return Vec::new();
    }
    (0..samples).map(|i| (scales[i].unwrap_or(1.0), offsets[i].unwrap_or(0.0))).collect()
}

fn read_file(name: &str, bytes: Arc<[u8]>) -> Option<GridFile> {
    let b: &[u8] = &bytes;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".gtx") {
        return read_gtx(b);
    }
    if b.len() >= 55 && &b[..8] == b"NUM_OREC" && &b[48..55] == b"GS_TYPE" {
        return read_ntv2(b);
    }
    if b.len() >= 4 && (&b[..4] == b"II*\0" || &b[..4] == b"MM\0*" || &b[..4] == b"II+\0" || &b[..4] == b"MM\0+") {
        return read_tiff(GridReader::Bytes(Cursor::new(bytes)));
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Finding grids.

/// The search paths and network setting set by the API, overriding the environment.
#[derive(Default)]
struct Config {
    paths: Option<Vec<std::path::PathBuf>>,
    network: Option<bool>,
}

fn config() -> &'static Mutex<Config> {
    crate::host::before_lock();
    static C: OnceLock<Mutex<Config>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(Config::default()))
}

/// Sets the directories datum shift and geoid grids are looked up in, in order, instead of those
/// of the environment (`TERRIO_GRID_DIR`, `PROJ_DATA`, `PROJ_LIB`, PROJ's user directory and
/// terrio's download cache); `None` goes back to the environment's. As PROJ's
/// `proj_context_set_search_paths`. Transformers created afterwards use them.
///
/// While search paths are set this way, grids are read only from them, from grids registered with
/// [`register_grid`] and, with the network on, from the PROJ CDN: a grid named by a path in a CRS
/// definition (`+nadgrids=/data/a.gsb`, `./a.gsb`, `../a.gsb`) is treated as missing, with a
/// warning, so a definition from untrusted input cannot read grid files from arbitrary paths.
/// Add the grid's directory to the search paths or register it instead. Unlike
/// PROJ, which reads such paths whatever its search paths are.
pub fn set_grid_search_paths(paths: Option<Vec<std::path::PathBuf>>) {
    {
        let mut c = config().lock().unwrap_or_else(PoisonError::into_inner);
        c.paths = paths;
    }
    reset_grid_cache();
}

/// Make the effective grid search directories explicit, refusing path-named grids.
/// This snapshots the configured directories, or the host's default directories when none
/// are configured. Registered grids and the network policy are unchanged. Use this before
/// creating transformers for untrusted CRS definitions.
pub fn confine_grid_search_paths() {
    #[cfg(not(target_family = "wasm"))]
    let paths = search_dirs();
    #[cfg(target_family = "wasm")]
    let paths = Vec::new();
    set_grid_search_paths(Some(paths));
}

/// Enables or disables downloading grids from the PROJ CDN, instead of following the
/// `TERRIO_NETWORK` (or `PROJ_NETWORK`) environment variable; `None` goes back to it. As PROJ's
/// `proj_context_set_enable_network`.
pub fn set_network_enabled(enabled: Option<bool>) {
    {
        let mut c = config().lock().unwrap_or_else(PoisonError::into_inner);
        c.network = enabled;
    }
    reset_grid_cache();
}

/// Grids registered in memory, by name.
fn registered() -> &'static Mutex<HashMap<String, Arc<[u8]>>> {
    crate::host::before_lock();
    static R: OnceLock<Mutex<HashMap<String, Arc<[u8]>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

// Resets invalidate in-flight cache writes as well as entries already stored.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

fn cache_generation() -> u64 {
    CACHE_GENERATION.load(Ordering::SeqCst)
}

/// Grids registered in memory so far, for [`epoch`].
static REGISTRATIONS: AtomicU64 = AtomicU64::new(0);

/// Changes when the grids found may change: a reset of the caches ([`reset_grid_cache`], also by
/// the settings), or a grid registered ([`register_grid`]). What a CRS's definition holds is kept
/// for one epoch (`Def::shared`), as the transformations it holds depend on the grids found.
pub(crate) fn epoch() -> (u64, u64) {
    (cache_generation(), REGISTRATIONS.load(Ordering::SeqCst))
}

/// Files read, by name (`None` when not found or not readable) and cache generation.
type FileCache = Mutex<HashMap<String, (u64, Option<Arc<GridFile>>, Vec<String>)>>;
fn files() -> &'static FileCache {
    crate::host::before_lock();
    static F: OnceLock<FileCache> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A late lookup must not overwrite a result cached after a reset or hide a grid registered
/// meanwhile (`register_grid` stores into `registered` before clearing `files`, and locks are
/// taken in [`hold_for_fork`]'s order: `registered` before `files`).
fn cache_file_result(name: &str, generation: u64, file: Option<Arc<GridFile>>, warnings: Vec<String>) {
    if file.is_none() {
        let names = linked_names(name);
        let reg = registered().lock().unwrap_or_else(PoisonError::into_inner);
        if names.iter().any(|n| reg.contains_key(n.as_str())) {
            return;
        }
        let mut cache = files().lock().unwrap_or_else(PoisonError::into_inner);
        if generation == cache_generation() {
            cache.insert(name.to_string(), (generation, None, warnings));
        }
        return;
    }
    let mut cache = files().lock().unwrap_or_else(PoisonError::into_inner);
    if generation == cache_generation() {
        cache.insert(name.to_string(), (generation, file, warnings));
    }
}

/// Makes a grid file available under a name (such as `us_noaa_conus.tif`), from its bytes: for
/// WebAssembly, where there is no file system, or to use a grid without installing it.
pub fn register_grid(name: &str, bytes: Vec<u8>) {
    {
        let mut r = registered().lock().unwrap_or_else(PoisonError::into_inner);
        r.insert(name.to_string(), Arc::from(bytes));
    }
    // Lookups that found nothing under any of its names (`conus` for `us_noaa_conus.tif`) are
    // forgotten too: they find it now.
    let names = linked_names(name);
    {
        let mut f = files().lock().unwrap_or_else(PoisonError::into_inner);
        for n in &names {
            f.remove(n);
        }
    }
    {
        let mut a = availability().lock().unwrap_or_else(PoisonError::into_inner);
        a.clear();
    }
    // A download of it that failed before no longer counts: the grid is there now (one that
    // fails after is not recorded, see `record_fetch_failure`).
    {
        let mut failures = fetch_failures().lock().unwrap_or_else(PoisonError::into_inner);
        for n in &names {
            failures.remove(n);
        }
    }
    {
        let mut s = sets_cache().lock().unwrap_or_else(PoisonError::into_inner);
        s.retain(|(k, _), _| !names.iter().any(|n| n == k));
    }
    REGISTRATIONS.fetch_add(1, Ordering::SeqCst);
    step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner).clear();
    crate::def::forget_definitions();
}

/// Old names of PROJ-data grids (before PROJ 7), by current name, from the EPSG table.
fn old_names(name: &str) -> Vec<String> {
    super::epsg::grid_alternatives(name)
}

/// A grid's name with the other names it is opened by (see [`other_names`]).
fn linked_names(name: &str) -> Vec<String> {
    let mut names = vec![name.to_string()];
    names.extend(other_names(name));
    names
}

/// The other names a grid is opened by, as PROJ opens it through its database: for its current
/// name (on the PROJ CDN), its names before PROJ 7; for one of those (`conus`), its current name
/// (`us_noaa_conus.tif`) and its other old names. Not a producer's name (`conus.las`), which PROJ
/// only reports a grid by.
fn other_names(name: &str) -> Vec<String> {
    let mut names = old_names(name);
    if let Some(k) = catalog().opened_by(name) {
        names.extend(std::iter::once(k.name).chain(k.old.iter().copied()).map(str::to_string));
    }
    names.retain(|n| n != name);
    names.sort();
    names.dedup();
    names
}

/// Whether network access to the PROJ CDN is enabled.
pub(crate) fn network_enabled() -> bool {
    if let Some(n) = config().lock().unwrap_or_else(PoisonError::into_inner).network {
        return n;
    }
    let on = |v: String| matches!(v.trim().to_ascii_uppercase().as_str(), "ON" | "YES" | "TRUE" | "1");
    #[cfg(not(target_family = "wasm"))]
    {
        if let Some(v) = crate::host::config_any(&["TERRIO_NETWORK", "PROJ_NETWORK"]) {
            return on(v);
        }
    }
    let _ = on;
    false
}

#[cfg(not(target_family = "wasm"))]
fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty())).map(Into::into)
}

/// The directory downloaded grids are kept in.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn cache_dir() -> Option<std::path::PathBuf> {
    if let Some(d) = std::env::var_os("TERRIO_GRID_CACHE").filter(|d| !d.is_empty()) {
        return Some(d.into());
    }
    if let Some(d) = std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()) {
        return Some(std::path::PathBuf::from(d).join("terrio").join("grids"));
    }
    if cfg!(windows)
        && let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|d| !d.is_empty())
    {
        return Some(std::path::PathBuf::from(d).join("terrio").join("grids"));
    }
    home().map(|h| h.join(".cache").join("terrio").join("grids"))
}

/// The directories grids are looked up in.
#[cfg(not(target_family = "wasm"))]
fn search_dirs() -> Vec<std::path::PathBuf> {
    if let Some(p) = config().lock().unwrap_or_else(PoisonError::into_inner).paths.clone() {
        return p;
    }
    // Unit tests do not see the grids installed on the machine (PROJ's directories, terrio's
    // download cache), which change the transformations PROJ and terrio pick: their results are
    // those of a machine without grids. Tests needing grids set the search paths or register them.
    if cfg!(test) {
        std::env::var_os("TERRIO_GRID_DIR")
            .map(|v| std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect())
            .unwrap_or_default()
    } else {
        machine_search_dirs()
    }
}

/// The directories grids are looked up in by default: those of `TERRIO_GRID_DIR`, `PROJ_DATA`
/// and `PROJ_LIB`, PROJ's user directory and terrio's download cache.
#[cfg(not(target_family = "wasm"))]
fn machine_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    for var in ["TERRIO_GRID_DIR", "PROJ_DATA", "PROJ_LIB"] {
        if let Some(v) = std::env::var_os(var) {
            dirs.extend(std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()));
        }
    }
    // PROJ's user writable directory, where projsync and PROJ's network cache put grids.
    if let Some(d) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        dirs.push(std::path::PathBuf::from(d).join("proj"));
    } else if cfg!(windows) {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|d| !d.is_empty()) {
            dirs.push(std::path::PathBuf::from(d).join("proj"));
        }
    } else if let Some(h) = home() {
        dirs.push(if cfg!(target_os = "macos") { h.join("Library/Application Support/proj") } else { h.join(".local/share/proj") });
    }
    dirs.extend(cache_dir());
    dirs
}

/// The largest grid file read, larger than any grid on the PROJ CDN; the same as the download
/// limit (`network::MAX_GRID_DOWNLOAD_BYTES`).
#[cfg(not(target_family = "wasm"))]
const MAX_GRID_BYTES: u64 = 2 << 30;
#[cfg(remote)]
const _: () = assert!(MAX_GRID_BYTES == crate::network::MAX_GRID_DOWNLOAD_BYTES);

/// Whether file metadata is that of a grid file that can be read: a regular file of at most
/// [`MAX_GRID_BYTES`].
#[cfg(not(target_family = "wasm"))]
fn readable_grid(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && meta.len() <= MAX_GRID_BYTES
}

/// Whether a path is a grid file that [`read_grid_file`] reads.
#[cfg(not(target_family = "wasm"))]
fn is_grid_file(p: &std::path::Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| readable_grid(&m))
}

/// Keep untrusted grid names bounded and escape controls before displaying diagnostics.
pub(crate) fn diagnostic_grid_name(name: &str) -> String {
    // Omit URL-shaped input before truncation, which could leave private userinfo visible.
    if name.contains("://") {
        return "<URL-shaped grid name omitted>".into();
    }
    name.chars().take(120).flat_map(char::escape_debug).collect()
}

/// The bytes of a regular file of at most [`MAX_GRID_BYTES`]: devices, FIFOs and directories are
/// never read, and a file growing while it is read is cut off rather than read without bound.
#[cfg(not(target_family = "wasm"))]
fn read_grid_file(p: &std::path::Path) -> Option<Arc<[u8]>> {
    use std::io::Read;
    let meta = std::fs::metadata(p).ok()?;
    if meta.is_file() && meta.len() > MAX_GRID_BYTES {
        crate::warnings::warn(format!(
            "grid file is not read: larger than {MAX_GRID_BYTES} bytes ({})",
            diagnostic_grid_name(&p.to_string_lossy())
        ));
        return None;
    }
    if !readable_grid(&meta) {
        return None;
    }
    // The file may have been replaced since: open without blocking (a FIFO waits for a writer
    // otherwise), then check what was opened.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(p).ok()?;
    let meta = file.metadata().ok()?;
    if !readable_grid(&meta) {
        return None;
    }
    // read_to_end grows the buffer as needed; reserve only a modest part of the claimed size.
    let mut buf = Vec::with_capacity(usize::try_from(meta.len().min(64 << 20)).ok()?);
    file.take(MAX_GRID_BYTES + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= MAX_GRID_BYTES).then(|| Arc::from(buf))
}

/// Where a grid name is looked for on disk.
#[cfg(not(target_family = "wasm"))]
enum GridLocation<'a> {
    /// A path (absolute, or starting with `./` or `../`), read as given.
    Path(&'a std::path::Path),
    /// A name relative to the search directories, such as `us_noaa_conus.tif` or
    /// `subdir/grid.gsb`: every component is a plain name, so it stays inside them.
    InSearchDirs,
    /// Neither: a path while the search paths are set from code (which confine grids to them), or
    /// a relative name that leaves the search directories (`a/../../etc/hosts`).
    Refused,
}

#[cfg(not(target_family = "wasm"))]
fn grid_location(name: &str) -> GridLocation<'_> {
    use std::path::Component;
    let p = std::path::Path::new(name);
    let first = p.components().next();
    if p.is_absolute() || p.has_root() || matches!(first, Some(Component::Prefix(_) | Component::CurDir | Component::ParentDir)) {
        // As PROJ, a grid named by a path is read from it, unless the search paths were set
        // from code: those then bound what is read, so a CRS definition from untrusted input
        // cannot name any file the process can see.
        if config().lock().unwrap_or_else(PoisonError::into_inner).paths.is_some() {
            let shown = diagnostic_grid_name(name);
            crate::warnings::warn(format!(
                "grid named by a path is not read: grid search paths are set, so grids are read only from them ({shown})"
            ));
            return GridLocation::Refused;
        }
        return GridLocation::Path(p);
    }
    if first.is_some() && p.components().all(|c| matches!(c, Component::Normal(_))) {
        GridLocation::InSearchDirs
    } else {
        let shown = diagnostic_grid_name(name);
        crate::warnings::warn(format!("grid is not read: relative grid names must contain only ordinary path components ({shown})"));
        GridLocation::Refused
    }
}

/// The bytes of a grid file, by name or path, from memory or the local directories.
fn find_local(name: &str) -> Option<Arc<[u8]>> {
    if let Some(b) = registered().lock().unwrap_or_else(PoisonError::into_inner).get(name) {
        return Some(b.clone());
    }
    #[cfg(not(target_family = "wasm"))]
    match grid_location(name) {
        GridLocation::Path(p) => return read_grid_file(p),
        GridLocation::InSearchDirs => {
            for d in search_dirs() {
                if let Some(b) = read_grid_file(&d.join(name)) {
                    return Some(b);
                }
            }
        }
        GridLocation::Refused => {}
    }
    None
}

/// Whether a grid file is present locally (by its name or another of its names).
fn present_locally(name: &str) -> bool {
    let names = linked_names(name);
    {
        let registered = registered().lock().unwrap_or_else(PoisonError::into_inner);
        if names.iter().any(|n| registered.contains_key(n.as_str())) {
            return true;
        }
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let dirs = search_dirs();
        return names.iter().any(|n| match grid_location(n) {
            GridLocation::Path(p) => is_grid_file(p),
            GridLocation::InSearchDirs => dirs.iter().any(|d| is_grid_file(&d.join(n))),
            GridLocation::Refused => false,
        });
    }
    #[allow(unreachable_code)]
    false
}

/// The name a grid is fetched by from the PROJ CDN: its own, or for a name before PROJ 7
/// (`conus`), its current name (`us_noaa_conus.tif`), which PROJ fetches it by through its
/// database. `None` for a grid the CDN cannot serve.
fn cdn_name(name: &str) -> Option<&str> {
    if !single_file_name(name) {
        return None;
    }
    if name.ends_with(".tif") {
        return Some(name);
    }
    catalog().opened_by(name).filter(|k| k.url.is_none() && k.name.ends_with(".tif")).map(|k| k.name)
}

/// Whether a grid can be had: `null`, which needs no file (as [`available`]), found locally, or
/// listed for direct download in PROJ's grid catalog (whether or not the network is enabled).
/// This includes non-CDN URLs and does not assume an unlisted `.tif` exists on the CDN.
pub(crate) fn obtainable(name: &str) -> bool {
    name == "null" || present_locally(name) || catalog().opened_by(name).is_some_and(|grid| grid.direct_download)
}

/// Whether a grid name is a single ordinary file component on this platform.
fn single_file_name(name: &str) -> bool {
    let mut parts = std::path::Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(_))) && parts.next().is_none() && !name.contains(['/', '\\'])
}

/// Whether a grid name can be put in a CDN URL as is: a single file name of ASCII letters,
/// digits, `.`, `_` and `-` (as every grid of the PROJ CDN is named), so that no `%`, `?`, `#` or
/// other character changes the URL's meaning.
#[cfg(any(remote, test))]
fn cdn_file_name(name: &str) -> bool {
    single_file_name(name) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The URL of a grid on the PROJ CDN.
#[cfg(remote)]
fn cdn_url(name: &str) -> Option<String> {
    if !cdn_file_name(name) || !name.ends_with(".tif") {
        return None;
    }
    let endpoint =
        crate::host::config_any(&["TERRIO_CDN_ENDPOINT", "PROJ_NETWORK_ENDPOINT"]).unwrap_or_else(|| "https://cdn.proj.org".into());
    Some(format!("{}/{name}", endpoint.trim_end_matches('/')))
}

/// Whether grids from the CDN are downloaded whole (`TERRIO_GRID_DOWNLOAD=YES`) rather than read
/// by range.
#[cfg(remote)]
fn download_whole() -> bool {
    std::env::var("TERRIO_GRID_DOWNLOAD").is_ok_and(|v| matches!(v.trim().to_ascii_uppercase().as_str(), "YES" | "ON" | "TRUE" | "1"))
}

/// A GeoTIFF grid on the PROJ CDN, read in place by HTTP range requests. `Err(true)` when the
/// CDN does not have it (status 404), `Err(false)` when it could not be read in place.
#[cfg(remote)]
fn open_remote(name: &str) -> Result<GridFile, bool> {
    let url = cdn_url(name).ok_or(true)?;
    let reader = crate::network::open(&url).map_err(|e| e.kind() == std::io::ErrorKind::NotFound)?;
    read_tiff_named(GridReader::Remote(reader), Some(name.to_string())).ok_or(false)
}

/// Downloads a grid whole into the cache directory and reads it. The download goes to a scratch
/// file of its own in the cache directory (concurrent downloads of one grid, from threads of one
/// process or from several processes, never share one), which is removed on failure. It enters
/// the cache by an atomic rename only once it is no larger than [`MAX_GRID_BYTES`] and reads as a
/// grid, so the cache never holds a partial, oversized or unreadable download. `Err(true)` when
/// the grid could not be obtained (a failed request, an oversized download), `Err(false)` when
/// what was obtained is not a grid.
#[cfg(remote)]
fn download(name: &str) -> Result<GridFile, bool> {
    let url = cdn_url(name).ok_or(true)?;
    let dir = cache_dir().ok_or(true)?;
    std::fs::create_dir_all(&dir).map_err(|_| true)?;
    let tmp = tempfile::Builder::new().prefix(&format!(".{name}.")).suffix(".part").tempfile_in(&dir).map_err(|_| true)?.into_temp_path();
    crate::network::download(&url, &tmp).map_err(|_| true)?;
    let file = verified_download(name, &tmp)?;
    // A fixed 0644, readable by other users of a shared cache: tempfile creates scratch files
    // 0600. Grids are public data.
    #[cfg(unix)]
    let _ = std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o644));
    // The verified grid is used even when it cannot be cached; a later process downloads it again.
    let _ = tmp.persist(dir.join(name));
    Ok(file)
}

/// The grid a download holds, when it is a regular file of at most [`MAX_GRID_BYTES`] that reads
/// as a grid of its name's format, a GeoTIFF's chunks all within the file (its pixels are decoded
/// only when used): `Err(true)` when it cannot be read or is larger, `Err(false)` when it is not a
/// complete grid.
#[cfg(all(not(target_family = "wasm"), any(remote, test)))]
fn verified_download(name: &str, path: &std::path::Path) -> Result<GridFile, bool> {
    let bytes = read_grid_file(path).ok_or(true)?;
    if !tiff_chunks_within(&bytes) {
        return Err(false);
    }
    read_file(name, bytes).ok_or(false)
}

/// Whether every chunk (tile or strip) of every image of a TIFF lies within its bytes; true for
/// anything that is not a TIFF.
#[cfg(all(not(target_family = "wasm"), any(remote, test)))]
fn tiff_chunks_within(bytes: &Arc<[u8]>) -> bool {
    use tiff::tags::Tag;
    let signature = bytes.get(..4).unwrap_or_default();
    if ![b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"].iter().any(|s| signature == &s[..]) {
        return true;
    }
    let Ok(dec) = tiff::decoder::Decoder::new(GridReader::Bytes(Cursor::new(bytes.clone()))) else { return false };
    let mut dec = dec.with_limits(grid_tiff_limits());
    let len = bytes.len() as u64;
    loop {
        let tags = if dec.get_chunk_type() == tiff::decoder::ChunkType::Tile {
            (Tag::TileOffsets, Tag::TileByteCounts)
        } else {
            (Tag::StripOffsets, Tag::StripByteCounts)
        };
        let values = |dec: &mut TiffDecoder, t: Tag| dec.find_tag(t).ok().flatten().and_then(|v| v.into_u64_vec().ok());
        let (Some(offsets), Some(counts)) = (values(&mut dec, tags.0), values(&mut dec, tags.1)) else { return false };
        if offsets.len() != counts.len() || offsets.iter().zip(&counts).any(|(&o, &c)| o.checked_add(c).is_none_or(|end| end > len)) {
            return false;
        }
        if !dec.more_images() {
            return true;
        }
        if dec.next_image().is_err() {
            return false;
        }
    }
}

/// The grid file of a name, read once.
fn load(name: &str) -> Option<Arc<GridFile>> {
    if name == "null" {
        static NULL: OnceLock<Arc<GridFile>> = OnceLock::new();
        return Some(NULL.get_or_init(|| Arc::new(null_file())).clone());
    }
    // Under `without_grids`, no grid is read nor fetched (an optional one is skipped).
    if without_grids_active() {
        return None;
    }
    let generation = cache_generation();
    let cached = files()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        .filter(|(g, _, _)| *g == generation)
        .map(|(_, file, warnings)| (file.clone(), warnings.clone()));
    if let Some((file, warnings)) = cached {
        for warning in warnings {
            crate::warnings::warn(warning);
        }
        return file;
    }
    let (file, warnings) = crate::warnings::capture(|| load_uncached(name));
    cache_file_result(name, generation, file.clone(), warnings);
    file
}

/// Records that the network did not give a grid, under all its names, unless it has been
/// registered meanwhile under one of them. The registered grids stay locked until the failure
/// is recorded: `register_grid` stores a grid before it clears its failures, so either this
/// sees it or the clearing comes after. (Locks taken in [`hold_for_fork`]'s order.)
#[cfg(remote)]
fn record_fetch_failure(name: &str) {
    let names = linked_names(name);
    let registered = registered().lock().unwrap_or_else(PoisonError::into_inner);
    if !names.iter().any(|n| registered.contains_key(n.as_str())) {
        fetch_failures().lock().unwrap_or_else(PoisonError::into_inner).extend(names);
    }
}

/// Looks up a grid once; [`load`] caches both the result and its diagnostics.
fn load_uncached(name: &str) -> Option<Arc<GridFile>> {
    let bytes = find_local(name);
    if bytes.is_none() {
        for other in other_names(name) {
            if let Some(b) = find_local(&other) {
                return read_file(&other, b).map(Arc::new);
            }
        }
    }
    // Read in place; a grid that cannot be read so (a server without range requests, a failed
    // request) is downloaded instead, unless the CDN does not have it.
    // Only a single file name can be on the CDN. Anything else (a path, a name with directories,
    // a Windows drive prefix) is missing, not a network failure, so the transformation can fall
    // back to another operation. Plain names the CDN cannot serve (non-`.tif` names such as `.gsb`
    // that are not a CDN grid's name before PROJ 7) are recorded as fetch failures without a
    // request. A name before PROJ 7 is fetched by its current name.
    #[cfg(remote)]
    let fetch = bytes.is_none() && network_enabled() && single_file_name(name);
    #[cfg(remote)]
    let remote_name = cdn_name(name).unwrap_or(name);
    #[cfg(remote)]
    if fetch && !download_whole() {
        match open_remote(remote_name) {
            Ok(file) => {
                return Some(Arc::new(file));
            }
            Err(true) => {
                record_fetch_failure(name);
                return None;
            }
            Err(false) => {}
        }
    }
    #[cfg(remote)]
    if bytes.is_none() && fetch {
        // Read as the file fetched (`us_nga_egm96_15.tif` for `egm96_15.gtx`), not as named.
        let got = download(remote_name);
        if matches!(got, Err(true)) {
            record_fetch_failure(name);
        }
        return got.ok().map(Arc::new);
    }
    bytes.and_then(|b| read_file(name, b)).map(Arc::new)
}

/// The grids the network was asked for and did not give (the CDN does not have them, or the
/// request failed).
fn fetch_failures() -> &'static Mutex<HashSet<String>> {
    crate::host::before_lock();
    static F: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(test)]
thread_local! {
    /// Grid names treated as having a failed network fetch on this thread only.
    static TEST_FETCH_FAILURES: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
}

/// Runs `f` with `name` treated as a recorded network fetch failure on the current thread.
#[cfg(test)]
pub(crate) fn with_fetch_failure<R>(name: &str, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<String>);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(name) = self.0.take() {
                TEST_FETCH_FAILURES.with(|set| {
                    set.borrow_mut().remove(&name);
                });
            }
        }
    }
    let inserted = TEST_FETCH_FAILURES.with(|set| set.borrow_mut().insert(name.to_string()));
    let _guard = Guard(inserted.then(|| name.to_string()));
    f()
}

/// Whether a grid was asked for on the network and not obtained: an operation needing it fails
/// without another taking its place, as PROJ's `proj_trans` stops on a network error (with the
/// network on and the grid missing on the CDN, PROJ 9.7.1 and 9.8.1 fail the point).
pub(crate) fn fetch_failed(name: &str) -> bool {
    #[cfg(test)]
    if TEST_FETCH_FAILURES.with(|set| set.borrow().contains(name)) {
        return true;
    }
    fetch_failures().lock().unwrap_or_else(PoisonError::into_inner).contains(name)
}

fn availability() -> &'static Mutex<HashMap<String, (u64, bool)>> {
    crate::host::before_lock();
    static A: OnceLock<Mutex<HashMap<String, (u64, bool)>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Holds the grids' process-wide locks (settings, grids registered in memory, files read, failed
/// fetches, availability, grid sets built, step grid snapshots) across a fork, for
/// [`crate::host::hold_for_fork`]: the forking thread takes them before the process is copied and
/// lets them go after, so that the child never starts with one held by a thread it does not have.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(config().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(registered().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(files().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(fetch_failures().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(availability().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(sets_cache().lock().unwrap_or_else(PoisonError::into_inner)));
    held.push(Box::new(step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner)));
}

thread_local! {
    /// Whether grids count as missing on this thread, while [`without_grids`] runs.
    static WITHOUT_GRIDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread runs as if no grid were installed nor could be fetched (PROJ's default
/// here: no grid directory, the network off), whatever the process's grid settings, while
/// [`without_grids`] runs: no grid, not even an optional one, is read or fetched, and no grid
/// already loaded is used. Other threads are not affected, and the availability, file and
/// grid-set caches (nor the grids an operation keeps) are neither read nor written meanwhile.
pub(crate) fn without_grids_active() -> bool {
    WITHOUT_GRIDS.with(std::cell::Cell::get)
}

/// Runs `f` on this thread as if no grid were installed: see [`without_grids_active`].
pub(crate) fn without_grids<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            WITHOUT_GRIDS.with(|w| w.set(self.0));
        }
    }
    let _restore = Restore(WITHOUT_GRIDS.with(|w| w.replace(true)));
    f()
}

/// Whether a grid can be used: present locally, or (with network access enabled) on the PROJ
/// CDN. This is what makes PROJ consider an operation needing it.
pub(crate) fn available(name: &str) -> bool {
    if name == "null" {
        return true;
    }
    if without_grids_active() {
        return false;
    }
    let generation = cache_generation();
    if let Some((_, a)) = availability().lock().unwrap_or_else(PoisonError::into_inner).get(name).copied().filter(|(g, _)| *g == generation)
    {
        return a;
    }
    let a = present_locally(name) || (network_enabled() && cdn_name(name).is_some());
    if !a {
        // Hold `registered` before `availability` (matching `hold_for_fork`) so a lookup that
        // started before `register_grid` cannot cache `false` after `register_grid` cleared the
        // cache.
        let names = linked_names(name);
        let reg = registered().lock().unwrap_or_else(PoisonError::into_inner);
        if names.iter().any(|n| reg.contains_key(n.as_str())) {
            return true;
        }
        let mut m = availability().lock().unwrap_or_else(PoisonError::into_inner);
        if generation == cache_generation() {
            m.insert(name.to_string(), (generation, false));
        }
        return false;
    }
    {
        let mut m = availability().lock().unwrap_or_else(PoisonError::into_inner);
        if generation == cache_generation() {
            m.insert(name.to_string(), (generation, true));
        }
    }
    true
}

/// Forgets which grids were found, so that the next lookups search again (after the grid
/// directories or network setting change), and the CRS definitions whose transformations were
/// chosen by them.
pub fn reset_grid_cache() {
    CACHE_GENERATION.fetch_add(1, Ordering::SeqCst);
    {
        let mut a = availability().lock().unwrap_or_else(PoisonError::into_inner);
        a.clear();
    }
    {
        let mut f = files().lock().unwrap_or_else(PoisonError::into_inner);
        f.clear();
    }
    fetch_failures().lock().unwrap_or_else(PoisonError::into_inner).clear();
    sets_cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
    step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner).clear();
    crate::def::forget_definitions();
}

/// A grid a coordinate operation interpolates in, with where to get it, as PROJ's
/// `proj_coordoperation_get_grid_used` reports it (see
/// [`crate::Transformer::best_operation_grids_at`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GridUse {
    /// The grid's name on the PROJ CDN (`us_noaa_conus.tif`), also when a definition names it as
    /// before PROJ 7 (`conus`): the name to give [`register_grid`]. A grid named as its producer
    /// names it (`conus.las`), which PROJ does not open by its CDN name, and one PROJ's database
    /// does not know keep the name the definition gives them, which is then the definition's own
    /// text (it may be a path or a URL): check it before using it as a file name.
    pub name: String,
    /// Where to download it, as PROJ's database gives it: for a grid PROJ distributes,
    /// `https://cdn.proj.org/` followed by its name, whatever CDN terrio's own downloads use
    /// (`TERRIO_CDN_ENDPOINT`). `None` for a grid PROJ's database does not know.
    pub url: Option<String>,
    /// Whether `url` gives the grid file itself (not a page or an archive to unpack).
    pub direct_download: bool,
    /// Whether the grid has an open licence.
    pub open_license: bool,
    /// Whether terrio finds it now: registered with [`register_grid`], in a search directory,
    /// or, with the network on, to be fetched from the PROJ CDN: a GeoTIFF (`.tif`) name, also one
    /// PROJ's database does not know (PROJ tries the CDN for it too), or a name before PROJ 7 of a
    /// grid there. `false` once a fetch of it has failed.
    pub available: bool,
    /// Whether the operation runs without it (`@` before its name in the PROJ string).
    pub optional: bool,
}

/// What PROJ's database says of a grid: its name, its names before PROJ 7, its URL (`None` on the
/// CDN under its name), and whether the URL gives the file and the grid has an open licence.
struct Known {
    name: &'static str,
    old: Vec<&'static str>,
    url: Option<&'static str>,
    direct_download: bool,
    open_license: bool,
}

/// The grids of PROJ's database (`data/grids.tsv`, `scripts/gen_grid_catalog.py`), and each by its
/// names: whether the name is one PROJ opens the grid by (its own, or one before PROJ 7) rather
/// than a producer's name it only reports the grid by. A grid's own name wins over another's.
struct Catalog {
    grids: Vec<Known>,
    by_name: HashMap<&'static str, (usize, bool)>,
}

fn catalog() -> &'static Catalog {
    static TABLE: &str = include_str!("../data/grids.tsv");
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut c = Catalog { grids: Vec::new(), by_name: HashMap::new() };
        let mut others = Vec::new();
        for line in TABLE.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let f: Vec<&'static str> = line.split('\t').collect();
            let [name, old, original, url, direct, open] = f[..] else { panic!("data/grids.tsv: not six fields: {line}") };
            let names = |list: &'static str| list.split(',').filter(|a| !a.is_empty()).collect::<Vec<_>>();
            let i = c.grids.len();
            c.by_name.insert(name, (i, true));
            others.extend(names(old).into_iter().map(|n| (n, (i, true))));
            others.extend(names(original).into_iter().map(|n| (n, (i, false))));
            c.grids.push(Known {
                name,
                old: names(old),
                url: (!url.is_empty()).then_some(url),
                direct_download: direct == "1",
                open_license: open == "1",
            });
        }
        for (name, at) in others {
            c.by_name.entry(name).or_insert(at);
        }
        c
    })
}

impl Catalog {
    /// A grid by any of its names.
    fn get(&self, name: &str) -> Option<&Known> {
        self.by_name.get(name).map(|(i, _)| &self.grids[*i])
    }

    /// A grid by a name PROJ opens it by: its own, or one before PROJ 7.
    fn opened_by(&self, name: &str) -> Option<&Known> {
        self.by_name.get(name).filter(|(_, opens)| *opens).map(|(i, _)| &self.grids[*i])
    }
}

/// A grid an operation names, with what PROJ's database says of it and whether it is found.
pub(crate) fn grid_use(name: &str, optional: bool) -> GridUse {
    // A grid whose fetch failed is missing, as for the operation (`Op::network_failed`).
    let available = available(name) && !fetch_failed(name);
    match catalog().get(name) {
        Some(k) => GridUse {
            // A producer's name (`conus.las`) stays: the grid is found by it only under it.
            name: catalog().opened_by(name).map_or(name, |k| k.name).to_string(),
            url: Some(k.url.map_or_else(|| format!("https://cdn.proj.org/{}", k.name), str::to_string)),
            direct_download: k.direct_download,
            open_license: k.open_license,
            available,
            optional,
        },
        None => GridUse { name: name.to_string(), url: None, direct_download: false, open_license: false, available, optional },
    }
}

/// The directories grids are looked up in when no search paths are set
/// ([`set_grid_search_paths`]), in order: those of `TERRIO_GRID_DIR`, `PROJ_DATA` and `PROJ_LIB`,
/// PROJ's user directory (where `projsync` and PROJ's network cache put grids) and terrio's
/// download cache. To look up grids in a directory of one's own first and keep these, give
/// [`set_grid_search_paths`] that directory followed by these: a grid named by a path in a CRS
/// definition stays refused. Empty in WebAssembly, which has no file system.
///
/// ```no_run
/// use terrio_crs::{default_grid_search_paths, set_grid_search_paths};
/// let own = std::path::PathBuf::from("/opt/my-app/grids");
/// set_grid_search_paths(Some(std::iter::once(own).chain(default_grid_search_paths()).collect()));
/// ```
pub fn default_grid_search_paths() -> Vec<std::path::PathBuf> {
    #[cfg(not(target_family = "wasm"))]
    return machine_search_dirs();
    #[cfg(target_family = "wasm")]
    Vec::new()
}

/// The names of a step's `grids=` list, with whether each is optional (`@` prefix).
pub(crate) fn grid_names(spec: &str) -> Vec<(String, bool)> {
    spec.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.strip_prefix('@') {
            Some(n) => (n.to_string(), true),
            None => (s.to_string(), false),
        })
        .collect()
}

/// The deepest nesting of subgrids read: a grid nested deeper (its parent already at this depth,
/// top-level grids being at depth 0) makes the file unusable. Real grids nest a few levels (NTv2
/// files such as Canada's and Australia's, two or three); the bound keeps building and searching
/// the nesting, both recursive, from exhausting the stack or taking quadratic time on a crafted
/// file.
const MAX_SUBGRID_DEPTH: usize = 32;

/// Builds the nesting of a file's grids as PROJ's `insertIntoHierarchy` (and, for NTv2, its
/// parent names) does. Empty, with a warning, for subgrids nested deeper than
/// [`MAX_SUBGRID_DEPTH`].
fn hierarchy(file: &GridFile, keep: impl Fn(&Source, usize) -> Option<Use>) -> Vec<Grid> {
    // Grids in an arena: each with its children's indices and its depth.
    let mut nodes: Vec<(Grid, Vec<usize>)> = Vec::new();
    let mut depth: Vec<usize> = Vec::new();
    let mut top: Vec<usize> = Vec::new();
    let mut named: HashMap<String, usize> = HashMap::new();
    let too_deep = || {
        crate::warnings::warn(format!("grid file is not used: subgrids nested deeper than {MAX_SUBGRID_DEPTH} levels"));
        Vec::new()
    };
    // The node under which a grid of extent `ext` goes: `at` or its deepest descendant, first
    // child first, whose extent holds it.
    fn insert_point(nodes: &[(Grid, Vec<usize>)], mut at: usize, ext: &Extent) -> usize {
        while let Some(&c) = nodes[at].1.iter().find(|&&c| nodes[c].0.ext.contains(ext)) {
            at = c;
        }
        at
    }
    for (i, (ext, src, name, parent)) in file.sources.iter().enumerate() {
        if file.format == Format::Tiff && src.subfile_type != 0 && src.subfile_type != 2 {
            continue;
        }
        let Some(usage) = keep(src, i) else { continue };
        let id = nodes.len();
        nodes.push((Grid { ext: *ext, src: src.clone(), usage, children: Vec::new() }, Vec::new()));
        depth.push(0);
        // Puts the new grid under node `p`, unless that nests it too deep.
        let mut nest = |nodes: &mut Vec<(Grid, Vec<usize>)>, p: usize| {
            depth[id] = depth[p] + 1;
            nodes[p].1.push(id);
            depth[id] <= MAX_SUBGRID_DEPTH
        };
        if file.format == Format::Ntv2 {
            match named.get(parent) {
                Some(&p) => {
                    if !nest(&mut nodes, p) {
                        return too_deep();
                    }
                }
                None => top.push(id),
            }
            if !name.is_empty() {
                named.entry(name.clone()).or_insert(id);
            }
            continue;
        }
        // As in PROJ 9.8.1's GTiffDataset::open / insertIntoHierarchy (src/grids.cpp), explicit
        // parent_grid_name resolves to the first earlier grid with that name, provided it
        // contains `ext`; later duplicate names are not tried. Unparented GeoTIFF subgrids
        // nest by extent containment. NTv2 also resolves duplicate parent names first-wins.
        if !parent.is_empty()
            && let Some(&p) = named.get(parent)
            && nodes[p].0.ext.contains(ext)
        {
            if !nest(&mut nodes, p) {
                return too_deep();
            }
            if !name.is_empty() {
                named.entry(name.clone()).or_insert(id);
            }
            continue;
        }
        if !name.is_empty() {
            named.entry(name.clone()).or_insert(id);
        }
        // By extents.
        let kind = src.meta("TYPE", -1).to_string();
        let parent =
            top.iter().copied().find(|&t| (kind.is_empty() || nodes[t].0.src.meta("TYPE", -1) == kind) && nodes[t].0.ext.contains(ext));
        match parent {
            Some(t) => {
                let p = insert_point(&nodes, t, ext);
                if !nest(&mut nodes, p) {
                    return too_deep();
                }
            }
            None => top.push(id),
        }
    }
    fn build(nodes: &[(Grid, Vec<usize>)], i: usize) -> Grid {
        let mut g = nodes[i].0.clone();
        g.children = nodes[i].1.iter().map(|&c| build(nodes, c)).collect();
        g
    }
    top.iter().map(|&t| build(&nodes, t)).collect()
}

/// Grid sets built, by grid name and use.
type SetsCache = Mutex<HashMap<(String, char), (u64, Arc<GridSet>)>>;

fn sets_cache() -> &'static SetsCache {
    crate::host::before_lock();
    static CACHE: OnceLock<SetsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Shared snapshot of a step's loaded grid sets and (for `Step::GridShift`) matching
/// `GridShiftKinds`, cached together per grid epoch so both refresh in lockstep.
#[derive(Debug)]
pub(crate) struct StepGrids {
    pub(crate) sets: Arc<[Arc<GridSet>]>,
    pub(crate) kinds: Option<GridShiftKinds>,
}

/// Step grid snapshots keyed by load kind (`'h'`, `'v'`, `'g'`, `'k'`) and full `grids=` spec.
type StepGridsCache = Mutex<HashMap<char, HashMap<String, ((u64, u64), Arc<StepGrids>)>>>;

fn step_grids_cache() -> &'static StepGridsCache {
    crate::host::before_lock();
    static CACHE: OnceLock<StepGridsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the cached `(sets, kinds)` snapshot for a step's `grids=` spec, reloading when the grid
/// epoch advances (cache reset or `register_grid`) and bypassing the cache under `without_grids`.
/// Missing required grids (`None`) are never cached so grids registered later are found.
pub(crate) fn step_grids(spec: &str, kind: char, load: fn(&str) -> Option<Vec<Arc<GridSet>>>, with_kinds: bool) -> Option<Arc<StepGrids>> {
    if without_grids_active() {
        let sets: Arc<[Arc<GridSet>]> = Arc::from(load(spec)?);
        let kinds = if with_kinds { gridshift_kinds(&sets) } else { None };
        return Some(Arc::new(StepGrids { sets, kinds }));
    }
    let current = epoch();
    {
        let cache = step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((saved, snap)) = cache.get(&kind).and_then(|by_spec| by_spec.get(spec))
            && *saved == current
        {
            return Some(Arc::clone(snap));
        }
    }
    let sets: Arc<[Arc<GridSet>]> = Arc::from(load(spec)?);
    let kinds = if with_kinds { gridshift_kinds(&sets) } else { None };
    let snap = Arc::new(StepGrids { sets, kinds });
    {
        let mut cache = step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner);
        if epoch() == current {
            cache.entry(kind).or_default().insert(spec.to_string(), (current, Arc::clone(&snap)));
        }
    }
    Some(snap)
}

fn sets<F>(spec: &str, kind: char, build: F) -> Option<Vec<Arc<GridSet>>>
where
    F: Fn(&GridFile) -> Option<Vec<Grid>>,
{
    let cache = sets_cache();
    let mut out = Vec::new();
    for (name, optional) in grid_names(spec) {
        // Under `without_grids`, a grid is missing whatever was loaded before: not read from the
        // cache, nor stored into it.
        if without_grids_active() && name != "null" {
            if optional {
                continue;
            }
            return None;
        }
        let generation = cache_generation();
        if let Some((_, s)) =
            cache.lock().unwrap_or_else(PoisonError::into_inner).get(&(name.clone(), kind)).filter(|(g, _)| *g == generation)
        {
            out.push(s.clone());
            continue;
        }
        match load(&name).and_then(|f| build(&f)).filter(|g| !g.is_empty()) {
            Some(grids) => {
                let s = Arc::new(GridSet { grids });
                let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
                if generation == cache_generation() {
                    cache.insert((name, kind), (generation, s.clone()));
                }
                out.push(s);
            }
            None if optional => {}
            None => return None,
        }
    }
    Some(out)
}

/// The horizontal shift grids of a `grids=` list (PROJ's `pj_hgrid_init`), `None` when a
/// required one is missing.
pub(crate) fn hgrids(spec: &str) -> Option<Vec<Arc<GridSet>>> {
    sets(spec, 'h', |f| {
        if f.format == Format::Null {
            return Some(hierarchy(f, |_, _| Some(Use::Generic)));
        }
        if f.format == Format::Ntv2 {
            return Some(hierarchy(f, |_, _| Some(Use::H { lat: 0, lon: 1, to_rad: SEC_TO_RAD, east: true, ntv2: true })));
        }
        if f.format != Format::Tiff {
            return None;
        }
        // Defaults carry over from one image to the next, as in PROJ.
        let state = std::cell::Cell::new((0usize, 1usize, SEC_TO_RAD, true));
        let ok = std::cell::Cell::new(true);
        let grids = hierarchy(f, |src, ifd| {
            if src.samples < 2 {
                if ifd == 0 {
                    ok.set(false);
                }
                return None;
            }
            let (mut lat, mut lon, mut to_rad, mut east) = state.get();
            let (mut any, mut found_lat, mut found_lon) = (false, false, false);
            for i in 0..src.samples {
                let d = src.meta("DESCRIPTION", i as i32);
                any |= !d.is_empty();
                if d == "latitude_offset" {
                    lat = i;
                    found_lat = true;
                } else if d == "longitude_offset" {
                    lon = i;
                    found_lon = true;
                }
            }
            if any && !found_lat && !found_lon {
                if ifd == 0 {
                    ok.set(false);
                }
                return None;
            }
            if found_lat != found_lon {
                ok.set(false);
                return None;
            }
            if found_lon {
                match src.meta("positive_value", lon as i32) {
                    "west" => east = false,
                    "east" => east = true,
                    "" => {}
                    _ => {
                        ok.set(false);
                        return None;
                    }
                }
            }
            let (ul, uo) = (src.meta("UNITTYPE", lat as i32), src.meta("UNITTYPE", lon as i32));
            if ul != uo {
                ok.set(false);
                return None;
            }
            match ul {
                "arc-second" | "arc-seconds per year" => to_rad = SEC_TO_RAD,
                "radian" => to_rad = 1.0,
                "degree" => to_rad = DEG_TO_RAD,
                "" => {}
                _ => {
                    ok.set(false);
                    return None;
                }
            }
            state.set((lat, lon, to_rad, east));
            Some(Use::H { lat, lon, to_rad, east, ntv2: false })
        });
        ok.get().then_some(grids)
    })
}

/// The vertical shift grids of a `grids=` list (PROJ's `pj_vgrid_init`).
pub(crate) fn vgrids(spec: &str) -> Option<Vec<Arc<GridSet>>> {
    sets(spec, 'v', |f| match f.format {
        Format::Null => Some(hierarchy(f, |_, _| Some(Use::V { sample: 0 }))),
        Format::Gtx => Some(hierarchy(f, |_, _| Some(Use::V { sample: 0 }))),
        Format::Tiff => {
            let ok = std::cell::Cell::new(true);
            let sample = std::cell::Cell::new(0usize);
            let grids = hierarchy(f, |src, ifd| {
                let mut any = false;
                let mut found = false;
                for i in 0..src.samples {
                    let d = src.meta("DESCRIPTION", i as i32);
                    any |= !d.is_empty();
                    if matches!(d, "geoid_undulation" | "vertical_offset" | "hydroid_height" | "ellipsoidal_height_offset") {
                        sample.set(i);
                        found = true;
                    }
                }
                if any && !found {
                    if ifd == 0 {
                        ok.set(false);
                    }
                    return None;
                }
                (sample.get() < src.samples).then_some(Use::V { sample: sample.get() })
            });
            ok.get().then_some(grids)
        }
        Format::Ntv2 => None,
    })
}

/// The generic grids of a `grids=` list (PROJ's `pj_generic_grid_init`).
pub(crate) fn generic_grids(spec: &str) -> Option<Vec<Arc<GridSet>>> {
    sets(spec, 'g', |f| match f.format {
        Format::Tiff | Format::Null => Some(hierarchy(f, |_, _| Some(Use::Generic))),
        _ => None,
    })
}

// ---------------------------------------------------------------------------------------------
// Interpolation, after PROJ's grids.cpp and transformations/*.cpp.

fn find_hgrid(sets: &[Arc<GridSet>], lon: f64, lat: f64) -> Option<(&Grid, &GridSet)> {
    sets.iter().find_map(|s| s.at(lon, lat, true).map(|g| (g, s.as_ref())))
}

/// PROJ's `pj_hgrid_interpolate`: the shift at a point relative to the grid's origin.
fn hgrid_interpolate(t: (f64, f64), g: &Grid) -> Option<(f64, f64)> {
    let ext = &g.ext;
    let (tl, tp) = (t.0 / ext.res_x, t.1 / ext.res_y);
    let mut il = if tl.is_nan() { 0 } else { tl.floor() as i64 };
    let mut ip = if tp.is_nan() { 0 } else { tp.floor() as i64 };
    let (mut fl, mut fp) = (tl - il as f64, tp - ip as f64);
    let (w, h) = (g.width() as i64, g.height() as i64);
    if il < 0 {
        if il == -1 && fl > 1.0 - 10.0 * REL_TOLERANCE {
            il += 1;
            fl = 0.0;
        } else {
            return None;
        }
    } else if il + 1 >= w {
        if il + 1 == w && fl < 10.0 * REL_TOLERANCE {
            il -= 1;
            fl = 1.0;
        } else {
            return None;
        }
    }
    if ip < 0 {
        if ip == -1 && fp > 1.0 - 10.0 * REL_TOLERANCE {
            ip += 1;
            fp = 0.0;
        } else {
            return None;
        }
    } else if ip + 1 >= h {
        if ip + 1 == h && fp < 10.0 * REL_TOLERANCE {
            ip -= 1;
            fp = 1.0;
        } else {
            return None;
        }
    }
    if il < 0 || ip < 0 {
        return None;
    }
    let (x, y) = (il as usize, ip as usize);
    let f00 = g.hshift(x, y)?;
    let f10 = g.hshift(x + 1, y)?;
    let f01 = g.hshift(x, y + 1)?;
    let f11 = g.hshift(x + 1, y + 1)?;
    let mut m10 = fl;
    let mut m11 = m10;
    let mut m01 = 1.0 - fl;
    let mut m00 = m01;
    m11 *= fp;
    m01 *= fp;
    let fp = 1.0 - fp;
    m00 *= fp;
    m10 *= fp;
    let lam = m00 * f00.0 as f64 + m10 * f10.0 as f64 + m01 * f01.0 as f64 + m11 * f11.0 as f64;
    let phi = m00 * f00.1 as f64 + m10 * f10.1 as f64 + m01 * f01.1 as f64 + m11 * f11.1 as f64;
    Some((lam, phi))
}

fn adjlon(mut lon: f64) -> f64 {
    if lon.abs() < std::f64::consts::PI + 1e-12 {
        return lon;
    }
    lon += std::f64::consts::PI;
    lon -= TWO_PI * (lon / TWO_PI).floor();
    lon - std::f64::consts::PI
}

/// Applies horizontal shift grids to a point in radians (PROJ's `pj_hgrid_apply`). `None`
/// outside the grids.
pub(crate) fn hgrid_apply(sets: &[Arc<GridSet>], lon: f64, lat: f64, inverse: bool) -> Option<(f64, f64)> {
    const MAX_ITERATIONS: usize = 10;
    const TOL: f64 = 1e-12;
    let (mut grid, _) = find_hgrid(sets, lon, lat)?;
    if grid.is_null() {
        return Some((lon, lat));
    }
    let normalize = |g: &Grid| {
        let ext = &g.ext;
        let eps = (ext.res_x + ext.res_y) * REL_TOLERANCE;
        let mut l = lon - ext.west;
        if l + eps < 0.0 {
            l += TWO_PI;
        } else if l - eps > ext.east - ext.west {
            l -= TWO_PI;
        }
        (l, lat - ext.south)
    };
    let mut tb = normalize(grid);
    let t = hgrid_interpolate(tb, grid)?;
    if !inverse {
        return Some((lon + t.0, lat + t.1));
    }
    let mut t = (tb.0 - t.0, tb.1 - t.1);
    let mut i = MAX_ITERATIONS;
    let toltol = TOL * TOL;
    let mut del: Option<(f64, f64)>;
    loop {
        del = hgrid_interpolate(t, grid);
        let (dl, dp) = match del {
            Some(d) => d,
            None => {
                // The iteration can leave the grid: try the grid holding the new guess.
                let lp = (t.0 + grid.ext.west, t.1 + grid.ext.south);
                match find_hgrid(sets, lp.0, lp.1) {
                    Some((g, _)) if !std::ptr::eq(g, grid) && !g.is_null() => {
                        grid = g;
                        t = (lp.0 - grid.ext.west, lp.1 - grid.ext.south);
                        tb = normalize(grid);
                        i -= 1;
                        if i == 0 {
                            return None;
                        }
                        continue;
                    }
                    _ => break,
                }
            }
        };
        let dif = (t.0 + dl - tb.0, t.1 + dp - tb.1);
        t = (t.0 - dif.0, t.1 - dif.1);
        i -= 1;
        if i == 0 || dif.0 * dif.0 + dif.1 * dif.1 <= toltol {
            break;
        }
    }
    if i == 0 {
        return None;
    }
    Some((adjlon(t.0 + grid.ext.west), t.1 + grid.ext.south))
}

/// The vertical offset at a point in radians, times `multiplier` (PROJ's `read_vgrid_value`).
pub(crate) fn vgrid_value(sets: &[Arc<GridSet>], lon: f64, lat: f64, multiplier: f64) -> Option<f64> {
    if lon.is_nan() || lat.is_nan() {
        return None;
    }
    let g = sets.iter().find_map(|s| s.at(lon, lat, false))?;
    if g.is_null() {
        return Some(0.0);
    }
    let ext = &g.ext;
    if !ext.geographic {
        return None;
    }
    let Use::V { sample } = g.usage else { return None };
    let (w, h) = (g.width() as f64, g.height() as f64);
    let mut gx = (lon - ext.west) / ext.res_x;
    if lon < ext.west {
        gx = if ext.full_world_longitude() { ((gx + w) % w + w) % w } else { (lon + TWO_PI - ext.west) / ext.res_x };
    } else if lon > ext.east {
        gx = if ext.full_world_longitude() { ((gx + w) % w + w) % w } else { (lon - TWO_PI - ext.west) / ext.res_x };
    }
    let mut gy = (lat - ext.south) / ext.res_y;
    let ix = gx.floor() as i64;
    if ix < 0 || ix >= w as i64 {
        return None;
    }
    let iy = gy.floor() as i64;
    if iy < 0 || iy >= h as i64 {
        return None;
    }
    gx -= ix as f64;
    gy -= iy as f64;
    let mut ix2 = ix + 1;
    if ix2 >= w as i64 {
        ix2 = if ext.full_world_longitude() { 0 } else { w as i64 - 1 };
    }
    let iy2 = (iy + 1).min(h as i64 - 1);
    let val = |x: i64, y: i64| g.src.value(sample, x as usize, y as usize);
    let (a, b, c, d) = (val(ix, iy)?, val(ix2, iy)?, val(ix, iy2)?, val(ix2, iy2)?);
    let nodata = |v: f32| match g.src.format {
        Format::Gtx => v as f64 * multiplier > 1000.0 || (v as f64 * multiplier) < -1000.0 || v == -88.8888f32,
        _ => g.src.is_nodata(v),
    };
    let gxy = gx * gy;
    let weights = [(a, 1.0 - gx - gy + gxy), (b, gx - gxy), (c, gy - gxy), (d, gxy)];
    let valid: Vec<(f32, f64)> = weights.iter().copied().filter(|(v, _)| !nodata(*v)).collect();
    let value = match valid.len() {
        0 => return None,
        4 => weights.iter().map(|(v, wt)| *v as f64 * wt).sum::<f64>(),
        _ => {
            let total: f64 = valid.iter().map(|(_, wt)| wt).sum();
            if total <= 0.0 {
                return None;
            }
            valid.iter().map(|(v, wt)| *v as f64 * wt).sum::<f64>() / total
        }
    };
    Some(value * multiplier)
}

/// The grid of a generic grid list holding a point (PROJ's `pj_find_generic_grid`).
fn find_generic(sets: &[Arc<GridSet>], lon: f64, lat: f64) -> Option<&Grid> {
    sets.iter().find_map(|s| s.at(lon, lat, false))
}

/// The bilinear interpolation of three samples (PROJ's
/// `pj_bilinear_interpolation_three_samples`), for `xyzgridshift` and `deformation`.
/// `names` gives the samples' descriptions, with the default sample of each.
pub(crate) fn bilinear3(sets: &[Arc<GridSet>], lon: f64, lat: f64, names: [&str; 3], unit: &str) -> Option<[f64; 3]> {
    let g = find_generic(sets, lon, lat)?;
    if g.is_null() {
        return Some([0.0; 3]);
    }
    let src = &g.src;
    if src.samples < 3 {
        return None;
    }
    let mut idx = [0usize, 1, 2];
    for i in 0..src.samples {
        let d = src.meta("DESCRIPTION", i as i32);
        for k in 0..3 {
            if d == names[k] {
                idx[k] = i;
            }
        }
    }
    let u = src.meta("UNITTYPE", idx[0] as i32);
    if !u.is_empty() && u != unit {
        return None;
    }
    let ext = &g.ext;
    if !ext.geographic {
        return None;
    }
    let mut gx = (lon - ext.west) / ext.res_x;
    if lon < ext.west {
        gx = (lon + TWO_PI - ext.west) / ext.res_x;
    } else if lon > ext.east {
        gx = (lon - TWO_PI - ext.west) / ext.res_x;
    }
    let gy = (lat - ext.south) / ext.res_y;
    let (ix, iy) = (gx as i64, gy as i64);
    if ix < 0 || iy < 0 {
        return None;
    }
    let ix2 = (ix + 1).min(g.width() as i64 - 1);
    let iy2 = (iy + 1).min(g.height() as i64 - 1);
    let v = |x: i64, y: i64, k: usize| src.value(idx[k], x as usize, y as usize);
    let fl = gx - ix as f64;
    let fp = gy - iy as f64;
    let mut m10 = fl;
    let mut m11 = m10;
    let mut m01 = 1.0 - fl;
    let mut m00 = m01;
    m11 *= fp;
    m01 *= fp;
    let fp = 1.0 - fp;
    m00 *= fp;
    m10 *= fp;
    let mut out = [0.0; 3];
    for (k, o) in out.iter_mut().enumerate() {
        *o = m00 * v(ix, iy, k)? as f64 + m10 * v(ix2, iy, k)? as f64 + m01 * v(ix, iy2, k)? as f64 + m11 * v(ix2, iy2, k)? as f64;
    }
    Some(out)
}

/// What a `gridshift` step's grids hold, from their types (PROJ's `checkGridTypes`).
#[derive(Debug, Clone)]
pub(crate) struct GridShiftKinds {
    main: &'static str,
    aux: Option<&'static str>,
    has_horizontal: bool,
    has_geog3d: bool,
    offset: (f64, f64),
}

/// The kinds of a `gridshift` step's grids, `None` for an unsupported mix.
pub(crate) fn gridshift_kinds(sets: &[Arc<GridSet>]) -> Option<GridShiftKinds> {
    let (mut h, mut g3, mut eh, mut vv, mut gv) = (false, false, false, false, false);
    let mut count = 0;
    let (mut ox, mut oy) = (String::new(), String::new());
    fn walk<'a>(g: &'a Grid, out: &mut Vec<&'a Grid>) {
        out.push(g);
        for c in &g.children {
            walk(c, out);
        }
    }
    for s in sets {
        let mut all = Vec::new();
        for g in &s.grids {
            walk(g, &mut all);
        }
        for g in all {
            if g.is_null() {
                continue;
            }
            count += 1;
            match g.grid_type() {
                "HORIZONTAL_OFFSET" => {
                    h = true;
                    if ox.is_empty() {
                        ox = g.src.meta("constant_offset", 0).to_string();
                    }
                    if oy.is_empty() {
                        oy = g.src.meta("constant_offset", 1).to_string();
                    }
                }
                "GEOGRAPHIC_3D_OFFSET" => g3 = true,
                "ELLIPSOIDAL_HEIGHT_OFFSET" => eh = true,
                "VERTICAL_OFFSET_VERTICAL_TO_VERTICAL" => vv = true,
                "VERTICAL_OFFSET_GEOGRAPHIC_TO_VERTICAL" => gv = true,
                _ => return None,
            }
        }
    }
    let mut offset = (0.0, 0.0);
    if !ox.is_empty() || !oy.is_empty() {
        if count > 1 {
            return None;
        }
        offset = (ox.parse().ok()?, oy.parse().ok()?);
    }
    if (eh as u8 + vv as u8 + gv as u8) > 1 {
        return None;
    }
    let main = if g3 {
        "GEOGRAPHIC_3D_OFFSET"
    } else if !h {
        if eh {
            "ELLIPSOIDAL_HEIGHT_OFFSET"
        } else if gv {
            "VERTICAL_OFFSET_GEOGRAPHIC_TO_VERTICAL"
        } else {
            "VERTICAL_OFFSET_VERTICAL_TO_VERTICAL"
        }
    } else {
        "HORIZONTAL_OFFSET"
    };
    let aux = if h {
        if eh {
            Some("ELLIPSOIDAL_HEIGHT_OFFSET")
        } else if gv {
            Some("VERTICAL_OFFSET_GEOGRAPHIC_TO_VERTICAL")
        } else if vv {
            Some("VERTICAL_OFFSET_VERTICAL_TO_VERTICAL")
        } else {
            None
        }
    } else {
        None
    };
    Some(GridShiftKinds { main, aux, has_horizontal: h, has_geog3d: g3, offset })
}

/// PROJ's `gridshiftData::grid_interpolate`: the (x, y, z) shift at a point, and whether the
/// interpolation was biquadratic.
fn gridshift_interpolate(kind: &str, x: f64, y: f64, g: &Grid, interpolation: Option<&str>, skip_z: bool) -> Option<([f64; 3], bool)> {
    let src = &g.src;
    let projected = !g.ext.geographic;
    let (mut sx, mut sy, mut sz): (i64, i64, i64) = (-1, -1, -1);
    let mut en_offset = false;
    for i in 0..src.samples {
        let d = src.meta("DESCRIPTION", i as i32);
        let unit = src.meta("UNITTYPE", i as i32);
        match d {
            "latitude_offset" if !projected => {
                if !unit.is_empty() && unit != "arc-second" {
                    return None;
                }
                sy = i as i64;
            }
            "longitude_offset" if !projected => {
                if !unit.is_empty() && unit != "arc-second" {
                    return None;
                }
                sx = i as i64;
            }
            "easting_offset" if projected => {
                if !unit.is_empty() && unit != "metre" {
                    return None;
                }
                en_offset = true;
                sx = i as i64;
            }
            "northing_offset" if projected => {
                if !unit.is_empty() && unit != "metre" {
                    return None;
                }
                en_offset = true;
                sy = i as i64;
            }
            "ellipsoidal_height_offset" | "geoid_undulation" | "hydroid_height" | "vertical_offset" => {
                if !unit.is_empty() && unit != "metre" {
                    return None;
                }
                sz = i as i64;
            }
            _ => {}
        }
    }
    if src.samples >= 2 && sy < 0 && sx < 0 && kind == "HORIZONTAL_OFFSET" {
        if projected {
            en_offset = true;
            sx = 0;
            sy = 1;
        } else {
            sx = 1;
            sy = 0;
        }
    }
    if (kind == "HORIZONTAL_OFFSET" || kind == "GEOGRAPHIC_3D_OFFSET") && (sy < 0 || sx < 0) {
        return None;
    }
    if matches!(
        kind,
        "ELLIPSOIDAL_HEIGHT_OFFSET"
            | "VERTICAL_OFFSET_GEOGRAPHIC_TO_VERTICAL"
            | "VERTICAL_OFFSET_VERTICAL_TO_VERTICAL"
            | "GEOGRAPHIC_3D_OFFSET"
    ) && sz < 0
    {
        return None;
    }
    let method = interpolation.map(str::to_string).unwrap_or_else(|| {
        let m = src.meta("interpolation_method", -1);
        if m.is_empty() { "bilinear".into() } else { m.to_string() }
    });
    if method != "bilinear" && method != "biquadratic" {
        return None;
    }
    let bilinear = method == "bilinear" || g.width() < 3 || g.height() < 3;
    let sz = if skip_z { -1 } else { sz };
    let ext = &g.ext;
    let fx = (x - ext.west) / ext.res_x;
    let mut ix = if fx.is_nan() { 0 } else { fx.floor() as i64 };
    let fy = (y - ext.south) / ext.res_y;
    let mut iy = if fy.is_nan() { 0 } else { fy.floor() as i64 };
    let (mut frx, mut fry) = (fx - ix as f64, fy - iy as f64);
    let (w, h) = (g.width() as i64, g.height() as i64);
    if ix < 0 {
        if ix == -1 && frx > 1.0 - 10.0 * REL_TOLERANCE {
            ix += 1;
            frx = 0.0;
        } else {
            return None;
        }
    } else if ix + 1 >= w {
        if ix + 1 == w && frx < 10.0 * REL_TOLERANCE {
            ix -= 1;
            frx = 1.0;
        } else {
            return None;
        }
    }
    if iy < 0 {
        if iy == -1 && fry > 1.0 - 10.0 * REL_TOLERANCE {
            iy += 1;
            fry = 0.0;
        } else {
            return None;
        }
    } else if iy + 1 >= h {
        if iy + 1 == h && fry < 10.0 * REL_TOLERANCE {
            iy -= 1;
            fry = 1.0;
        } else {
            return None;
        }
    }
    // A sample's values on an n x n block from (x0, y0), checking nodata as PROJ's `valuesAt`.
    let read = |s: i64, x0: i64, y0: i64, n: i64| -> Option<Vec<f64>> {
        let mut v = Vec::with_capacity((n * n) as usize);
        for yy in 0..n {
            for xx in 0..n {
                let val = src.value(s as usize, (x0 + xx) as usize, (y0 + yy) as usize)?;
                if src.is_nodata(val) {
                    return None;
                }
                v.push(val as f64);
            }
        }
        Some(v)
    };
    let mut val = [0.0f64; 3];
    if bilinear {
        let mut m10 = frx;
        let mut m11 = m10;
        let mut m01 = 1.0 - frx;
        let mut m00 = m01;
        m11 *= fry;
        m01 *= fry;
        let fry2 = 1.0 - fry;
        m00 *= fry2;
        m10 *= fry2;
        let interp = |v: &[f64]| m00 * v[0] + m10 * v[1] + m01 * v[2] + m11 * v[3];
        if sx >= 0 && sy >= 0 {
            val[0] = interp(&read(sx, ix, iy, 2)?);
            val[1] = interp(&read(sy, ix, iy, 2)?);
        }
        if sz >= 0 {
            val[2] = interp(&read(sz, ix, iy, 2)?);
        }
    } else {
        if (frx <= 0.5 && ix > 0) || ix + 2 == w {
            ix -= 1;
            frx += 1.0;
        }
        if (fry <= 0.5 && iy > 0) || iy + 2 == h {
            iy -= 1;
            fry += 1.0;
        }
        let quad = |t: f64, f0: f64, f1: f64, f2: f64| {
            let df0 = f1 - f0;
            let df1 = f2 - f1;
            let d2f0 = df1 - df0;
            f0 + t * df0 + 0.5 * t * (t - 1.0) * d2f0
        };
        let interp = |v: &[f64]| {
            let rows: Vec<f64> = (0..3).map(|j| quad(frx, v[3 * j], v[3 * j + 1], v[3 * j + 2])).collect();
            quad(fry, rows[0], rows[1], rows[2])
        };
        if sx >= 0 && sy >= 0 {
            val[0] = interp(&read(sx, ix, iy, 3)?);
            val[1] = interp(&read(sy, ix, iy, 3)?);
        }
        if sz >= 0 {
            val[2] = interp(&read(sz, ix, iy, 3)?);
        }
    }
    if sx >= 0 && sy >= 0 && !en_offset {
        val[0] *= SEC_TO_RAD;
        val[1] *= SEC_TO_RAD;
    }
    Some((val, !bilinear))
}

fn normalize_x(g: &Grid, x: f64) -> f64 {
    let ext = &g.ext;
    if ext.geographic {
        let eps = (ext.res_x + ext.res_y) * REL_TOLERANCE;
        if x < ext.west - eps {
            return x + TWO_PI;
        } else if x > ext.east + eps {
            return x - TWO_PI;
        }
    }
    x
}

/// PROJ's `gridshiftData::grid_apply_internal`.
#[allow(clippy::too_many_arguments)]
fn gridshift_apply_internal<'a>(
    sets: &'a [Arc<GridSet>],
    kind: &str,
    vertical_only: bool,
    p: [f64; 3],
    inverse: bool,
    mut g: &'a Grid,
    interpolation: Option<&str>,
    skip_z: bool,
) -> Option<[f64; 3]> {
    let mut nx = normalize_x(g, p[0]);
    let (mut shift, biquadratic) = gridshift_interpolate(kind, nx, p[1], g, interpolation, skip_z)?;
    if !inverse {
        return Some([p[0] + shift[0], p[1] + shift[1], p[2] + shift[2]]);
    }
    if vertical_only {
        return Some([p[0], p[1], p[2] - shift[2]]);
    }
    let mut guess = (nx - shift[0], p[1] - shift[1]);
    if !biquadratic {
        let mut i = 10;
        let toltol = 1e-12 * 1e-12;
        loop {
            match gridshift_interpolate(kind, guess.0, guess.1, g, interpolation, skip_z) {
                Some((s, _)) => {
                    shift = s;
                    let diff = (guess.0 + shift[0] - nx, guess.1 + shift[1] - p[1]);
                    guess = (guess.0 - diff.0, guess.1 - diff.1);
                    i -= 1;
                    if i == 0 || diff.0 * diff.0 + diff.1 * diff.1 <= toltol {
                        break;
                    }
                }
                None => {
                    shift[2] = 0.0;
                    let found = sets.iter().find_map(|s| s.at_type(kind, guess.0, guess.1));
                    match found {
                        Some(ng) if !std::ptr::eq(ng, g) && !ng.is_null() => {
                            g = ng;
                            nx = normalize_x(g, p[0]);
                            i -= 1;
                            if i == 0 {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
        }
        if i == 0 {
            return None;
        }
    }
    let x = if g.ext.geographic { adjlon(guess.0) } else { guess.0 };
    Some([x, guess.1, p[2] - shift[2]])
}

/// Applies a `gridshift` step (PROJ's `gridshiftData::apply` with the constant offsets).
pub(crate) fn gridshift_apply(
    sets: &[Arc<GridSet>],
    kinds: &GridShiftKinds,
    p: [f64; 3],
    inverse: bool,
    interpolation: Option<&str>,
    skip_z: bool,
) -> Option<[f64; 3]> {
    let mut xyz = p;
    if inverse {
        xyz[0] -= kinds.offset.0;
        xyz[1] -= kinds.offset.1;
    }
    let mut kind = kinds.main;
    let mut found_geog3d = false;
    let mut g = sets.iter().find_map(|s| s.at_type(kind, xyz[0], xyz[1]));
    if g.is_none() {
        if kinds.has_geog3d && kinds.has_horizontal {
            kind = "HORIZONTAL_OFFSET";
            g = sets.iter().find_map(|s| s.at_type(kind, xyz[0], xyz[1]));
        }
    } else if kinds.has_geog3d {
        found_geog3d = true;
    }
    let g = g?;
    let mut out = if g.is_null() {
        xyz
    } else {
        gridshift_apply_internal(sets, kind, !(kinds.has_geog3d || kinds.has_horizontal), xyz, inverse, g, interpolation, skip_z)?
    };
    if !found_geog3d && let Some(aux) = kinds.aux {
        let ag = sets.iter().find_map(|s| s.at_type(aux, out[0], out[1]))?;
        if !ag.is_null() {
            out = gridshift_apply_internal(sets, aux, true, out, inverse, ag, interpolation, skip_z)?;
        }
    }
    if !inverse {
        out[0] += kinds.offset.0;
        out[1] += kinds.offset.1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    /// A fetch that failed after its grid was registered is not recorded, so the registered grid
    /// is not reported as failed; another grid's failure still is.
    #[cfg(remote)]
    #[test]
    fn a_fetch_failing_after_its_grid_is_registered_is_not_recorded() {
        let (registered, other) = ("terrio_registered_during_fetch.tif", "terrio_failing_during_fetch.tif");
        super::register_grid(registered, Vec::new());
        super::record_fetch_failure(registered);
        super::record_fetch_failure(other);
        assert!(!super::fetch_failed(registered) && super::fetch_failed(other));
    }

    /// Every row of the grid table is read, each grid by its own name.
    #[test]
    fn every_grid_of_the_table_is_read() {
        let rows = include_str!("../data/grids.tsv").lines().filter(|l| !l.starts_with('#') && !l.is_empty()).count();
        let c = super::catalog();
        assert_eq!(c.grids.len(), rows);
        assert!(c.grids.iter().all(|k| c.opened_by(k.name).is_some_and(|f| f.name == k.name)));
    }

    /// The default search directories end with terrio's download cache.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn default_search_paths_end_with_the_download_cache() {
        if let Some(cache) = super::cache_dir() {
            assert_eq!(super::default_grid_search_paths().last(), Some(&cache));
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn cached_size_refusals_warn_without_reopening_the_grid() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cached-oversized-grid.gtx");
        std::fs::File::create(&path).unwrap().set_len(super::MAX_GRID_BYTES + 1).unwrap();
        let name = path.to_str().unwrap();
        crate::warnings::take();
        crate::warnings::warn("pending caller warning".into());
        assert!(super::load(name).is_none());
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0], "pending caller warning");
        assert!(warnings[1].contains("larger than"));
        std::fs::remove_file(&path).unwrap();
        // The cached diagnosis survives even after the refused file has gone away.
        assert!(super::load(name).is_none());
        assert_eq!(crate::warnings::take(), vec![warnings[1].clone()]);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn cached_path_refusals_warn_each_caller() {
        let name = "refused-test/../cached-refusal.gtx";
        for _ in 0..2 {
            crate::warnings::take();
            assert!(super::load(name).is_none());
            let warnings = crate::warnings::take();
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("ordinary path components"));
        }
    }

    /// Resolution-orientation and empty-dimension safety checks, as in PROJ 9.8.1's
    /// GTiffDataset::nextGrid; this does not claim its complete extent/admission parity.
    #[test]
    fn geotiff_grids_reject_invalid_resolution_and_dimensions() {
        use std::io::Cursor;
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let file = |scale: [f64; 3], invalid: Option<(Tag, u32)>| {
            let mut output = Cursor::new(Vec::new());
            {
                let mut encoder = TiffEncoder::new(&mut output).unwrap();
                let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
                image.encoder().write_tag(Tag::ModelPixelScaleTag, &scale[..]).unwrap();
                image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0f64, 0.0, 0.0, 0.0, 1.0, 0.0][..]).unwrap();
                if let Some((tag, value)) = invalid {
                    image.encoder().write_tag(tag, value).unwrap();
                }
                image.write_data(&[0.0f32; 4]).unwrap();
            }
            super::read_tiff(super::GridReader::Bytes(Cursor::new(output.into_inner().into())))
        };
        assert!(file([1.0, 1.0, 0.0], None).is_some());
        for scale in
            [[-1.0, 1.0, 0.0], [0.0, 1.0, 0.0], [f64::NAN, 1.0, 0.0], [f64::INFINITY, 1.0, 0.0], [1.0, 0.0, 0.0], [1.0, f64::NAN, 0.0]]
        {
            assert!(file(scale, None).is_none(), "{scale:?}");
        }
        assert!(file([1.0, 1.0, 0.0], Some((Tag::ImageWidth, 0))).is_none());
        assert!(file([1.0, 1.0, 0.0], Some((Tag::TileWidth, 0))).is_none());
    }

    /// Every process-wide lock of the grids is one `host::hold_for_fork` takes across a fork (an
    /// embedding library's fork handlers hold them), so that a child never starts with one held
    /// by a thread it does not have.
    #[test]
    #[cfg(all(unix, not(target_family = "wasm")))]
    fn hold_for_fork_takes_every_grid_lock() {
        use crate::host::assert_held_for_fork as held;
        held("settings", |wait| {
            let _g = config().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("registered grids", |wait| {
            let _g = registered().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("files", |wait| {
            let _g = files().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("failed fetches", |wait| {
            let _g = fetch_failures().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("availability", |wait| {
            let _g = availability().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("grid sets", |wait| {
            let _g = sets_cache().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
        held("step grids", |wait| {
            let _g = step_grids_cache().lock().unwrap_or_else(PoisonError::into_inner);
            wait();
        });
    }

    use super::*;

    #[test]
    fn gdal_metadata_items() {
        let m = parse_gdal_metadata(
            r#"<GDALMetadata><Item name="TYPE">HORIZONTAL_OFFSET</Item><Item name="DESCRIPTION" sample="0" role="description">latitude_offset</Item><Item name="UNITTYPE" sample="1" role="unittype">arc-second</Item></GDALMetadata>"#,
        );
        assert_eq!(m.get(&(-1, "TYPE".into())).map(String::as_str), Some("HORIZONTAL_OFFSET"));
        assert_eq!(m.get(&(0, "DESCRIPTION".into())).map(String::as_str), Some("latitude_offset"));
        assert_eq!(m.get(&(1, "UNITTYPE".into())).map(String::as_str), Some("arc-second"));
        assert_eq!(parse_scale_offset(r#"<Item name="x" sample="2" role="scale">0.5</Item>"#, 3), vec![(1.0, 0.0), (1.0, 0.0), (0.5, 0.0)]);
    }

    #[test]
    fn null_grid_shifts_nothing() {
        let sets = hgrids("null").unwrap();
        assert_eq!(hgrid_apply(&sets, 0.1, 0.2, false), Some((0.1, 0.2)));
        assert!(hgrids("@surely_missing_grid.tif").unwrap().is_empty());
        assert!(hgrids("surely_missing_grid.tif").is_none());
    }

    #[test]
    fn malformed_ntv2_and_gtx_headers_do_not_overflow_or_overallocate() {
        // GTX header claiming i32::MAX x i32::MAX cells in 40 bytes.
        let mut gtx = vec![0u8; 40];
        gtx[16..24].copy_from_slice(&1.0f64.to_be_bytes());
        gtx[24..32].copy_from_slice(&1.0f64.to_be_bytes());
        gtx[32..36].copy_from_slice(&i32::MAX.to_be_bytes());
        gtx[36..40].copy_from_slice(&i32::MAX.to_be_bytes());
        assert!(read_gtx(&gtx).is_none());

        // NTv2 header claiming a huge count in 352 bytes.
        let mut ntv2 = vec![0u8; 352];
        ntv2[8] = 11;
        ntv2[40..44].copy_from_slice(&1i32.to_le_bytes());
        ntv2[56..63].copy_from_slice(b"SECONDS");
        let sub = &mut ntv2[176..352];
        sub[..8].copy_from_slice(b"SUB_NAME");
        for (i, val) in [0.0f64, 360000.0, -360000.0, 0.0, 1e-9, 1e-9].into_iter().enumerate() {
            sub[72 + 16 * i..80 + 16 * i].copy_from_slice(&val.to_le_bytes());
        }
        sub[168..172].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(read_ntv2(&ntv2).is_none());
    }

    #[test]
    fn self_parenting_or_cyclic_subgrids_do_not_recurse_infinitely() {
        let src = Arc::new(Source {
            values: Values::Null,
            width: 2,
            height: 2,
            samples: 1,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Tiff,
        });
        let ext = Extent::world();
        let inner = Extent { west: -0.5, south: -0.5, east: 0.5, north: 0.5, res_x: 0.1, res_y: 0.1, geographic: true };
        let dup2 = Extent { west: -0.8, south: -0.8, east: 0.8, north: 0.8, res_x: 0.1, res_y: 0.1, geographic: true };
        let child_of_dup = Extent { west: -0.2, south: -0.2, east: 0.2, north: 0.2, res_x: 0.05, res_y: 0.05, geographic: true };
        let file = GridFile {
            sources: vec![
                (ext, src.clone(), "root".into(), String::new()),
                (inner, src.clone(), "unparented_named_subgrid".into(), String::new()),
                (dup2, src.clone(), "dup".into(), "root".into()),
                (inner, src.clone(), "dup".into(), "root".into()),
                (child_of_dup, src.clone(), "leaf".into(), "dup".into()),
                (ext, src.clone(), "self".into(), "self".into()),
                (ext, src.clone(), "a".into(), "b".into()),
                (ext, src, "b".into(), "a".into()),
            ],
            format: Format::Tiff,
        };
        let grids = hierarchy(&file, |_, _| Some(Use::Generic));
        assert!(!grids.is_empty());
        // Unparented named GeoTIFF subgrid nests under "root" by extent containment.
        assert_eq!(grids[0].children[0].ext.west, inner.west);
        // Duplicate grid_name "dup" resolves to the first "dup" (dup2), not the second.
        let first_dup = grids[0].children.iter().find(|c| (c.ext.west - dup2.west).abs() < 1e-12).unwrap();
        assert_eq!(first_dup.children.len(), 1);
        assert_eq!(first_dup.children[0].ext.west, child_of_dup.west);
    }

    #[test]
    fn vgrid_edge_with_zero_weight_valid_corners_returns_none() {
        let src = Arc::new(Source {
            values: Values::Mem(vec![vec![f32::NAN, f32::NAN, 10.0, 20.0]]),
            width: 2,
            height: 2,
            samples: 1,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Tiff,
        });
        let ext = Extent { west: 0.0, south: 0.0, east: 1.0, north: 1.0, res_x: 1.0, res_y: 1.0, geographic: true };
        let set = Arc::new(GridSet { grids: vec![Grid { ext, src, usage: Use::V { sample: 0 }, children: Vec::new() }] });
        // At lat = 0.0 (south edge), the two southern corners are NaN and the two northern corners have weight 0.
        assert_eq!(vgrid_value(&[set], 0.5, 0.0, 1.0), None);
    }
    #[test]
    fn cdn_names_are_single_ordinary_file_components() {
        assert!(single_file_name("grid.tif"));
        for name in ["", ".", "..", "sub/grid.tif", r"sub\grid.tif", "./grid.tif", "../grid.tif"] {
            assert!(!single_file_name(name), "{name}");
        }
        #[cfg(windows)]
        for name in ["C:grid.tif", r"C:\grid.tif", r"\\host\grid.tif"] {
            assert!(!single_file_name(name), "{name}");
        }
        #[cfg(unix)]
        assert!(single_file_name("C:grid.tif"));
    }

    /// A little-endian TIFF of one `Float32` strip of `width` x `height`, and a private tag
    /// (65000) of `values` `LONG`s, whose pixel data and tag values are not in the file.
    fn tiff_claiming(width: u32, height: u32, values: u32) -> Vec<u8> {
        let entries: [(u16, u16, u32, u32); 11] = [
            (256, 4, 1, width),
            (257, 4, 1, height),
            (258, 3, 1, 32),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
            (273, 4, 1, 8),
            (277, 3, 1, 1),
            (278, 4, 1, height),
            (279, 4, 1, 8),
            (339, 3, 1, 3),
            (65000, 4, values, 8),
        ];
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        b.extend((entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            b.extend(tag.to_le_bytes());
            b.extend(kind.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend(value.to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b
    }

    /// The grid TIFF decoder is bounded: a chunk claiming more than the limit is refused before it
    /// is allocated, as is a tag value larger than its limit, while the chunks of the largest
    /// grids PROJ ships (tiled 256 x 256, at most 3 `Float32` samples) and even a whole image of
    /// the largest as one strip are within the bounds.
    #[test]
    fn grid_tiff_decoding_is_bounded() {
        use std::io::Cursor;
        use tiff::{TiffError, decoder::Decoder, tags::Tag};
        let limits = grid_tiff_limits();
        assert!(limits.decoding_buffer_size >= 8640 * 4321 * 4);
        assert!(limits.decoding_buffer_size >= 256 * 256 * 3 * 4);
        assert!(limits.decoding_buffer_size < usize::MAX && limits.intermediate_buffer_size < usize::MAX);
        // One strip of 65536 x 1100 Float32: 275 MiB.
        let mut dec = Decoder::new(Cursor::new(tiff_claiming(65536, 1100, 1))).unwrap().with_limits(grid_tiff_limits());
        assert!(matches!(dec.read_chunk(0), Err(TiffError::LimitsExceeded)));
        // A tag of 80 million LONGs: a 305 MiB value.
        let mut dec = Decoder::new(Cursor::new(tiff_claiming(1, 1, 80_000_000))).unwrap().with_limits(grid_tiff_limits());
        assert!(matches!(dec.find_tag(Tag::Unknown(65000)), Err(TiffError::LimitsExceeded)));
    }

    /// Grid names in CDN URLs are plain file names of the characters PROJ's grids use: nothing
    /// that would change the URL (`%`, `?`, `#`) or need escaping.
    #[test]
    fn cdn_names_are_plain_ascii_file_names() {
        for name in ["us_nga_egm08_25.tif", "de_lgl_bw_BWTA2017.tif", "au_icsm_GDA94_GDA2020_conformal_and_distortion.tif", "a-b.c_d.tif"] {
            assert!(cdn_file_name(name), "{name}");
        }
        for name in [
            "grid%2e.tif",
            "grid.tif?x=1",
            "grid.tif#frag",
            "a%2F..%2Fb.tif",
            "grid name.tif",
            "gr\u{ef}d.tif",
            "grid+1.tif",
            "",
            "..",
            "a/b.tif",
        ] {
            assert!(!cdn_file_name(name), "{name}");
        }
        for grid in &catalog().grids {
            if grid.name.ends_with(".tif") {
                assert!(cdn_file_name(grid.name), "{}", grid.name);
            }
        }
    }

    /// A download is used only once it is a readable grid of at most `MAX_GRID_BYTES`: an
    /// oversized one is refused as a failed fetch, one that is not a grid as no grid.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn downloads_are_verified_before_use() {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let dir = tempfile::tempdir().unwrap();
        let mut grid = std::io::Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut grid).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
            image.encoder().write_tag(Tag::ModelPixelScaleTag, &[1.0f64, 1.0, 0.0][..]).unwrap();
            image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0f64, 0.0, 0.0, 0.0, 1.0, 0.0][..]).unwrap();
            image.write_data(&[0.0f32; 4]).unwrap();
        }
        let path = dir.path().join("download.part");
        std::fs::write(&path, grid.get_ref()).unwrap();
        assert!(verified_download("grid.tif", &path).is_ok());
        std::fs::write(&path, b"not a grid").unwrap();
        assert!(matches!(verified_download("grid.tif", &path), Err(false)));
        // A grid whose IFD is whole but whose strip lies past the end of the file, as in a
        // download cut short.
        let mut cut = grid.get_ref().clone();
        let ifd = u32::from_le_bytes(cut[4..8].try_into().unwrap()) as usize;
        let entries = u16::from_le_bytes(cut[ifd..ifd + 2].try_into().unwrap()) as usize;
        let strip = (0..entries).map(|i| ifd + 2 + 12 * i).find(|&e| cut[e..e + 2] == 273u16.to_le_bytes()).unwrap();
        assert_eq!(u32::from_le_bytes(cut[strip + 4..strip + 8].try_into().unwrap()), 1);
        let past_end = cut.len() as u32 + 64;
        if cut[strip + 2..strip + 4] == 3u16.to_le_bytes() {
            cut[strip + 2..strip + 4].copy_from_slice(&4u16.to_le_bytes());
        }
        cut[strip + 8..strip + 12].copy_from_slice(&past_end.to_le_bytes());
        std::fs::write(&path, &cut).unwrap();
        assert!(matches!(verified_download("grid.tif", &path), Err(false)));
        std::fs::write(&path, grid.get_ref()).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_len(MAX_GRID_BYTES + 1).unwrap();
        assert!(matches!(verified_download("grid.tif", &path), Err(true)));
    }

    /// Subgrids nested up to `MAX_SUBGRID_DEPTH` levels are kept; one level deeper, by extents,
    /// explicit GeoTIFF parents or NTv2 parent names, the file is refused with a warning instead
    /// of building an unbounded nesting.
    #[test]
    fn subgrid_nesting_depth_is_bounded() {
        let src = Arc::new(Source {
            values: Values::Null,
            width: 2,
            height: 2,
            samples: 1,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Tiff,
        });
        let nested = |levels: usize, format: Format, parents: bool| {
            let sources = (0..=levels)
                .map(|i| {
                    let half = 1.0 / (i + 1) as f64;
                    let ext = Extent { west: -half, south: -half, east: half, north: half, res_x: 0.01, res_y: 0.01, geographic: true };
                    let parent = if parents && i > 0 { format!("g{}", i - 1) } else { String::new() };
                    (ext, src.clone(), format!("g{i}"), parent)
                })
                .collect();
            GridFile { sources, format }
        };
        let levels = |grids: &[Grid]| {
            let mut n = 0;
            let mut g = grids.first();
            while let Some(grid) = g {
                g = grid.children.first();
                n += 1;
            }
            n
        };
        for (format, parents) in [(Format::Tiff, false), (Format::Tiff, true), (Format::Ntv2, true)] {
            let grids = hierarchy(&nested(MAX_SUBGRID_DEPTH, format, parents), |_, _| Some(Use::Generic));
            assert_eq!(levels(&grids), MAX_SUBGRID_DEPTH + 1, "{parents}");
            let (grids, warnings) =
                crate::warnings::capture(|| hierarchy(&nested(MAX_SUBGRID_DEPTH + 1, format, parents), |_, _| Some(Use::Generic)));
            assert!(grids.is_empty(), "{parents}");
            assert!(warnings.iter().any(|w| w.contains("nested deeper")), "{warnings:?}");
        }
    }

    #[test]
    fn null_grid_is_obtainable_without_a_file() {
        assert!(obtainable("null"));
    }

    #[test]
    fn gdal_metadata_skips_nameless_items_before_named_items() {
        let m = parse_gdal_metadata(
            r#"<GDALMetadata><Item sample="0" role="scale">0.5</Item><Item name="TYPE">HORIZONTAL_OFFSET</Item><Item name="DESCRIPTION" sample="0" role="description">latitude_offset</Item></GDALMetadata>"#,
        );
        assert_eq!(m.get(&(-1, "TYPE".into())).map(String::as_str), Some("HORIZONTAL_OFFSET"));
        assert_eq!(m.get(&(0, "DESCRIPTION".into())).map(String::as_str), Some("latitude_offset"));
    }

    #[test]
    fn geotiff_grids_reject_excessive_samples_per_pixel() {
        use std::io::Cursor;
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        use tiff::tags::Tag;
        let mut output = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut output).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
            image.encoder().write_tag(Tag::ModelPixelScaleTag, &[1.0f64, 1.0, 0.0][..]).unwrap();
            image.encoder().write_tag(Tag::ModelTiepointTag, &[0.0f64, 0.0, 0.0, 0.0, 1.0, 0.0][..]).unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::Unknown(42112),
                    r#"<GDALMetadata><Item name="TYPE">VERTICAL_OFFSET</Item><Item sample="0" role="scale">0.5</Item><Item sample="0" role="offset">10.0</Item></GDALMetadata>"#,
                )
                .unwrap();
            image.write_data(&[4.0f32; 4]).unwrap();
        }
        let valid_bytes = output.into_inner();
        let valid = read_tiff(GridReader::Bytes(Cursor::new(valid_bytes.clone().into()))).unwrap();
        let src = &valid.sources[0].1;
        assert_eq!(src.meta("TYPE", -1), "VERTICAL_OFFSET");
        assert_eq!(src.value(0, 0, 0), Some(12.0));

        // Patch SamplesPerPixel (tag 277) in the IFD to 65 (above MAX_GRID_SAMPLES).
        let mut huge_samples = valid_bytes;
        let ifd = u32::from_le_bytes(huge_samples[4..8].try_into().unwrap()) as usize;
        let entries = u16::from_le_bytes(huge_samples[ifd..ifd + 2].try_into().unwrap()) as usize;
        let spp = (0..entries).map(|i| ifd + 2 + 12 * i).find(|&e| huge_samples[e..e + 2] == 277u16.to_le_bytes()).unwrap();
        huge_samples[spp + 8..spp + 10].copy_from_slice(&65u16.to_le_bytes());
        assert!(read_tiff(GridReader::Bytes(Cursor::new(huge_samples.into()))).is_none());
    }

    #[test]
    fn tiff_source_value_rejects_overflowing_chunk_and_sample_indices() {
        use std::io::Cursor;
        use tiff::decoder::Decoder;
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            let image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
            image.write_data(&[1.0f32; 4]).unwrap();
        }
        let dec = Decoder::new(GridReader::Bytes(Cursor::new(bytes.into_inner().into()))).unwrap();
        let file = Arc::new(TiffFile {
            decoder: Mutex::new((dec, 0)),
            #[cfg(remote)]
            remote_name: None,
        });

        let make_cache = |w: usize| {
            let lock = OnceLock::new();
            let _ = lock.set((w, vec![42.0]));
            vec![lock]
        };

        // Planar index overflow: sample * blocks + by * blocks_per_row wraps or panics without checked arithmetic.
        let planar_overflow = Source {
            values: Values::Tiff(TiffImage {
                file: file.clone(),
                ifd: 0,
                block_w: 1,
                block_h: 1,
                blocks_per_row: 1,
                blocks: usize::MAX,
                planar: true,
                bottom_up: true,
                cache: make_cache(1),
            }),
            width: 2,
            height: 2,
            samples: 2,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Tiff,
        };
        assert_eq!(planar_overflow.value(1, 0, 1), None);

        // Interleaved sample offset overflow: off * samples + sample wraps or panics without checked arithmetic.
        let sample_overflow = Source {
            values: Values::Tiff(TiffImage {
                file: file.clone(),
                ifd: 0,
                block_w: 2,
                block_h: 2,
                blocks_per_row: 1,
                blocks: 1,
                planar: false,
                bottom_up: true,
                cache: make_cache(2),
            }),
            width: 2,
            height: 2,
            samples: usize::MAX,
            meta: HashMap::new(),
            nodata: None,
            scale_offset: Vec::new(),
            first: None,
            subfile_type: 0,
            format: Format::Tiff,
        };
        assert_eq!(sample_overflow.value(1, 1, 0), None);

        // On 64-bit targets, a chunk index of 2^32 would truncate to 0 with `as u32` and read cache[0].
        #[cfg(target_pointer_width = "64")]
        {
            let truncating = Source {
                values: Values::Tiff(TiffImage {
                    file,
                    ifd: 0,
                    block_w: 1,
                    block_h: 1,
                    blocks_per_row: (u32::MAX as usize) + 1,
                    blocks: 1,
                    planar: false,
                    bottom_up: true,
                    cache: make_cache(1),
                }),
                width: 2,
                height: 2,
                samples: 1,
                meta: HashMap::new(),
                nodata: None,
                scale_offset: Vec::new(),
                first: None,
                subfile_type: 0,
                format: Format::Tiff,
            };
            assert_eq!(truncating.value(0, 0, 1), None);
        }
    }

    #[test]
    fn late_negative_cache_writes_do_not_hide_a_registered_grid() {
        struct Cleanup(&'static str);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                // Remove the synthetic test key even if an assertion panics.
                registered().lock().unwrap_or_else(PoisonError::into_inner).remove(self.0);
                files().lock().unwrap_or_else(PoisonError::into_inner).remove(self.0);
                availability().lock().unwrap_or_else(PoisonError::into_inner).remove(self.0);
            }
        }
        let name = "terrio_test_late_cache_race_grid.gtx";
        let _cleanup = Cleanup(name);
        let generation = cache_generation();
        // Simulate a grid being registered after another lookup captured `generation`.
        register_grid(name, Vec::new());
        // A late `None` file result from before registration must not poison `files()`.
        cache_file_result(name, generation, None, Vec::new());
        assert!(!files().lock().unwrap_or_else(PoisonError::into_inner).contains_key(name));
        // Availability must report true once registered and never cache false.
        assert!(available(name));
    }
}
