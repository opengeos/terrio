// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/gpkg/gdalgeopackagerasterband.cpp
//     ogr/ogrsf_frmts/gpkg/ogrgeopackagedatasource.cpp
// No code is translated from these sources.

//! GeoPackage rasters: tile pyramids (PNG, JPEG or WebP tiles) and 2D gridded coverages (16-bit
//! PNG or 32-bit float TIFF tiles), read at full resolution (the highest zoom level), over the
//! extent in `gpkg_contents`, as GDAL reads them; and written as GDAL writes them. Opened by
//! window ([`crate::LazyRaster`]), a tile pyramid decodes only the tiles a window covers, and its
//! lower zoom levels that have tiles are its overviews, as in GDAL; a coverage is read whole. A
//! tile pyramid at a URL is read the same way, its pages fetched by range requests.
//!
//! Files holding vector layers and rasters open as their vector layers; their raster tables are
//! subdatasets, named as GDAL names them (`GPKG:file.gpkg:table`).

use super::common::xml_escape;
use super::sqlite::{Db, Table, Value};
use super::vector::gpkg_read::Tables;
use super::{common, nodata};
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::raster::RasterData;
use crate::raster::{CrsInfo, DataType};
use crate::{Error, RasterDataset, Result};
use std::path::Path;

fn bad(path: &Path, msg: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("{}: {msg}", path.display()))
}

fn f(t: &Table, row: &[Value], col: &str) -> Option<f64> {
    t.get(row, col).and_then(Value::as_f64)
}

fn i(t: &Table, row: &[Value], col: &str) -> Option<i64> {
    t.get(row, col).and_then(Value::as_i64)
}

/// What reading a tile pyramid asks of a database: its tables, the index of its tiles' keys and
/// its rows by rowid. The database is in memory or a mapped file ([`Db`]), or at a URL, its pages
/// fetched as they are read.
pub(crate) trait TileDb: Tables {
    /// The root page and `CREATE TABLE` statement of a rowid table.
    fn table_root(&self, name: &str) -> Result<(u32, String)>;
    /// The records of an index b-tree that start with `prefix`, in order, until `visit` returns
    /// `false`.
    fn index_prefix(&self, root: u32, prefix: &[Value], visit: &mut dyn FnMut(Vec<Value>) -> bool) -> Result<()>;
    /// The rowid and `columns` of each row of a table b-tree, in rowid order.
    fn scan_columns(&self, root: u32, columns: &[usize], f: &mut dyn FnMut(i64, Vec<Value>)) -> Result<()>;
    /// Whether the pages are fetched as they are read (over the network).
    fn paged(&self) -> bool {
        false
    }
}

impl TileDb for Db {
    fn table_root(&self, name: &str) -> Result<(u32, String)> {
        Db::table_root(self, name)
    }
    fn index_prefix(&self, root: u32, prefix: &[Value], visit: &mut dyn FnMut(Vec<Value>) -> bool) -> Result<()> {
        Db::index_prefix(self, root, prefix, visit)
    }
    fn scan_columns(&self, root: u32, columns: &[usize], f: &mut dyn FnMut(i64, Vec<Value>)) -> Result<()> {
        Db::scan_columns(self, root, columns, f)
    }
}

/// A tile table of a database at a URL is found by its index: listing its keys would read the
/// tiles' bytes with them.
#[cfg(remote)]
impl TileDb for crate::stream::sqlite::FileDb {
    fn table_root(&self, name: &str) -> Result<(u32, String)> {
        crate::stream::sqlite::FileDb::table_root(self, name)
    }
    fn index_prefix(&self, root: u32, prefix: &[Value], visit: &mut dyn FnMut(Vec<Value>) -> bool) -> Result<()> {
        crate::stream::sqlite::FileDb::index_prefix(self, root, prefix, visit)
    }
    fn paged(&self) -> bool {
        true
    }
    fn scan_columns(&self, _: u32, _: &[usize], _: &mut dyn FnMut(i64, Vec<Value>)) -> Result<()> {
        Err(Error::Unsupported("a tile table without an index of its keys, read by range requests".into()))
    }
}

/// A decoded tile: `(width, height, bands, samples)`, pixel-interleaved, as f64.
type Tile = (usize, usize, usize, Vec<f64>);

/// Header-derived storage and the buffers used to decode/convert a tile (GDAL 3.13.3 reference).
struct TileLayout {
    width: usize,
    height: usize,
    bands: usize,
    values: Option<usize>,
    peak: Option<usize>,
}

impl TileLayout {
    fn new(width: usize, height: usize, bands: usize, raw: Option<usize>, extra: Option<usize>) -> Self {
        let values = buffer_bytes(&[width, height, bands], 8);
        let peak = values.zip(raw).zip(extra).and_then(|((values, raw), extra)| values.checked_add(raw)?.checked_add(extra));
        Self { width, height, bands, values, peak }
    }
}

fn buffer_bytes(dimensions: &[usize], sample_bytes: usize) -> Option<usize> {
    dimensions.iter().try_fold(sample_bytes, |n, &d| n.checked_mul(d)).filter(|&n| n <= isize::MAX as usize)
}

fn check_working_set(bytes: Option<usize>) -> Result<()> {
    fallible::check_usable(bytes, || "a GeoPackage raster working set is too large to allocate".into())
        .map(|_| ())
        .map_err(Error::ResourceLimit)
}

fn tile_values(len: usize, values: impl IntoIterator<Item = f64>) -> Result<Vec<f64>> {
    let mut out = Vec::new();
    fallible::reserve(&mut out, len, "GeoPackage tile samples")?;
    out.extend(values);
    Ok(out)
}

/// Decodes a PNG, JPEG, WebP or TIFF tile.
fn decode_tile(b: &[u8], mut check: impl FnMut(TileLayout) -> Result<()>) -> Result<Tile> {
    #[cfg(test)]
    tests::DECODED.with(|n| n.set(n.get() + 1));
    let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("GeoPackage tile: {e}"));
    if b.starts_with(b"\x89PNG") {
        let mut reader = png::Decoder::new(std::io::Cursor::new(b)).read_info().map_err(|e| err(&e))?;
        let header = reader.info();
        let (w, h) = (header.width as usize, header.height as usize);
        let indexed = header.color_type == png::ColorType::Indexed;
        let bands = if indexed { 4 } else { header.color_type.samples() };
        let indices = if indexed { buffer_bytes(&[w, h], 8) } else { Some(0) };
        check(TileLayout::new(w, h, bands, reader.output_buffer_size(), indices))?;
        let mut buf = fallible::filled(reader.output_buffer_size().ok_or_else(|| err(&"too large"))?, 0u8, "a GeoPackage PNG tile")?;
        let info = reader.next_frame(&mut buf).map_err(|e| err(&e))?;
        let bands = info.color_type.samples();
        let (w, h) = (info.width as usize, info.height as usize);
        let values: Vec<f64> = match info.bit_depth {
            png::BitDepth::Sixteen => {
                tile_values(w * h * bands, buf[..w * h * bands * 2].chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as f64))?
            }
            png::BitDepth::Eight => tile_values(w * h * bands, buf[..w * h * bands].iter().map(|v| *v as f64))?,
            d => return Err(err(&format!("{d:?} PNG tiles are not supported"))),
        };
        // Palette tiles are expanded to RGB(A).
        if info.color_type == png::ColorType::Indexed {
            let palette = reader.info().palette.as_deref().unwrap_or_default();
            let trns = reader.info().trns.as_deref().unwrap_or_default();
            let rgba = tile_values(
                w * h * 4,
                values.iter().flat_map(|&ix| {
                    let k = ix as usize;
                    let c = |j: usize| *palette.get(3 * k + j).unwrap_or(&0) as f64;
                    [c(0), c(1), c(2), *trns.get(k).unwrap_or(&255) as f64]
                }),
            )?;
            return Ok((w, h, 4, rgba));
        }
        return Ok((w, h, bands, values));
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut header = jpeg_decoder::Decoder::new(std::io::Cursor::new(b));
        let shape = match header.read_info().ok().and_then(|_| header.info()) {
            Some(info) => (info.width as usize, info.height as usize, info.pixel_format.pixel_bytes()),
            // The native decoder also supports raw two-component baseline frames.
            None => crate::jpeg::frame_dimensions(b).map_err(|e| err(&e))?,
        };
        let (w, h, bands) = shape;
        check(TileLayout::new(w, h, bands, buffer_bytes(&[w, h, bands], 1), Some(0)))?;
        let img = crate::jpeg::decode_file(b)
            .map_err(|e| if crate::jpeg::is_resource_refusal(&e) { Error::ResourceLimit(e.to_string()) } else { err(&e) })?;
        return Ok((img.width, img.height, img.components, tile_values(img.data.len(), img.data.into_iter().map(f64::from))?));
    }
    if b.starts_with(b"II*\0") || b.starts_with(b"MM\0*") {
        use tiff::decoder::{Decoder, DecodingResult, DecodingSampleType};
        let mut d = Decoder::new(std::io::Cursor::new(b)).map_err(|e| err(&e))?;
        let (w, h) = d.dimensions().map_err(|e| err(&e))?;
        let layout = d.image_buffer_layout().map_err(|e| err(&e))?;
        let bytes = match layout.sample_type {
            Some(DecodingSampleType::U8) => 1,
            Some(DecodingSampleType::U16 | DecodingSampleType::I16) => 2,
            Some(DecodingSampleType::U32 | DecodingSampleType::I32 | DecodingSampleType::F32) => 4,
            Some(DecodingSampleType::F64) => 8,
            _ => return Err(err(&"unsupported TIFF tile type")),
        };
        // read_image and image_buffer_layout both read only the first plane of planar TIFFs.
        // Preserve that decoder's existing sample count rather than inventing extra bands.
        let pixels = fallible::len(&[w as usize, h as usize], "a GeoPackage TIFF tile")?;
        let bands = layout.len.div_ceil(bytes) / pixels.max(1);
        // Float64 decoding already owns the output vector; other sample types need a conversion buffer.
        let raw = if matches!(layout.sample_type, Some(DecodingSampleType::F64)) { 0 } else { layout.len };
        check(TileLayout::new(w as usize, h as usize, bands, Some(raw), Some(0)))?;
        let values: Vec<f64> = match d.read_image().map_err(|e| err(&e))? {
            DecodingResult::F32(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            DecodingResult::F64(v) => v,
            DecodingResult::U8(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            DecodingResult::U16(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            DecodingResult::I16(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            DecodingResult::I32(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            DecodingResult::U32(v) => tile_values(v.len(), v.into_iter().map(f64::from))?,
            _ => return Err(err(&"unsupported TIFF tile type")),
        };
        let bands = values.len() / (w as usize * h as usize).max(1);
        return Ok((w as usize, h as usize, bands, values));
    }
    #[cfg(not(feature = "webp"))]
    if b.len() > 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        return Err(Error::disabled("webp"));
    }
    #[cfg(feature = "webp")]
    if b.len() > 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        let mut d = image_webp::WebPDecoder::new(std::io::Cursor::new(b)).map_err(|e| err(&e))?;
        let (w, h) = d.dimensions();
        super::webp::validate_frames(b, w, h)?;
        let bands = if d.has_alpha() { 4 } else { 3 };
        let size = d.output_buffer_size().ok_or_else(|| err(&"too large"))?;
        check(TileLayout::new(w as usize, h as usize, bands, Some(size), Some(0)))?;
        let mut buf = fallible::filled(size, 0u8, "a GeoPackage WebP tile")?;
        d.read_image(&mut buf).map_err(|e| err(&e))?;
        return Ok((w as usize, h as usize, bands, tile_values(buf.len(), buf.into_iter().map(f64::from))?));
    }
    Err(err(&"unsupported tile format (PNG, JPEG, WebP and TIFF are supported)"))
}

/// Maps a tile's samples (gray, gray and alpha, RGB or RGBA) to `n` bands, as GDAL does: gray
/// and RGB values for the first bands, alpha (opaque when the tile has none) for the last of 2
/// or 4.
fn select_bands(bands: usize, values: Vec<f64>, n: usize) -> Result<Vec<f64>> {
    if bands == n {
        return Ok(values);
    }
    let mut out = Vec::new();
    fallible::reserve(&mut out, fallible::len(&[values.len() / bands.max(1), n], "GeoPackage tile bands")?, "GeoPackage tile bands")?;
    for px in values.chunks(bands.max(1)) {
        let rgba = match px.len() {
            1 => [px[0], px[0], px[0], 255.0],
            2 => [px[0], px[0], px[0], px[1]],
            3 => [px[0], px[1], px[2], 255.0],
            _ => [px[0], px[1], px[2], px[3]],
        };
        match n {
            1 => out.push(rgba[0]),
            2 => out.extend([rgba[0], rgba[3]]),
            3 => out.extend(&rgba[..3]),
            _ => out.extend(rgba),
        }
    }
    Ok(out)
}

/// Reads the first raster table of a GeoPackage.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let db = super::sqlite_edit::open_consistent(path)?;
    // The caller applies the `.aux.xml` beside `path` to the dataset; its nodata fills too.
    read_matrix(&db, Matrix::open(&db, None, path)?, path.to_str())
}

/// Reads a raster table of a GeoPackage held in memory (the first when `table` is `None`); the
/// pixels no tile covers hold the nodata value of the `.aux.xml` beside `pam` when the GeoPackage
/// records none (the caller applies that sidecar to the dataset).
pub(crate) fn read_bytes(bytes: Vec<u8>, table: Option<&str>, pam: Option<&str>) -> Result<RasterDataset> {
    let db = Db::new(bytes)?;
    read_matrix(&db, Matrix::open(&db, table, Path::new("GeoPackage"))?, pam)
}

/// Opens a GeoPackage: its vector layers when it has some, otherwise its first raster.
pub(crate) fn open(path: &str, options: &crate::VectorOpenOptions) -> Result<crate::Dataset> {
    crate::crs::prefetch();
    open_bytes(super::sqlite_edit::read_consistent(Path::new(path))?, path, options)
}

/// Opens a GeoPackage held in memory, `name` being its file name. Of its vector layers, those
/// `options` names, each with the features its spatial filter keeps, then the range of them
/// `skip_features` and `max_features` ask for.
pub(crate) fn open_bytes(bytes: Vec<u8>, name: &str, options: &crate::VectorOpenOptions) -> Result<crate::Dataset> {
    use crate::drivers::vector::gpkg_read;
    let db = Db::new(bytes)?;
    let (layers, rasters) = gpkg_read::contents(&db)?;
    if layers.is_empty() && !rasters.is_empty() {
        let mut ds = read_matrix(&db, Matrix::open(&db, None, Path::new(name))?, Some(name))?;
        nodata::apply_pam(name, &mut ds);
        return Ok(crate::Dataset::Raster(ds));
    }
    let read = gpkg_read::read_db_named(&db, options, Some(name))?;
    Ok(crate::Dataset::Vector(crate::dataset::finish_vector(read, name, crate::formats::VectorDriver::GPKG)))
}

/// The raster tables of a GeoPackage, as GDAL's subdatasets: `(name, description)`, the name
/// being `GPKG:<path>:<table>`.
pub(crate) fn subdatasets(path: &str) -> Vec<(String, String)> {
    let Ok(db) = super::sqlite_edit::read_consistent(Path::new(path)).and_then(Db::new) else { return Vec::new() };
    let Ok((_, rasters)) = crate::drivers::vector::gpkg_read::contents(&db) else { return Vec::new() };
    named_tables(path, rasters)
}

/// Splits a GDAL GeoPackage subdataset name, `GPKG:<path>:<table>`.
pub(crate) fn parse_subdataset(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("GPKG:").or_else(|| name.strip_prefix("gpkg:"))?;
    let (file, table) = rest.rsplit_once(':')?;
    (!file.is_empty() && !table.is_empty()).then(|| (file.to_string(), table.to_string()))
}

/// A zoom level of a tile matrix as a raster over the dataset's extent: its tiles' size, its
/// pixel size, the raster's size and its offset in the tile matrix's pixel grid, as GDAL 3.13.3
/// sizes a level (`GDALGeoPackageDataset::InitRaster`).
#[derive(Debug, Clone, Copy)]
struct ZoomLevel {
    zoom: i64,
    tw: usize,
    th: usize,
    rx: f64,
    ry: f64,
    cols: usize,
    rows: usize,
    xoff: i64,
    yoff: i64,
}

impl ZoomLevel {
    /// The level of a `gpkg_tile_matrix` row, over `extent` (`[min_x, min_y, max_x, max_y]`) of a
    /// tile matrix set whose top left corner is `origin`.
    fn new(tm: &Table, row: &[Value], extent: [f64; 4], origin: (f64, f64), path: &Path) -> Result<Self> {
        let zoom = i(tm, row, "zoom_level").unwrap_or(0);
        let tw = usize::try_from(i(tm, row, "tile_width").unwrap_or(256))
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| bad(path, "invalid tile width"))?;
        let th = usize::try_from(i(tm, row, "tile_height").unwrap_or(256))
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| bad(path, "invalid tile height"))?;
        let (rx, ry) = (f(tm, row, "pixel_x_size").ok_or_else(|| bad(path, "no pixel size"))?, f(tm, row, "pixel_y_size").unwrap_or(0.0));
        let [minx, miny, maxx, maxy] = extent;
        Ok(Self {
            zoom,
            tw,
            th,
            rx,
            ry,
            cols: ((maxx - minx) / rx + 0.5) as usize,
            rows: ((maxy - miny) / ry + 0.5) as usize,
            // The dataset's offset in the tile matrix's pixel grid.
            xoff: ((minx - origin.0) / rx + 0.5).floor() as i64,
            yoff: ((origin.1 - maxy) / ry + 0.5).floor() as i64,
        })
    }
}

/// A raster table: its tile matrix set and what reading it needs.
struct Matrix {
    name: String,
    gridded: bool,
    srs_id: Option<i64>,
    /// `[min_x, min_y, max_x, max_y]`, from `gpkg_contents` (or the tile matrix set).
    extent: [f64; 4],
    /// The full resolution (the highest zoom level), then the lower zoom levels, highest first.
    levels: Vec<ZoomLevel>,
    /// A coverage's `(scale, offset, nodata, type)`.
    coverage: (f64, f64, Option<f64>, DataType),
    /// The bands of a tile pyramid; `None` for a coverage, whose bands come from its tiles.
    band_count: Option<usize>,
    tile_nodata: Option<f64>,
    data_type: DataType,
}

impl Matrix {
    /// Reads a raster table's metadata (the first raster table's when `table` is `None`).
    fn open(db: &impl Tables, table: Option<&str>, path: &Path) -> Result<Self> {
        let contents = db.table("gpkg_contents")?;
        let row = contents
            .rows
            .iter()
            .find(|r| {
                matches!(contents.get(r, "data_type").and_then(Value::as_str), Some("tiles" | "2d-gridded-coverage"))
                    && table
                        .is_none_or(|t| contents.get(r, "table_name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(t)))
            })
            .ok_or_else(|| match table {
                Some(t) => bad(path, format!("no raster table '{t}'")),
                None => bad(path, "no raster tables"),
            })?;
        let name = contents.get(row, "table_name").and_then(Value::as_str).unwrap_or_default().to_string();
        let gridded = contents.get(row, "data_type").and_then(Value::as_str) == Some("2d-gridded-coverage");
        let tms = db.table("gpkg_tile_matrix_set")?;
        let tms_row = tms
            .rows
            .iter()
            .find(|r| tms.get(r, "table_name").and_then(Value::as_str) == Some(&name))
            .ok_or_else(|| bad(path, "no tile matrix set"))?;
        let (tminx, tmaxy) = (f(&tms, tms_row, "min_x").unwrap_or(0.0), f(&tms, tms_row, "max_y").unwrap_or(0.0));
        let srs_id = i(&tms, tms_row, "srs_id").or_else(|| i(&contents, row, "srs_id"));
        let extent = [
            f(&contents, row, "min_x").unwrap_or(tminx),
            f(&contents, row, "min_y").unwrap_or(f(&tms, tms_row, "min_y").unwrap_or(0.0)),
            f(&contents, row, "max_x").unwrap_or(f(&tms, tms_row, "max_x").unwrap_or(0.0)),
            f(&contents, row, "max_y").unwrap_or(tmaxy),
        ];

        // The full-resolution tile matrix, then the lower ones that GDAL can read.
        let tm = db.table("gpkg_tile_matrix")?;
        let mut rows: Vec<&Vec<Value>> =
            tm.rows.iter().filter(|r| tm.get(r, "table_name").and_then(Value::as_str) == Some(&name)).collect();
        rows.sort_by_key(|r| std::cmp::Reverse(i(&tm, r, "zoom_level").unwrap_or(-1)));
        let (top, lower) = rows.split_first().ok_or_else(|| bad(path, "no tile matrix"))?;
        let top = ZoomLevel::new(&tm, top, extent, (tminx, tmaxy), path)?;
        let mut levels = vec![top];
        levels.extend(
            lower
                .iter()
                .filter_map(|r| ZoomLevel::new(&tm, r, extent, (tminx, tmaxy), path).ok())
                .filter(|l| l.zoom < top.zoom && l.rx > 0.0 && l.ry > 0.0 && l.cols > 0 && l.rows > 0),
        );
        levels.dedup_by_key(|l| l.zoom);

        // Gridded coverages: value = (stored * tile scale + tile offset) * scale + offset.
        let mut coverage = (1.0, 0.0, None::<f64>, DataType::U8);
        if gridded {
            let anc = db.table("gpkg_2d_gridded_coverage_ancillary")?;
            let a = anc.rows.iter().find(|r| anc.get(r, "tile_matrix_set_name").and_then(Value::as_str) == Some(&name));
            if let Some(a) = a {
                let (scale, offset) = (f(&anc, a, "scale").unwrap_or(1.0), f(&anc, a, "offset").unwrap_or(0.0));
                let float = anc.get(a, "datatype").and_then(Value::as_str) == Some("float");
                let t = if float {
                    DataType::F32
                } else if scale == 1.0 && offset == 0.0 {
                    DataType::U16
                } else if scale == 1.0 && offset == -32768.0 {
                    DataType::I16
                } else {
                    DataType::F32
                };
                coverage = (scale, offset, f(&anc, a, "data_null"), t);
            }
        }

        // GDAL records the band count and nodata value of tile pyramids in gpkg_metadata; without
        // them, tiles are read as RGBA.
        let md = db.optional_table("gpkg_metadata")?;
        // The metadata attached to this table, when the references say which.
        let md_ids: Vec<i64> = db
            .optional_table("gpkg_metadata_reference")?
            .map(|t| {
                t.rows
                    .iter()
                    .filter(|r| t.get(r, "table_name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(&name)))
                    .filter_map(|r| i(&t, r, "md_file_id"))
                    .collect()
            })
            .unwrap_or_default();
        let md_item = |key: &str| {
            let md = md.as_ref()?;
            md.rows.iter().filter(|r| md_ids.is_empty() || i(md, r, "id").is_some_and(|id| md_ids.contains(&id))).find_map(|r| {
                let xml = md.get(r, "metadata").and_then(Value::as_str)?;
                let start = xml.find(&format!("<MDI key=\"{key}\">"))? + key.len() + 12;
                xml[start..].split('<').next().map(str::to_string)
            })
        };
        let band_count =
            if gridded { None } else { Some(md_item("BAND_COUNT").and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4).clamp(1, 4)) };
        let tile_nodata = if gridded { None } else { md_item("NODATA_VALUE").and_then(|v| common::parse_f64(&v)) };
        if gridded && coverage.3 == DataType::I16 && coverage.2 == Some(65535.0) {
            // GDAL stores Int16 nodata as the largest 16-bit value.
            coverage.2 = Some(-32768.0);
        }
        let data_type = if gridded { coverage.3 } else { DataType::U8 };
        // What the tile matrix declares, before any tile is decoded (see `crate::declared`); a
        // coverage's bands come from its tiles, one by default.
        crate::declared::check(top.cols, top.rows, band_count.unwrap_or(1), data_type, false)?;
        Ok(Self { name, gridded, srs_id, extent, levels, coverage, band_count, tile_nodata, data_type })
    }

    /// The dataset of the full resolution: with `data`, or without pixels (a header).
    fn dataset(&self, db: &impl Tables, bands: usize, data: Option<RasterData>) -> Result<RasterDataset> {
        let crs = self.srs_id.map(|id| crs_for_srs(db, id)).transpose()?.flatten().unwrap_or_default();
        let top = self.levels[0];
        let gt = [self.extent[0], top.rx, 0.0, self.extent[3], 0.0, -top.ry];
        let nodata = if self.gridded { self.coverage.2 } else { self.tile_nodata };
        let raster = match data {
            Some(data) => common::make_raster(top.cols, top.rows, bands, data, gt, crs, nodata)?,
            None => common::raster_header(top.cols, top.rows, bands, self.data_type, gt, crs, nodata)?,
        };
        Ok(RasterDataset::with_driver(raster, RasterDriver::GPKG, nodata.is_some()))
    }
}

/// Where the tiles of a tile table are: found by the index on `(zoom_level, tile_column,
/// tile_row)` that the table's `UNIQUE` constraint creates, or, in a table without one, by the
/// keys listed on opening (of rows sharing a key, the last).
enum TileKeys {
    Index(u32),
    Scanned(std::collections::BTreeMap<(i64, i64, i64), i64>),
}

/// A tile table, read a tile at a time.
struct TileRows {
    root: u32,
    /// The `tile_data` column.
    data: usize,
    keys: TileKeys,
}

impl TileRows {
    fn new(db: &impl TileDb, table: &str) -> Result<Self> {
        let (root, sql) = db.table_root(table)?;
        let names: Vec<String> = super::sqlite::column_types(&sql).into_iter().map(|(n, _)| n).collect();
        let column = |name: &str| {
            names
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::InvalidData(format!("GeoPackage tile table '{table}' has no {name} column")))
        };
        let key = [column("zoom_level")?, column("tile_column")?, column("tile_row")?];
        let data = column("tile_data")?;
        // Over the network, only an index of the keys alone: a covering one would be read with the tiles.
        let keys = match super::sqlite::find_index_exact(&db.schema()?, table, &sql, &key, db.paged()) {
            Some(index) => TileKeys::Index(index),
            None => Self::scan(db, root, &sql, key)?,
        };
        Ok(Self { root, data, keys })
    }

    /// The keys of a table's tiles, listed from its key columns.
    fn scan(db: &impl TileDb, root: u32, sql: &str, key: [usize; 3]) -> Result<TileKeys> {
        let alias = super::sqlite::rowid_column(sql);
        let mut rowids = std::collections::BTreeMap::new();
        db.scan_columns(root, &key, &mut |rowid, values| {
            let value = |k: usize| if alias == Some(key[k]) { Some(rowid) } else { values.get(k).and_then(Value::as_i64) };
            if let (Some(z), Some(c), Some(r)) = (value(0), value(1), value(2)) {
                rowids.insert((z, c, r), rowid);
            }
        })?;
        Ok(TileKeys::Scanned(rowids))
    }

    /// Whether zoom level `z` has a tile.
    fn has_zoom(&self, db: &impl TileDb, z: i64) -> Result<bool> {
        match &self.keys {
            TileKeys::Index(index) => {
                let mut found = false;
                db.index_prefix(*index, &[Value::Int(z)], &mut |_| {
                    found = true;
                    false
                })?;
                Ok(found)
            }
            TileKeys::Scanned(rowids) => Ok(rowids.range((z, i64::MIN, i64::MIN)..=(z, i64::MAX, i64::MAX)).next().is_some()),
        }
    }

    /// The rows `(tile_row, rowid)` of the tiles of zoom level `z` in column `c` from row `r0` to
    /// row `r1`.
    fn column(&self, db: &impl TileDb, z: i64, c: i64, r0: i64, r1: i64) -> Result<Vec<(i64, i64)>> {
        let mut out = Vec::new();
        match &self.keys {
            TileKeys::Index(index) => db.index_prefix(*index, &[Value::Int(z), Value::Int(c)], &mut |record| {
                // Index records are `(zoom_level, tile_column, tile_row, rowid)`, by row.
                let (Some(r), Some(rowid)) = (record.get(2).and_then(Value::as_i64), record.last().and_then(Value::as_i64)) else {
                    return true;
                };
                if (r0..=r1).contains(&r) {
                    out.push((r, rowid));
                }
                r <= r1
            })?,
            TileKeys::Scanned(rowids) => out.extend(rowids.range((z, c, r0)..=(z, c, r1)).map(|(k, &rowid)| (k.2, rowid))),
        }
        Ok(out)
    }

    /// The bytes of the tile in row `rowid`, `None` when it holds none.
    fn tile(&self, db: &impl Tables, rowid: i64) -> Result<Option<Vec<u8>>> {
        let Some(payload) = db.lookup(self.root, rowid)? else { return Ok(None) };
        Ok(match Db::record_column(&payload, self.data)? {
            Value::Blob(b) => Some(b),
            _ => None,
        })
    }
}

/// The most tiles of a window placed together (their pages prefetched together over the network).
const TILE_BATCH: usize = 512;

/// A tile pyramid (8-bit PNG, JPEG or WebP tiles) read by window: the full resolution and the
/// lower zoom levels that have tiles, as overviews, down to the first smaller than a tile both
/// ways, as GDAL 3.13.3 reads them. Only the tiles a window covers are read and decoded.
struct Pyramid {
    matrix: Matrix,
    tiles: TileRows,
    bands: usize,
    /// The value of the pixels no tile covers: band 1's nodata value, or 0.
    fill: u8,
}

impl Pyramid {
    /// The pyramid of `matrix`, with its header, completed by the `.aux.xml` beside `pam` when it
    /// has one, and that sidecar's path. The pixels no tile covers hold the header's band 1 nodata
    /// value, rounded and clamped to a byte, as GDAL 3.13.3 fills them.
    fn open(db: &impl TileDb, mut matrix: Matrix, pam: Option<&str>) -> Result<(Self, RasterDataset, Option<std::path::PathBuf>)> {
        let tiles = TileRows::new(db, &matrix.name)?;
        let mut levels = vec![matrix.levels[0]];
        for &l in &matrix.levels[1..] {
            if tiles.has_zoom(db, l.zoom)? {
                levels.push(l);
                // GDAL opens no lower level once one is smaller than a tile both ways.
                if l.cols < l.tw && l.rows < l.th {
                    break;
                }
            }
        }
        matrix.levels = levels;
        let bands = matrix.band_count.unwrap_or(4);
        let mut header = matrix.dataset(db, bands, None)?;
        let aux = pam.and_then(|path| nodata::apply_pam(path, &mut header));
        let fill = crate::ops::convert_value(header.nodata().unwrap_or(0.0), DataType::U8) as u8;
        Ok((Self { matrix, tiles, bands, fill }, header, aux))
    }

    /// Reads a window of a level (0 for the full resolution, `i + 1` for overview `i`) for some
    /// bands (from 1), band-major.
    fn read(&self, db: &impl TileDb, level: usize, win: crate::Window, bands: &[usize]) -> Result<Vec<u8>> {
        let l = *self.matrix.levels.get(level).ok_or_else(|| Error::InvalidArgument(format!("no level {level}")))?;
        if bands.iter().any(|&b| b == 0 || b > self.bands) {
            return Err(Error::InvalidArgument(format!("the raster has {} bands", self.bands)));
        }
        let (w, h, n) = (win.width, win.height, bands.len());
        let len = fallible::len(&[w, h, n], "a GeoPackage raster window")?;
        check_working_set(Some(len))?;
        let mut out = fallible::filled(len, self.fill, "a GeoPackage raster window")?;
        if len == 0 {
            return Ok(out);
        }
        let nb = self.bands;
        // The window in the tile matrix's pixel grid, and the tiles it covers. `tw`, `th` and the
        // window are far from the limits of `i128`.
        let (tw, th) = (l.tw as i128, l.th as i128);
        let gx0 = win.x as i128 + i128::from(l.xoff);
        let gy0 = win.y as i128 + i128::from(l.yoff);
        let (gx1, gy1) = (gx0 + w as i128, gy0 + h as i128);
        let to_i64 = |v: i128| i64::try_from(v.clamp(i64::MIN.into(), i64::MAX.into())).unwrap_or_default();
        let (r0, r1) = (to_i64(gy0.div_euclid(th)), to_i64((gy1 - 1).div_euclid(th)));
        // The tiles a window covers are placed a batch at a time, so that a window of many tiles
        // holds neither a list of them all nor, over the network, more of their pages than a
        // prefetch asks for at once.
        let mut place = |found: &mut Vec<(i64, i64, i64)>| -> Result<()> {
            // In the order the tiles are stored in, so that a database at a URL fetches the pages
            // of many of them together.
            found.sort_unstable();
            let ids: Vec<i64> = found.iter().map(|t| t.0).collect();
            let mut done = 0;
            while done < found.len() {
                let covered = db.prefetch_rows(self.tiles.root, &ids[done..])?.clamp(1, found.len() - done);
                for &(rowid, c, r) in &found[done..done + covered] {
                    let Some(blob) = self.tiles.tile(db, rowid)? else { continue };
                    let (tile_w, tile_h, tile_bands, values) = decode_tile(&blob, |tile| {
                        // The tile's decoding buffers, its samples mapped to the raster's bands, and the window.
                        let mapped = if tile.bands == nb { Some(0) } else { buffer_bytes(&[tile.width, tile.height, nb], 8) };
                        check_working_set(tile.peak.zip(mapped).and_then(|(a, b)| a.checked_add(b)?.checked_add(len)))
                    })?;
                    let values = select_bands(tile_bands, values, nb)?;
                    let (x_base, y_base) = (i128::from(c) * tw - gx0, i128::from(r) * th - gy0);
                    for y in 0..tile_h.min(l.th) {
                        let oy = y_base + y as i128;
                        if oy < 0 || oy >= h as i128 {
                            continue;
                        }
                        for x in 0..tile_w.min(l.tw) {
                            let ox = x_base + x as i128;
                            if ox < 0 || ox >= w as i128 {
                                continue;
                            }
                            let px = &values[(y * tile_w + x) * nb..][..nb];
                            for (k, &b) in bands.iter().enumerate() {
                                out[(k * h + oy as usize) * w + ox as usize] = px[b - 1] as u8;
                            }
                        }
                    }
                }
                done += covered;
            }
            found.clear();
            Ok(())
        };
        let mut found = Vec::new();
        for c in to_i64(gx0.div_euclid(tw))..=to_i64((gx1 - 1).div_euclid(tw)) {
            found.extend(self.tiles.column(db, l.zoom, c, r0, r1)?.into_iter().map(|(r, rowid)| (rowid, c, r)));
            if found.len() >= TILE_BATCH {
                place(&mut found)?;
            }
        }
        place(&mut found)?;
        Ok(out)
    }
}

/// A tile pyramid of a GeoPackage, read by window.
struct TileSource<D> {
    db: std::sync::Arc<D>,
    pyramid: std::sync::Arc<Pyramid>,
    /// The file, and its `.aux.xml` when it has one.
    inputs: Vec<String>,
}

impl<D> Clone for TileSource<D> {
    fn clone(&self) -> Self {
        Self { db: self.db.clone(), pyramid: self.pyramid.clone(), inputs: self.inputs.clone() }
    }
}

impl<D: TileDb + Send + Sync + 'static> crate::cog::WindowSource for TileSource<D> {
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        Some(Box::new(self.clone()))
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        self.pyramid.matrix.levels[1..].iter().map(|l| (l.cols, l.rows)).collect()
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        self.level_block_size(None)
    }

    fn level_block_size(&self, overview: Option<usize>) -> Option<(usize, usize)> {
        let l = self.pyramid.matrix.levels.get(overview.map_or(0, |i| i + 1))?;
        Some((l.tw, l.th))
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.inputs.clone())
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        Ok(RasterData::U8(self.pyramid.read(&*self.db, level, window, bands)?))
    }
}

/// Opens the raster of a GeoPackage, local or at a URL (its first raster table, or the table of a
/// GDAL subdataset name, `GPKG:file.gpkg:table`) for reading by window. `None` when `path` names no
/// GeoPackage, or one at a URL that is to be read whole (a gridded coverage, a tile table without
/// an index of its keys).
pub(crate) fn open_lazy(path: &str) -> Option<Result<crate::LazyRaster>> {
    open_lazy_listing(path, false).map(|r| r.map(|(raster, _)| raster))
}

/// A raster opened by window, with the `(name, description)` of the raster tables of its file.
type Listed = (crate::LazyRaster, Vec<(String, String)>);

/// [`open_lazy`] for `info`: the raster, with the `(name, description)` of the raster tables. `None`
/// also for a GeoPackage with vector layers, which `info` summarizes as vectors, and for a
/// subdataset name.
pub(crate) fn info_lazy(path: &str) -> Option<Result<Listed>> {
    if parse_subdataset(path).is_some() { None } else { open_lazy_listing(path, true) }
}

/// [`open_lazy`], with the raster tables listed (and a GeoPackage with vector layers not opened)
/// when `list` says so.
fn open_lazy_listing(path: &str, list: bool) -> Option<Result<Listed>> {
    let (file, table) = match parse_subdataset(path) {
        Some((file, table)) => (file, Some(table)),
        None => (path.to_string(), None),
    };
    let location = crate::vfs::Location::parse(&file);
    // Named as a GeoPackage by its file name, a query string aside.
    if table.is_none() && RasterDriver::for_extension(&location.file_name()) != Some(RasterDriver::GPKG) {
        return None;
    }
    let opened = match &location {
        crate::vfs::Location::Local(local) => {
            // A file named `.gpkg` that is no SQLite database (a GeoTIFF, say) is left to the readers that
            // recognise it by its content, as GDAL identifies it; a `GPKG:` name is a GeoPackage's.
            if table.is_none() {
                use std::io::Read;
                let mut head = [0; 16];
                if std::fs::File::open(local).and_then(|mut f| f.read_exact(&mut head)).is_err() || &head != b"SQLite format 3\0" {
                    return None;
                }
            }
            super::check_recognised(RasterDriver::GPKG, &file).and_then(|()| open_lazy_table(&file, local, table.as_deref(), list))
        }
        #[cfg(remote)]
        location => {
            let remote = location.remote()?;
            super::check_recognised(RasterDriver::GPKG, &file).and_then(|()| open_remote_table(&file, &remote, table.as_deref(), list))
        }
        #[cfg(not(remote))]
        _ => return None,
    };
    #[cfg(feature = "gdal")]
    let opened = crate::dataset::gdal_fallback(path, opened, |p| {
        let raster = crate::LazyRaster::from(crate::gdal_backend::open_raster(p)?);
        // The raster tables listed from the file read whole, as `info` listed them before.
        let tables =
            if list { crate::vfs::resolve(&file).map(|local| subdatasets(local.as_str())).unwrap_or_default() } else { Vec::new() };
        Ok(Some((raster, tables)))
    });
    opened.transpose()
}

/// Opens a raster table of the GeoPackage `file` (`local` on disk; the first table when `table`
/// is `None`) for reading by window: a tile pyramid is read a tile at a time, a gridded coverage
/// whole. `None` for a GeoPackage with vector layers when `list` says so.
fn open_lazy_table(file: &str, local: &Path, table: Option<&str>, list: bool) -> Result<Option<Listed>> {
    let db = super::sqlite_edit::open_consistent(local)?;
    let tables = if list {
        let Some(tables) = raster_tables(&db, file, true).ok().flatten() else { return Ok(None) };
        tables
    } else {
        Vec::new()
    };
    let matrix = Matrix::open(&db, table, local)?;
    if matrix.gridded {
        let mut ds = read_matrix(&db, matrix, None)?;
        nodata::apply_pam(file, &mut ds);
        return Ok(Some((ds.into(), tables)));
    }
    let (pyramid, header, aux) = Pyramid::open(&db, matrix, Some(file))?;
    let mut inputs = vec![file.to_string()];
    inputs.extend(aux.map(|aux| aux.to_string_lossy().into_owned()));
    Ok(Some((tile_source(db, pyramid, header, inputs), tables)))
}

/// The size up to which a GeoPackage at a URL is downloaded whole rather than read by pages: its
/// pages cost a few round trips, more than its bytes on any usual link.
#[cfg(remote)]
const WHOLE_DOWNLOAD: u64 = 256 * 1024;

/// [`open_lazy_table`] for a GeoPackage at a URL, its pages fetched as they are read: the first
/// request takes the header and the first pages, the tables of the open together, then a read takes
/// the pages of the index and of the tiles it needs. `None` for a file that is no SQLite database
/// (unless a `GPKG:` name says it is one), and for what is read whole: a file of up to
/// [`WHOLE_DOWNLOAD`] bytes, a gridded coverage, a tile table without an index of its keys.
#[cfg(remote)]
fn open_remote_table(file: &str, remote: &crate::http::Remote, table: Option<&str>, list: bool) -> Result<Option<Listed>> {
    // The first 16 bytes and the file's length, from the request that the whole download shares.
    // Any failure here (a server that ignores ranges, for one) leaves the file to the whole
    // download, which reads it or reports the failure as before.
    let Ok((head, len)) = crate::http::read_prefix(remote, 16) else { return Ok(None) };
    // Named without its query, where a signed URL carries its credentials.
    let shown = crate::vsi::redact_diagnostic_location(file);
    if (table.is_none() && head != *b"SQLite format 3\0") || len.is_some_and(|len| len <= WHOLE_DOWNLOAD) {
        return Ok(None);
    }
    let mut http = crate::http::HttpOptions::from_env();
    // As a GeoPackage's features are streamed: pages of 4 KiB, and a first request as large as with
    // the default blocks.
    let set = crate::config::get_any(&["TERRIO_HTTP_BLOCK_SIZE", "CPL_VSIL_CURL_CHUNK_SIZE"]);
    if set.and_then(|v| v.trim().parse::<u64>().ok()).is_none_or(|b| b < 1024) {
        http.block_size = 4096;
        http.ingested_bytes_at_open.get_or_insert(crate::http::FIRST_READ);
    }
    let reader = crate::http::RangeReader::open_with(remote, http.clone())?;
    let opened = (|| {
        let db = crate::stream::sqlite::FileDb::open_remote(reader, &http)?;
        // A GeoPackage with no raster table (or, for `info`, with vector layers) is read as it was.
        let Some(tables) = raster_tables(&db, &shown, list).ok().flatten() else { return Ok(None) };
        let matrix = Matrix::open(&db, table, Path::new(&*shown))?;
        if matrix.gridded {
            return Ok(None);
        }
        // A sidecar is looked for beside a file on disk only.
        let (pyramid, header, _) = Pyramid::open(&db, matrix, None)?;
        Ok(Some((tile_source(db, pyramid, header, vec![file.to_string()]), tables)))
    })();
    match opened {
        Err(Error::Unsupported(_)) => Ok(None),
        opened => opened,
    }
}

fn tile_source<D: TileDb + Send + Sync + 'static>(
    db: D,
    pyramid: Pyramid,
    header: RasterDataset,
    inputs: Vec<String>,
) -> crate::LazyRaster {
    let source = TileSource { db: std::sync::Arc::new(db), pyramid: std::sync::Arc::new(pyramid), inputs };
    crate::LazyRaster::from_source(header, Box::new(source))
}

/// The `(name, description)` of the raster tables of a database, as GDAL's subdatasets name them
/// (none unless `list` says so); `None` when it has no raster table, or, when `list` says so,
/// has vector layers: it is read as it was before the raster was opened by window.
fn raster_tables(db: &impl Tables, file: &str, list: bool) -> Result<Option<Vec<(String, String)>>> {
    let (layers, rasters) = crate::drivers::vector::gpkg_read::contents(db)?;
    if rasters.is_empty() || (list && !layers.is_empty()) {
        return Ok(None);
    }
    Ok(Some(if list { named_tables(file, rasters) } else { Vec::new() }))
}

fn named_tables(file: &str, rasters: Vec<crate::drivers::vector::gpkg_read::Content>) -> Vec<(String, String)> {
    rasters
        .into_iter()
        .map(|c| {
            let desc = if c.description.is_empty() { c.name.clone() } else { c.description.clone() };
            (format!("GPKG:{file}:{}", c.name), format!("{} - {desc}", c.name))
        })
        .collect()
}

/// Reads a raster table (the first when `table` is `None`); `path` names the file in errors, and
/// no `.aux.xml` beside it is read.
pub(crate) fn read_db(db: &Db, table: Option<&str>, path: &Path) -> Result<RasterDataset> {
    read_matrix(db, Matrix::open(db, table, path)?, None)
}

/// Reads a raster table whole; the pixels no tile of a pyramid covers hold its nodata value, or
/// that of the `.aux.xml` beside `pam` (see [`Pyramid::open`]).
fn read_matrix(db: &Db, matrix: Matrix, pam: Option<&str>) -> Result<RasterDataset> {
    if !matrix.gridded {
        let (pyramid, ..) = Pyramid::open(db, matrix, pam)?;
        let top = pyramid.matrix.levels[0];
        let bands: Vec<usize> = (1..=pyramid.bands).collect();
        let data = pyramid.read(db, 0, crate::Window::full(top.cols, top.rows), &bands)?;
        return pyramid.matrix.dataset(db, pyramid.bands, Some(RasterData::U8(data)));
    }
    // A gridded coverage, read whole.
    let Matrix { ref name, coverage, data_type, .. } = matrix;
    let ZoomLevel { zoom, tw, th, cols, rows, xoff, yoff, .. } = matrix.levels[0];
    let tile_anc = db.optional_table("gpkg_2d_gridded_tile_ancillary")?;
    let null_raw = if coverage.3 == DataType::I16 { Some(65535.0) } else { coverage.2 };

    let tiles = db.table(name)?;
    let mut grid: Option<(usize, Vec<f64>)> = None;
    for r in &tiles.rows {
        if i(&tiles, r, "zoom_level") != Some(zoom) {
            continue;
        }
        let (Some(tc), Some(tr), Some(Value::Blob(blob))) =
            (i(&tiles, r, "tile_column"), i(&tiles, r, "tile_row"), tiles.get(r, "tile_data"))
        else {
            continue;
        };
        let (w, h, bands, values) = decode_tile(blob, |tile| {
            if grid.is_none() {
                // Coverage bands come from the first tile's header, before pixels are decoded.
                crate::declared::check(cols, rows, tile.bands, data_type, false)?;
            }
            let grid_bands = grid.as_ref().map_or(tile.bands, |(n, _)| *n);
            let grid_bytes = buffer_bytes(&[cols, rows, grid_bands], 8);
            let retained = grid.as_ref().map_or(Some(0), |(_, v)| buffer_bytes(&[v.capacity()], 8));
            let output = if data_type == DataType::F64 { Some(0) } else { buffer_bytes(&[cols, rows, grid_bands], data_type.size_bytes()) };
            // The first tile is decoded before the grid exists. Subsequent tiles retain the grid,
            // and final conversion retains the Float64 grid.
            let phases = [
                tile.peak.zip(retained).and_then(|(a, b)| a.checked_add(b)),
                grid_bytes.zip(tile.values).and_then(|(a, b)| a.checked_add(b)),
                grid_bytes.zip(output).and_then(|(a, b)| a.checked_add(b)),
            ];
            check_working_set(phases.into_iter().try_fold(0usize, |peak, bytes| Some(peak.max(bytes?))))
        })?;
        let (mut tscale, mut toffset) = (1.0, 0.0);
        if let (Some(ta), Some(id)) = (&tile_anc, i(&tiles, r, "id"))
            && let Some(row) =
                ta.rows.iter().find(|x| ta.get(x, "tpudt_name").and_then(Value::as_str) == Some(name) && i(ta, x, "tpudt_id") == Some(id))
        {
            tscale = f(ta, row, "scale").unwrap_or(1.0);
            toffset = f(ta, row, "offset").unwrap_or(0.0);
        }
        let fill = coverage.2.unwrap_or(0.0);
        if grid.is_none() {
            let len = fallible::len(&[cols, rows, bands], "a GeoPackage raster grid")?;
            grid = Some((bands, fallible::filled(len, fill, "a GeoPackage raster grid")?));
        }
        let (nb, out) = grid.as_mut().unwrap();
        let nb = *nb;
        let rows_i128 = i128::from(rows as u64);
        let cols_i128 = i128::from(cols as u64);
        let th_lim = h.min(th);
        let tw_lim = w.min(tw);
        // `tw` and `th` are validated positive `i64` values, so `i128` arithmetic cannot overflow.
        let y_base = i128::from(tr) * i128::from(th as u64) - i128::from(yoff);
        let x_base = i128::from(tc) * i128::from(tw as u64) - i128::from(xoff);
        if y_base + i128::from(th_lim as u64) <= 0 || y_base >= rows_i128 || x_base + i128::from(tw_lim as u64) <= 0 || x_base >= cols_i128
        {
            continue;
        }
        for y in 0..th_lim {
            let gy = y_base + i128::from(y as u64);
            if gy < 0 || gy >= rows_i128 {
                continue;
            }
            for x in 0..tw_lim {
                let gx = x_base + i128::from(x as u64);
                if gx < 0 || gx >= cols_i128 {
                    continue;
                }
                for b in 0..nb.min(bands) {
                    let v = values[(y * w + x) * bands + b];
                    let v = if null_raw == Some(v) { coverage.2.unwrap_or(v) } else { (v * tscale + toffset) * coverage.0 + coverage.1 };
                    out[(b * rows + gy as usize) * cols + gx as usize] = v;
                }
            }
        }
    }
    let (bands, values) = match grid {
        Some(grid) => grid,
        None => {
            let working = buffer_bytes(&[cols, rows], 8);
            let output = if data_type == DataType::F64 { Some(0) } else { buffer_bytes(&[cols, rows], data_type.size_bytes()) };
            check_working_set(working.zip(output).and_then(|(a, b)| a.checked_add(b)))?;
            (1, fallible::filled(fallible::len(&[cols, rows], "an empty GeoPackage raster")?, 0., "an empty GeoPackage raster")?)
        }
    };
    let data = if data_type == DataType::F64 {
        RasterData::F64(values)
    } else {
        let mut data = fallible::raster_data(data_type, values.len(), 0., "a GeoPackage raster output")?;
        crate::pixel::with_data!(&mut data, out => {
            for (dst, &value) in out.iter_mut().zip(&values) {
                *dst = value as _;
            }
        });
        data
    };
    matrix.dataset(db, bands, Some(data))
}

/// The CRS of a `gpkg_spatial_ref_sys` entry.
fn crs_for_srs(db: &impl Tables, id: i64) -> Result<Option<CrsInfo>> {
    let Some(t) = db.optional_table("gpkg_spatial_ref_sys")? else { return Ok(None) };
    let Some(row) = t.rows.iter().find(|r| i(&t, r, "srs_id") == Some(id)) else { return Ok(None) };
    if let Some(crs) = t.get(row, "definition").and_then(Value::as_str).and_then(common::crs_from_text) {
        return Ok(Some(crs));
    }
    let org = t.get(row, "organization").and_then(Value::as_str).unwrap_or_default();
    if org.eq_ignore_ascii_case("EPSG")
        && let Some(code) = i(&t, row, "organization_coordsys_id").filter(|c| *c > 0)
    {
        return Ok(Some(crate::crs::epsg_crs_info(code as u32)));
    }
    Ok(None)
}

/// The tile size GDAL writes.
const TILE: usize = 256;

/// How a raster's tiles are encoded.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TileFormat {
    /// 8-bit PNG tiles: gray, gray and alpha, RGB or RGBA.
    Png,
    /// JPEG tiles (lossy): gray or RGB.
    Jpeg,
    /// 16-bit PNG tiles of a gridded coverage (Int16 and UInt16).
    Png16,
    /// 32-bit float TIFF tiles of a gridded coverage (Float32).
    Tiff,
}

/// Writes a raster as a GeoPackage: a tile pyramid for Byte rasters (1 to 4 bands), a 2D gridded
/// coverage for one-band Int16, UInt16 and Float32 rasters. `compression` picks the tiles of Byte
/// rasters: `PNG` (the default) or `JPEG` (GDAL's `TILE_FORMAT` creation option says the same).
/// `table` names the tile table (by default, the file name without its extension, as in GDAL).
pub(crate) fn write(
    r: &crate::raster::Raster,
    nodata: Option<f64>,
    path: &Path,
    compression: Option<&str>,
    table: Option<&str>,
) -> Result<()> {
    let table = table.or_else(|| path.file_stem().and_then(|s| s.to_str())).filter(|s| !s.is_empty()).unwrap_or("raster");
    let bytes = to_bytes(r, nodata, table, compression)?;
    replace_file(path, table, &bytes, |p, b| common::write_replacing(p, b))
}

/// Replaces the file at `path` with `bytes` by `store`, and warns of the layers it held beside
/// `table` once that has succeeded.
fn replace_file(path: &Path, table: &str, bytes: &[u8], store: impl FnOnce(&Path, &[u8]) -> std::io::Result<()>) -> Result<()> {
    let lost = layers_beside(path, table);
    store(path, bytes)?;
    if !lost.is_empty() {
        let more = lost.len().saturating_sub(LISTED_LAYERS);
        let listed = lost[..lost.len() - more].join(", ");
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        crate::warnings::warn(format!(
            "{} is a GeoPackage that holds other layers: writing a raster replaces the whole file, dropping {listed}{more}",
            path.display()
        ));
    }
    Ok(())
}

/// The most layers a replacement warning names.
const LISTED_LAYERS: usize = 10;

/// The contents of the GeoPackage at `path` that writing replaces (as GDAL does), other than a
/// raster table named `table`, which is written again. Reads `gpkg_contents` itself, as the reader
/// leaves out what it cannot open (views). None when the file is missing, is not a GeoPackage or is
/// not a regular file (a pipe would block the open): the write goes on.
fn layers_beside(path: &Path, table: &str) -> Vec<String> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Vec::new();
    }
    let Ok(contents) = Db::open(path).and_then(|db| db.table("gpkg_contents")) else { return Vec::new() };
    let text = |r, c| contents.get(r, c).and_then(Value::as_str).unwrap_or_default();
    let again = |r| text(r, "table_name").eq_ignore_ascii_case(table) && matches!(text(r, "data_type"), "tiles" | "2d-gridded-coverage");
    contents.rows.iter().filter(|r| !again(r)).map(|r| text(r, "table_name").to_string()).collect()
}

/// Encodes a raster as a GeoPackage holding it in the tile table `table`.
pub(crate) fn to_bytes(r: &crate::raster::Raster, nodata: Option<f64>, table: &str, compression: Option<&str>) -> Result<Vec<u8>> {
    let mut b = crate::drivers::vector::geopackage::Builder::new();
    add_raster(&mut b, r, nodata, table, compression)?;
    b.finish()
}

/// GDAL's tiling of a raster (its `CUSTOM` tiling scheme): the tile matrix set starts at the
/// raster's top left corner, and the full resolution is the zoom level whose square matrix of
/// 256-pixel tiles first covers it. Returns that zoom level.
fn zoom_levels(cols: usize, rows: usize) -> u32 {
    let mut z = 0;
    while (TILE << z) < cols.max(rows) {
        z += 1;
    }
    z
}

/// A level of the pyramid: band-major values.
struct Level {
    cols: usize,
    rows: usize,
    values: Vec<f64>,
}

/// The raster decimated by `f` (a power of two), picking each output pixel's nearest source
/// pixel, as GDAL's nearest-neighbour overviews do.
fn decimate(r: &crate::raster::Raster, full: &[f64], f: usize) -> Level {
    let (cols, rows) = (r.cols.div_ceil(f), r.rows.div_ceil(f));
    let n = r.cols * r.rows;
    let mut values = Vec::with_capacity(cols * rows * r.bands);
    for b in 0..r.bands {
        for y in 0..rows {
            let sy = (y * f + f / 2).min(r.rows - 1);
            for x in 0..cols {
                let sx = (x * f + f / 2).min(r.cols - 1);
                values.push(full[b * n + sy * r.cols + sx]);
            }
        }
    }
    Level { cols, rows, values }
}

fn encode_png(w: usize, h: usize, bands: usize, sixteen: bool, data: &[u8]) -> Result<Vec<u8>> {
    let color = match bands {
        1 => png::ColorType::Grayscale,
        2 => png::ColorType::GrayscaleAlpha,
        3 => png::ColorType::Rgb,
        _ => png::ColorType::Rgba,
    };
    let depth = if sixteen { png::BitDepth::Sixteen } else { png::BitDepth::Eight };
    crate::drivers::png::encode_png_bytes(w, h, color, depth, data, |e| Error::InvalidData(format!("GeoPackage tile: {e}")))
}

fn encode_jpeg(w: usize, h: usize, bands: usize, data: &[u8]) -> Result<Vec<u8>> {
    let input =
        if bands == 1 { crate::jpeg::encode::EncodeInput::Gray(data) } else { crate::jpeg::encode::EncodeInput::RgbInterleaved(data) };
    let options = crate::jpeg::encode::EncodeOptions { quality: 75, ..Default::default() };
    crate::jpeg::encode::encode(input, w as u16, h as u16, options).map_err(|e| e.into_error("GeoPackage tile"))
}

fn encode_tiff(w: usize, h: usize, values: Vec<f64>) -> Result<Vec<u8>> {
    let data = RasterData::from_f64_vec(DataType::F32, values);
    let tile = common::make_raster(w, h, 1, data, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], CrsInfo::default(), None)?;
    let opts = super::gtiff_write::TiffOptions { compression: super::gtiff_write::Compression::Lzw, ..Default::default() };
    super::gtiff_write::encode(&tile, &opts)
}

/// Statistics of a tile's valid values: `[min, max, mean, std_dev]`.
fn tile_stats(values: &[f64], valid: impl Fn(f64) -> bool) -> [Option<f64>; 4] {
    let (mut n, mut min, mut max, mut mean, mut m2) = (0u64, f64::INFINITY, f64::NEG_INFINITY, 0.0, 0.0);
    for &v in values.iter().filter(|v| valid(**v)) {
        n += 1;
        min = min.min(v);
        max = max.max(v);
        let d = v - mean;
        mean += d / n as f64;
        m2 += d * (v - mean);
    }
    if n == 0 { [None; 4] } else { [Some(min), Some(max), Some(mean), Some((m2 / n as f64).sqrt())] }
}

/// Adds a raster to a GeoPackage being built, as the tile table `table`.
pub(crate) fn add_raster(
    b: &mut crate::drivers::vector::geopackage::Builder,
    r: &crate::raster::Raster,
    nodata: Option<f64>,
    table: &str,
    compression: Option<&str>,
) -> Result<()> {
    if r.cols == 0 || r.rows == 0 {
        return Err(Error::InvalidArgument("cannot write an empty raster".into()));
    }
    let format = match (r.data_type, r.bands) {
        (DataType::U8, 1..=4) => match compression.map(str::to_ascii_uppercase).as_deref() {
            None | Some("PNG") => TileFormat::Png,
            Some("JPEG") if matches!(r.bands, 1 | 3) => TileFormat::Jpeg,
            Some("JPEG") => return Err(Error::Unsupported("JPEG tiles hold 1 or 3 bands: write PNG tiles".into())),
            Some(c) => return Err(Error::InvalidArgument(format!("unknown GeoPackage tile format '{c}' (PNG, JPEG)"))),
        },
        (DataType::U8, n) => return Err(Error::Unsupported(format!("GeoPackage tiles hold 1 to 4 Byte bands, not {n}"))),
        (DataType::I16 | DataType::U16, 1) => TileFormat::Png16,
        (DataType::F32, 1) => TileFormat::Tiff,
        (t, n) => {
            return Err(Error::Unsupported(format!(
                "GeoPackage rasters are Byte (1 to 4 bands) or one band of Int16, UInt16 or Float32, not {n} band(s) of {}: convert the data type first",
                crate::info::gdal_type_name(t)
            )));
        }
    };
    if let Some(c) = compression {
        let suits = match format {
            TileFormat::Png16 => c.eq_ignore_ascii_case("PNG"),
            TileFormat::Tiff => c.eq_ignore_ascii_case("TIFF"),
            _ => true,
        };
        if !suits {
            let name = crate::info::gdal_type_name(r.data_type);
            return Err(Error::InvalidArgument(format!(
                "{name} GeoPackage tiles are {}, not {c}",
                if format == TileFormat::Tiff { "TIFF" } else { "PNG" }
            )));
        }
    }
    let gridded = matches!(format, TileFormat::Png16 | TileFormat::Tiff);

    // The CRS.
    let s = common::spatial_ref(&r.crs);
    let srs_id = b.srs_id(&s, s.epsg, super::wkt::gdal_wkt(&s));

    // Nodata as the tiles can hold it: Int16 nodata becomes -32768 (stored as 65535), as in GDAL;
    // UInt16 nodata must be a 16-bit value; Byte nodata a byte; Float32 NaN cannot be recorded.
    let nodata = match r.data_type {
        DataType::I16 => nodata,
        DataType::U16 | DataType::U8 => {
            let max = if r.data_type == DataType::U8 { 255.0 } else { 65535.0 };
            nodata.filter(|v| (0.0..=max).contains(v) && v.fract() == 0.0)
        }
        _ => nodata.filter(|v| v.is_finite()),
    };
    let is_nodata = |v: f64| nodata.is_some_and(|nd| v == nd || (v.is_nan() && nd.is_nan()));
    // Int16 values are shifted by 32768 (and by one more with -32768 as nodata, as GDAL does, so
    // that 65535 is free for nodata).
    let i16_offset = if nodata == Some(-32768.0) { 1.0 } else { 0.0 };

    let z = zoom_levels(r.cols, r.rows);
    let (px, py) = (r.cell_size_x, r.cell_size_y);
    let (x0, y0) = (r.x_min, r.y_max());
    let span = (TILE << z) as f64;
    let matrices: Vec<(i64, i64, i64, i64, i64, f64, f64)> = (0..=z)
        .map(|k| {
            let f = (1u64 << (z - k)) as f64;
            (i64::from(k), 1 << k, 1 << k, TILE as i64, TILE as i64, px * f, py * f)
        })
        .collect();

    let full = r.data.to_f64_vec();
    let mut tiles = Vec::new();
    let mut ancillary = Vec::new();
    let fill = nodata.unwrap_or(0.0);
    for k in (0..=z).rev() {
        let f = 1usize << (z - k);
        let level = if f == 1 { Level { cols: r.cols, rows: r.rows, values: full.clone() } } else { decimate(r, &full, f) };
        let n = level.cols * level.rows;
        for tr in 0..level.rows.div_ceil(TILE) {
            for tc in 0..level.cols.div_ceil(TILE) {
                // The tile's values, pixel-interleaved, with the area outside the raster filled.
                let mut values = vec![fill; TILE * TILE * r.bands];
                let mut any_data = false;
                for y in 0..TILE {
                    let gy = tr * TILE + y;
                    if gy >= level.rows {
                        break;
                    }
                    for x in 0..TILE {
                        let gx = tc * TILE + x;
                        if gx >= level.cols {
                            break;
                        }
                        for band in 0..r.bands {
                            let v = level.values[band * n + gy * level.cols + gx];
                            any_data |= !is_nodata(v);
                            values[(y * TILE + x) * r.bands + band] = v;
                        }
                    }
                }
                // GDAL leaves out tiles holding nodata only.
                if !any_data {
                    continue;
                }
                let blob = match format {
                    TileFormat::Png | TileFormat::Jpeg => {
                        let bytes: Vec<u8> = values.iter().map(|v| v.clamp(0.0, 255.0) as u8).collect();
                        if format == TileFormat::Png {
                            encode_png(TILE, TILE, r.bands, false, &bytes)?
                        } else {
                            encode_jpeg(TILE, TILE, r.bands, &bytes)?
                        }
                    }
                    TileFormat::Png16 => {
                        let signed = r.data_type == DataType::I16;
                        let mut bytes = Vec::with_capacity(values.len() * 2);
                        for &v in &values {
                            let stored = if is_nodata(v) {
                                if signed { 65535.0 } else { v }
                            } else if signed {
                                let s = v + 32768.0 - i16_offset;
                                // 65535 is nodata: the largest value moves down one, as in GDAL.
                                if nodata.is_some() && s >= 65535.0 { 65534.0 } else { s }
                            } else {
                                v
                            };
                            bytes.extend((stored.clamp(0.0, 65535.0) as u16).to_be_bytes());
                        }
                        encode_png(TILE, TILE, 1, true, &bytes)?
                    }
                    TileFormat::Tiff => encode_tiff(TILE, TILE, values.clone())?,
                };
                if gridded {
                    let offset = if r.data_type == DataType::I16 { i16_offset } else { 0.0 };
                    // Statistics over the tile's pixels inside the raster.
                    let inside: Vec<f64> = (0..TILE * TILE)
                        .filter(|p| tc * TILE + p % TILE < level.cols && tr * TILE + p / TILE < level.rows)
                        .map(|p| values[p])
                        .collect();
                    let stats = tile_stats(&inside, |v| !is_nodata(v) && v.is_finite());
                    ancillary.push((tiles.len(), 1.0, offset, stats));
                }
                tiles.push((i64::from(k), tc as i64, tr as i64, blob));
            }
        }
    }
    let extent = [x0, y0 - r.rows as f64 * py, x0 + r.cols as f64 * px, y0];
    let matrix_set = [x0, y0 - span * py, x0 + span * px, y0];
    let data_type = if gridded { "2d-gridded-coverage" } else { "tiles" };
    let ids = b.add_tiles(table, data_type, srs_id, extent, matrix_set, &matrices, tiles)?;

    // Metadata as GDAL records it: the band count and nodata value of tile pyramids, and the
    // dataset's metadata items.
    let mut xml = String::from("<GDALMultiDomainMetadata>\n");
    if !r.metadata.is_empty() {
        xml.push_str("  <Metadata>\n");
        for (k, v) in &r.metadata {
            xml.push_str(&format!("    <MDI key=\"{}\">{}</MDI>\n", xml_escape(k), xml_escape(v)));
        }
        xml.push_str("  </Metadata>\n");
    }
    if !gridded && (r.bands != 4 || nodata.is_some()) {
        xml.push_str("  <Metadata domain=\"IMAGE_STRUCTURE\">\n");
        if r.bands != 4 {
            xml.push_str(&format!("    <MDI key=\"BAND_COUNT\">{}</MDI>\n", r.bands));
        }
        if let Some(nd) = nodata {
            xml.push_str(&format!("    <MDI key=\"NODATA_VALUE\">{nd}</MDI>\n"));
        }
        xml.push_str("  </Metadata>\n");
    }
    xml.push_str("</GDALMultiDomainMetadata>\n");
    if xml.lines().count() > 2 {
        b.add_metadata(table, xml);
    }

    if gridded {
        let (datatype, offset, null) = match r.data_type {
            DataType::I16 => ("integer", -32768.0, nodata.map(|_| 65535.0)),
            DataType::U16 => ("integer", 0.0, nodata),
            _ => ("float", 0.0, nodata),
        };
        let tiles = ancillary.into_iter().map(|(i, scale, offset, stats)| (ids[i], scale, offset, stats)).collect();
        b.add_coverage(table, (datatype, 1.0, offset, null), tiles);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LazyRaster, Window, WindowOptions};

    thread_local! {
        /// The tiles this thread has decoded.
        pub(super) static DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Sample `b` (from 0) of pixel `(x, y)` of zoom level `z` of [`pyramid`].
    fn sample(z: i64, x: i64, y: i64, b: i64) -> u8 {
        ((x + 3 * y + 40 * b + 100 * z) % 256) as u8
    }

    /// A GeoPackage of a 3-band tile pyramid of 8 x 8 tiles, nodata 7: zoom level 1 of 4 x 4
    /// tiles (32 x 32 pixels), without its tile (1, 1), and zoom level 0 of 2 x 2 tiles. `encode`
    /// encodes a tile's pixel-interleaved RGB samples.
    fn pyramid(encode: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        pyramid_with(encode, r#"<MDI key="BAND_COUNT">3</MDI><MDI key="NODATA_VALUE">7</MDI>"#)
    }

    /// [`pyramid`] with the `IMAGE_STRUCTURE` metadata items `items`.
    fn pyramid_with(encode: impl Fn(&[u8]) -> Vec<u8>, items: &str) -> Vec<u8> {
        let mut tiles = Vec::new();
        for (z, n) in [(0, 2), (1, 4)] {
            for r in 0..n {
                for c in 0..n {
                    if (z, c, r) != (1, 1, 1) {
                        let rgb: Vec<u8> = (0..64).flat_map(|i| (0..3).map(move |b| sample(z, c * 8 + i % 8, r * 8 + i / 8, b))).collect();
                        tiles.push((z, c, r, encode(&rgb)));
                    }
                }
            }
        }
        let mut builder = super::super::vector::geopackage::Builder::new();
        let extent = [0., 0., 32., 32.];
        builder.add_tiles("rgb", "tiles", 0, extent, extent, &[(0, 2, 2, 8, 8, 2., 2.), (1, 4, 4, 8, 8, 1., 1.)], tiles).unwrap();
        let md = format!(r#"<GDALMultiDomainMetadata><Metadata domain="IMAGE_STRUCTURE">{items}</Metadata></GDALMultiDomainMetadata>"#);
        builder.add_metadata("rgb", md);
        builder.finish().unwrap()
    }

    #[cfg(feature = "webp")]
    fn webp(rgb: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out).encode(rgb, 8, 8, image_webp::ColorType::Rgb8).unwrap();
        out
    }

    /// The samples of a window of a level of [`pyramid`], band-major: the missing tile's pixels
    /// are nodata.
    fn expected(z: i64, x0: i64, y0: i64, w: i64, h: i64) -> Vec<u8> {
        let mut out = Vec::new();
        for b in 0..3 {
            for y in y0..y0 + h {
                out.extend((x0..x0 + w).map(|x| if z == 1 && (x / 8, y / 8) == (1, 1) { 7 } else { sample(z, x, y, b) }));
            }
        }
        out
    }

    /// A build without the `webp` feature names it when it meets a WebP tile.
    #[cfg(not(feature = "webp"))]
    #[test]
    fn webp_tiles_are_refused_by_a_build_without_webp() {
        let Err(err) = decode_tile(b"RIFF\x1a\0\0\0WEBPVP8L", |_| Ok(())) else { panic!("a WebP tile was decoded") };
        assert!(err.to_string().contains("built without the `webp` feature"), "{err}");
    }

    /// WebP tiles (as GDAL's `TILE_FORMAT=WEBP` writes them; the `gpkg-tiles` conformance suite
    /// compares GDAL's own files) are read, whole and by window alike.
    #[cfg(feature = "webp")]
    #[test]
    fn webp_tiles_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("webp.gpkg");
        std::fs::write(&path, pyramid(webp)).unwrap();
        let path = path.to_str().unwrap();
        let ds = crate::open_raster(path).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows, ds.raster.bands), (32, 32, 3));
        assert_eq!(ds.raster.data.to_f64_vec(), expected(1, 0, 0, 32, 32).into_iter().map(f64::from).collect::<Vec<_>>());
        let mut lazy = LazyRaster::open(path).unwrap();
        let whole = lazy.read().unwrap();
        assert_eq!(whole.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
        assert_eq!((whole.nodata(), whole.geo_transform()), (ds.nodata(), ds.geo_transform()));
    }

    /// A window decodes the tiles it covers alone, and a lower zoom level is an overview, as in
    /// GDAL 3.13.3 (rather than the highest zoom level decoded whole on opening).
    #[test]
    fn a_window_decodes_only_the_tiles_it_covers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("png.gpkg");
        std::fs::write(&path, pyramid(|rgb| encode_png(8, 8, 3, false, rgb).unwrap())).unwrap();
        DECODED.with(|n| n.set(0));
        let mut lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        // Columns 2 and 3, rows 0 and 1: four tiles.
        let ds = lazy.read_window(Window::new(20, 4, 8, 8), &WindowOptions::default()).unwrap();
        assert_eq!(DECODED.with(|n| n.get()), 4);
        assert_eq!(ds.raster.data.to_f64_vec(), expected(1, 20, 4, 8, 8).into_iter().map(f64::from).collect::<Vec<_>>());
        // Across the missing tile: three tiles, the fourth's pixels nodata.
        DECODED.with(|n| n.set(0));
        let ds = lazy.read_window(Window::new(4, 4, 8, 8), &WindowOptions::default()).unwrap();
        assert_eq!(DECODED.with(|n| n.get()), 3);
        assert_eq!(ds.raster.data.to_f64_vec(), expected(1, 4, 4, 8, 8).into_iter().map(f64::from).collect::<Vec<_>>());
        assert_eq!(lazy.overviews(), vec![(16, 16)]);
        DECODED.with(|n| n.set(0));
        let ds = lazy.read_window(Window::new(4, 0, 8, 4), &WindowOptions { bands: vec![2], overview: Some(0) }).unwrap();
        assert_eq!(DECODED.with(|n| n.get()), 2);
        assert_eq!(ds.raster.data.to_f64_vec(), expected(0, 4, 0, 8, 4)[32..64].iter().map(|&v| f64::from(v)).collect::<Vec<_>>());
        // By the subdataset name GDAL gives the table.
        DECODED.with(|n| n.set(0));
        let mut lazy = LazyRaster::open(&format!("GPKG:{}:rgb", path.display())).unwrap();
        let ds = lazy.read_window(Window::new(20, 4, 8, 8), &WindowOptions::default()).unwrap();
        assert_eq!(DECODED.with(|n| n.get()), 4);
        assert_eq!(ds.raster.data.to_f64_vec(), expected(1, 20, 4, 8, 8).into_iter().map(f64::from).collect::<Vec<_>>());
        assert_eq!(lazy.overviews(), vec![(16, 16)]);
    }

    /// A GeoPackage of 3-band noise tile pyramids named `names`, each of 32 x 32 tiles of 16 x 16
    /// pixels at zoom level 1 and 16 x 16 at zoom level 0: the index on a table's tile keys has
    /// interior pages, and the file is larger than the size a remote file is read whole up to.
    #[cfg(remote)]
    fn noise_pyramids(names: &[&str]) -> Vec<u8> {
        let noise = |z: i64, x: i64, y: i64, b: i64| ((x * 7919 + y * 104_729 + b * 31 + z * 977) ^ (x * y)) as u8;
        let mut builder = super::super::vector::geopackage::Builder::new();
        let extent = [0., 0., 512., 512.];
        for name in names {
            let mut tiles = Vec::new();
            for (z, n) in [(0, 16), (1, 32)] {
                for r in 0..n {
                    for c in 0..n {
                        let rgb: Vec<u8> =
                            (0..16 * 16).flat_map(|i| (0..3).map(move |b| noise(z, c * 16 + i % 16, r * 16 + i / 16, b))).collect();
                        tiles.push((z, c, r, encode_png(16, 16, 3, false, &rgb).unwrap()));
                    }
                }
            }
            builder
                .add_tiles(name, "tiles", 0, extent, extent, &[(0, 16, 16, 16, 16, 2., 2.), (1, 32, 32, 16, 16, 1., 1.)], tiles)
                .unwrap();
            builder.add_metadata(
                name,
                r#"<GDALMultiDomainMetadata><Metadata domain="IMAGE_STRUCTURE"><MDI key="BAND_COUNT">3</MDI></Metadata></GDALMultiDomainMetadata>"#
                    .to_string(),
            );
        }
        builder.finish().unwrap()
    }

    /// `info` of a raster-only GeoPackage, opened by window, gives the statistics, histogram and
    /// nodata of the raster read whole.
    #[cfg(remote)]
    #[test]
    fn info_statistics_equal_those_of_the_raster_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rgb.gpkg");
        std::fs::write(&path, noise_pyramids(&["rgb"])).unwrap();
        let path = path.to_str().unwrap();
        let options = crate::info::InfoOptions { statistics: true, histogram: true };
        let crate::info::Info::Raster(lazy) = crate::info::info_path(path, &options).unwrap() else { panic!("a raster") };
        let crate::info::Info::Raster(whole) = crate::info::info(&crate::open(path).unwrap(), &options) else { panic!("a raster") };
        assert_eq!(lazy.bands.len(), 3);
        for (l, w) in lazy.bands.iter().zip(&whole.bands) {
            assert!(l.statistics.is_some() && l.histogram.is_some());
            assert_eq!(format!("{:?}", (&l.statistics, &l.histogram, l.nodata)), format!("{:?}", (&w.statistics, &w.histogram, w.nodata)));
        }
    }

    /// `info` refuses a tile pyramid whose declared size an open refuses (`TERRIO_MAX_BANDS`), as it
    /// refuses the other rasters it opens by window.
    #[cfg(remote)]
    #[test]
    fn info_refuses_a_pyramid_beyond_the_declared_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rgb.gpkg");
        std::fs::write(&path, noise_pyramids(&["rgb"])).unwrap();
        let path = path.to_str().unwrap();
        assert!(crate::info::info_path(path, &Default::default()).is_ok());
        let refused =
            crate::config::with_options(&[(crate::declared::MAX_BANDS_OPTION, "1")], || crate::info::info_path(path, &Default::default()));
        assert!(refused.is_err_and(|e| e.to_string().contains("TERRIO_MAX_BANDS")));
    }

    /// A tile table whose only index goes on past the keys (a covering index that holds the tile
    /// data) is read at a URL as a table without one: the descent of such an index reads the tiles'
    /// pages with the keys. The same file on disk is read through it as before.
    #[cfg(remote)]
    #[test]
    fn a_covering_index_is_not_descended_over_the_network() {
        use super::super::vector::sqlite as writer;
        let _serial = crate::http::cache_test_guard();
        let bytes = noise_pyramids(&["rgb"]);
        let db = Db::new(bytes).unwrap();
        let convert = |v: Value| match v {
            Value::Null => writer::Value::Null,
            Value::Int(v) => writer::Value::Int(v),
            Value::Real(v) => writer::Value::Real(v),
            Value::Text(v) => writer::Value::Text(v),
            Value::Blob(v) => writer::Value::Blob(v),
        };
        let tables: Vec<_> = db
            .schema()
            .unwrap()
            .into_iter()
            .filter(|e| e.0 == "table")
            .map(|e| {
                let tiles = e.1 == "rgb";
                let sql = if tiles { e.4.replace(",UNIQUE (zoom_level, tile_column, tile_row)", "") } else { e.4.clone() };
                assert!(!tiles || sql != e.4, "the tile table's constraint is dropped");
                writer::Table {
                    rows: db.stored_rows(e.3).unwrap().into_iter().map(|(id, row)| (id, row.into_iter().map(convert).collect())).collect(),
                    autoindexes: if tiles { Vec::new() } else { super::super::sqlite::autoindex_columns(&e.4) },
                    name: e.1,
                    sql,
                }
            })
            .collect();
        let cover = writer::Index {
            name: "rgb_cover".into(),
            table: "rgb".into(),
            sql: "CREATE UNIQUE INDEX rgb_cover ON rgb (zoom_level, tile_column, tile_row, tile_data)".into(),
            columns: vec![1, 2, 3, 4],
        };
        let bytes = writer::write_database_with_indexes(&tables, &[cover], &[], 10400, 0x47504b47).unwrap();
        assert!(bytes.len() as u64 > WHOLE_DOWNLOAD);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("cover.gpkg");
        std::fs::write(&local, &bytes).unwrap();
        let mut lazy = LazyRaster::open(local.to_str().unwrap()).unwrap();
        let window = Window::new(100, 130, 150, 90);
        assert_eq!(lazy.read_window(window, &WindowOptions::default()).unwrap().raster.bands, 3);
        let (base, _) = crate::http::test_server(bytes);
        assert!(open_lazy(&format!("{base}/cover.gpkg")).is_none(), "read whole, as before");
    }

    /// A remote GeoPackage names itself without its query (a signed URL carries credentials) in
    /// what `info` lists and in errors, and one from a server that ignores ranges is left to the whole
    /// download, which refuses it for a file this large as before.
    #[cfg(remote)]
    #[test]
    fn a_remote_geopackage_hides_its_query_and_takes_a_server_without_ranges() {
        let _serial = crate::http::cache_test_guard();
        let bytes = noise_pyramids(&["rgb", "other"]);
        let (base, _) = crate::http::test_server(bytes.clone());
        let url = format!("{base}/pyramid.gpkg?sig=SECRET");
        let info = crate::info::info_path(&url, &Default::default()).unwrap();
        let crate::info::Info::Raster(info) = info else { panic!("a raster") };
        assert_eq!(info.subdatasets.len(), 2);
        let listed = format!("{:?}", info.subdatasets);
        assert!(!listed.contains("SECRET"), "{listed}");
        let e = LazyRaster::open(&format!("GPKG:{url}:missing")).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("no raster table 'missing'") && !e.contains("SECRET"), "{e}");
        let (served, _) = crate::http::tests::serve(bytes, crate::http::tests::Mode::NoRanges);
        let url = served.replace("/data", "/pyramid.gpkg");
        // Left to the whole download, which refuses such a server for a file this large as it did.
        assert!(open_lazy(&url).is_none());
        let e = LazyRaster::open(&url).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("range downloading not supported"), "{e}");
    }

    /// A tile pyramid at a URL is read by range requests, with the pixels of the same file on disk:
    /// a window, an overview, a whole level and `info` fetch part of the file, in few requests, and
    /// never the file whole.
    #[cfg(remote)]
    #[test]
    fn remote_tile_pyramids_are_read_by_range() {
        // Its requests and the process-wide cache are its own for the test's length.
        let _serial = crate::http::cache_test_guard();
        let bytes = noise_pyramids(&["rgb"]);
        let size = bytes.len();
        // The index on the tiles' keys has interior pages, which the walks of its descents cross.
        let db = Db::new(bytes.clone()).unwrap();
        let root = db.schema().unwrap().into_iter().find(|e| e.0 == "index" && e.2 == "rgb").unwrap().3;
        let page = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
        assert_eq!(bytes[(root as usize - 1) * page], 0x02, "an interior index page");
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("pyramid.gpkg").to_str().unwrap().to_string();
        std::fs::write(&local, &bytes).unwrap();
        let (base, seen) = crate::http::test_server(bytes);
        let url = format!("{base}/pyramid.gpkg");
        // (requests, bytes) since the last call.
        let fetched = || {
            let ranges = std::mem::take(&mut *seen.lock().unwrap());
            let bytes = ranges
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().expect("a range request").strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap()
                })
                .sum::<usize>();
            (ranges.len(), bytes)
        };
        let mut want = LazyRaster::open(&local).unwrap();
        let mut got = LazyRaster::open(&url).unwrap();
        let (requests, bytes) = fetched();
        assert!(requests <= 6 && bytes * 8 < size, "the open took {requests} requests and {bytes} of {size} bytes");
        assert_eq!(got.overviews(), want.overviews());
        // Three tiles across and two down at full resolution, then the same pixels of an overview,
        // then a band of the first tile row.
        for (window, options) in [
            (Window::new(100, 130, 150, 90), WindowOptions::default()),
            (Window::new(20, 40, 150, 100), WindowOptions { bands: vec![], overview: Some(0) }),
            (Window::new(0, 0, 512, 40), WindowOptions { bands: vec![2], overview: None }),
        ] {
            let (a, b) = (want.read_window(window, &options).unwrap(), got.read_window(window, &options).unwrap());
            assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{window:?}");
            assert_eq!((a.geo_transform(), a.nodata()), (b.geo_transform(), b.nodata()));
            let (requests, bytes) = fetched();
            assert!(requests <= 12 && bytes * 5 < size, "{window:?}: {requests} requests and {bytes} of {size} bytes");
        }
        // A whole level, as the file on disk gives it.
        assert_eq!(want.read().unwrap().raster.data.to_f64_vec(), got.read().unwrap().raster.data.to_f64_vec());
        let (_, bytes) = fetched();
        assert!(bytes < size + size / 8, "a whole level fetched {bytes} of {size} bytes");
        // `info` reads the tables alone.
        let options = crate::info::InfoOptions::default();
        let (want_info, got_info) = (crate::info::info_path(&local, &options).unwrap(), crate::info::info_path(&url, &options).unwrap());
        let (crate::info::Info::Raster(want_info), crate::info::Info::Raster(got_info)) = (want_info, got_info) else { panic!("rasters") };
        assert_eq!(
            (got_info.size, got_info.band_count, got_info.geo_transform),
            (want_info.size, want_info.band_count, want_info.geo_transform)
        );
        assert_eq!(got_info.overviews, want_info.overviews);
        let (requests, bytes) = fetched();
        assert!(requests <= 3 && bytes * 8 < size, "info took {requests} requests and {bytes} of {size} bytes");
    }

    /// A GeoPackage with no raster table is not opened as a raster by `info` (an empty one is
    /// summarized as it was), and one at a URL, of more than the size read whole, is left to the
    /// whole download after its tables are read: no layer or table of it is an error here.
    #[test]
    fn a_geopackage_without_raster_tables_is_left_to_the_readers_it_had() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.gpkg");
        std::fs::write(&empty, crate::drivers::vector::geopackage::to_bytes(&[]).unwrap()).unwrap();
        let empty = empty.to_str().unwrap();
        assert!(info_lazy(empty).is_none(), "an empty file has no raster to describe");
        let info = crate::info::info_path(empty, &Default::default());
        assert!(matches!(info, Ok(crate::info::Info::Vector(_))), "{:?}", info.err());
        #[cfg(remote)]
        {
            let _serial = crate::http::cache_test_guard();
            let mut layer = crate::vector::Layer::new("points");
            layer.add_field(crate::vector::FieldDef::new("name", crate::vector::FieldType::Text));
            for i in 0..5000 {
                layer.push(crate::vector::Feature {
                    fid: i,
                    geometry: Some(crate::vector::Geometry::point(i as f64, 0.0)),
                    attributes: vec![crate::vector::FieldValue::Text(format!("row {i} {}", "x".repeat(100)))],
                });
            }
            let bytes = crate::drivers::vector::geopackage::to_bytes(&[layer]).unwrap();
            assert!(bytes.len() as u64 > WHOLE_DOWNLOAD);
            let (base, _) = crate::http::test_server(bytes);
            let url = format!("{base}/points.gpkg");
            assert!(open_lazy(&url).is_none(), "no raster table: read whole as before");
            assert!(info_lazy(&url).is_none(), "vector layers: summarized as vectors");
        }
    }

    /// Tiles are found alike by the index on their keys and by the keys listed without one.
    #[test]
    fn tile_rows_are_found_without_an_index() {
        let db = Db::new(pyramid(|rgb| encode_png(8, 8, 3, false, rgb).unwrap())).unwrap();
        let indexed = TileRows::new(&db, "rgb").unwrap();
        assert!(matches!(indexed.keys, TileKeys::Index(_)));
        let (root, sql) = db.table_root("rgb").unwrap();
        let scanned = TileRows { keys: TileRows::scan(&db, root, &sql, [1, 2, 3]).unwrap(), ..indexed };
        let indexed = TileRows::new(&db, "rgb").unwrap();
        for (z, c, r0, r1) in [(1, 1, 0, 3), (1, 0, 1, 2), (0, 1, 0, 0), (1, 5, 0, 3), (2, 0, 0, 3)] {
            assert_eq!(indexed.column(&db, z, c, r0, r1).unwrap(), scanned.column(&db, z, c, r0, r1).unwrap(), "{z} {c} {r0} {r1}");
        }
        assert_eq!(indexed.column(&db, 1, 1, 0, 3).unwrap().iter().map(|t| t.0).collect::<Vec<_>>(), vec![0, 2, 3]);
        for z in 0..3 {
            assert_eq!(indexed.has_zoom(&db, z).unwrap(), z < 2);
            assert_eq!(scanned.has_zoom(&db, z).unwrap(), z < 2);
        }
    }

    /// Reference: GDAL 3.13.3. Declared limits describe the returned bands, not unused tile channels.
    #[test]
    fn coverage_band_count_is_fixed_by_the_first_tile() {
        for first in [vec![7.], vec![7., 8., 9.]] {
            let bands = first.len();
            let mut tiles = Vec::new();
            for (col, values) in [first, if bands == 1 { vec![11., 12., 13.] } else { vec![11.] }].into_iter().enumerate() {
                let raster =
                    common::make_raster(1, 1, values.len(), RasterData::F32(values), common::NO_GEOTRANSFORM, Default::default(), None)
                        .unwrap();
                tiles.push((0, col as i64, 0, super::super::gtiff_write::encode(&raster, &Default::default()).unwrap()));
            }
            let mut builder = super::super::vector::geopackage::Builder::new();
            let extent = [0., 0., 2., 1.];
            let ids = builder.add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, 2, 1, 1, 1, 1., 1.)], tiles).unwrap();
            builder.add_coverage("grid", ("float", 1., 0., None), ids.into_iter().map(|id| (id, 1., 0., [None; 4])).collect());
            let db = Db::new(builder.finish().unwrap()).unwrap();
            let count = bands.to_string();
            let bytes = (2 * bands * 4).to_string();
            crate::config::with_options(&[("TERRIO_MAX_BANDS", &count), ("TERRIO_MAX_DECLARED_BYTES", &bytes)], || {
                let ds = read_db(&db, Some("grid"), Path::new("coverage.gpkg")).unwrap();
                assert_eq!(ds.raster.bands, bands);
                assert_eq!(ds.raster.data.to_f64_vec(), if bands == 1 { vec![7., 11.] } else { vec![7., 11., 8., 0., 9., 0.] });
            });
        }
    }

    /// Reference: GDAL 3.13.3. The Float64 grid and final typed array coexist on coverage reads.
    #[test]
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    fn coverage_working_grid_is_checked_even_without_tiles() {
        const CHILD: &str = "TERRIO_TEST_GPKG_WORKING_MEMORY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "drivers::gpkg::tests::coverage_working_grid_is_checked_even_without_tiles"])
                .env(CHILD, "1")
                .env_remove("TERRIO_MAX_DECLARED_BYTES")
                .env_remove("TERRIO_MAX_BANDS")
                .output()
                .unwrap();
            assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
            return;
        }
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: valid pointers; only this isolated child's usable-memory policy is constrained.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_RSS, &mut limit), 0);
            limit.rlim_cur = limit.rlim_max.min(128 << 20);
            assert_eq!(libc::setrlimit(libc::RLIMIT_RSS, &limit), 0);
        }
        let raster = common::make_raster(1, 1, 1, RasterData::F32(vec![7.]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let tile = super::super::gtiff_write::encode(&raster, &Default::default()).unwrap();
        for with_tile in [true, false] {
            for size in [1536, 5000] {
                let mut builder = super::super::vector::geopackage::Builder::new();
                let extent = [0., 0., size as f64, size as f64];
                let tiles = if with_tile { vec![(0, 0, 0, tile.clone())] } else { Vec::new() };
                let ids =
                    builder.add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, size, size, 1, 1, 1., 1.)], tiles).unwrap();
                builder.add_coverage("grid", ("float", 1., 0., None), ids.into_iter().map(|id| (id, 1., 0., [None; 4])).collect());
                let db = Db::new(builder.finish().unwrap()).unwrap();
                let result = read_db(&db, Some("grid"), Path::new("coverage.gpkg"));
                if size == 1536 {
                    let ds = result.unwrap();
                    let RasterData::F32(values) = ds.raster.data else { panic!("expected Float32 coverage") };
                    assert_eq!(values.len(), (size as usize).pow(2));
                    assert_eq!(values[0], if with_tile { 7. } else { 0. });
                    assert!(values[1..].iter().all(|&v| v == 0.));
                } else {
                    let result = result.map(|_| ());
                    assert!(matches!(result, Err(Error::ResourceLimit(_))), "with_tile={with_tile}: {result:?}");
                }
            }
        }
        // A tiny destination can still need a large decoded tile. Its Float32 buffer
        // alone fits this policy, but its simultaneous Float64 conversion does not.
        let tags = [
            (256u16, 4u16, 5000u32),
            (257, 4, 5000),
            (258, 3, 32),
            (259, 3, 1),
            (262, 3, 1),
            (273, 4, 8 + 2 + 10 * 12 + 4),
            (277, 3, 1),
            (278, 4, 5000),
            (279, 4, 100_000_000),
            (339, 3, 3),
        ];
        let mut tile = b"II*\0\x08\0\0\0".to_vec();
        tile.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for (tag, kind, value) in tags {
            tile.extend_from_slice(&tag.to_le_bytes());
            tile.extend_from_slice(&kind.to_le_bytes());
            tile.extend_from_slice(&1u32.to_le_bytes());
            tile.extend_from_slice(&value.to_le_bytes());
        }
        tile.extend_from_slice(&[0; 8]);
        assert!(tiff::decoder::Decoder::new(std::io::Cursor::new(&tile)).is_ok());
        let mut builder = super::super::vector::geopackage::Builder::new();
        let extent = [0., 0., 1., 1.];
        let ids =
            builder.add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, 1, 1, 1, 1, 1., 1.)], vec![(0, 0, 0, tile)]).unwrap();
        builder.add_coverage("grid", ("float", 1., 0., None), vec![(ids[0], 1., 0., [None; 4])]);
        let db = Db::new(builder.finish().unwrap()).unwrap();
        let result = read_db(&db, Some("grid"), Path::new("coverage.gpkg")).map(|_| ());
        assert!(matches!(result, Err(Error::ResourceLimit(_))), "{result:?}");
    }

    /// Reference: GDAL 3.13.3. A valid tile header supplies bands before corrupt pixels are decoded.
    #[test]
    fn coverage_band_limits_precede_corrupt_tile_pixels() {
        let raster =
            common::make_raster(1, 1, 3, RasterData::F32(vec![1., 2., 3.]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let mut tiff = super::super::gtiff_write::encode(&raster, &Default::default()).unwrap();
        assert_eq!(&tiff[..4], b"II*\0");
        let ifd = u32::from_le_bytes(tiff[4..8].try_into().unwrap()) as usize;
        let count = u16::from_le_bytes(tiff[ifd..ifd + 2].try_into().unwrap()) as usize;
        let entry = (0..count)
            .map(|i| ifd + 2 + i * 12)
            .find(|&i| matches!(u16::from_le_bytes(tiff[i..i + 2].try_into().unwrap()), 273 | 324))
            .unwrap();
        assert_eq!(u32::from_le_bytes(tiff[entry + 4..entry + 8].try_into().unwrap()), 1);
        let past_end = (tiff.len() as u32 + 1024).to_le_bytes();
        tiff[entry + 8..entry + 12].copy_from_slice(&past_end);
        assert!(tiff::decoder::Decoder::new(std::io::Cursor::new(&tiff)).is_ok());

        let rgb = encode_png(1, 1, 3, false, &[1, 2, 3]).unwrap();
        let mut palette = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut palette, 1, 1);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(vec![1, 2, 3]);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0]).unwrap();
            writer.finish().unwrap();
        }
        let corrupt_png = |mut bytes: Vec<u8>| {
            let idat = bytes.windows(4).position(|b| b == b"IDAT").unwrap();
            bytes[idat + 4] ^= 0xff;
            assert!(png::Decoder::new(std::io::Cursor::new(&bytes)).read_info().is_ok());
            bytes
        };
        for tile in [tiff, corrupt_png(rgb), corrupt_png(palette)] {
            let mut builder = super::super::vector::geopackage::Builder::new();
            let extent = [0., 0., 1024., 1024.];
            let ids = builder
                .add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, 1024, 1024, 1, 1, 1., 1.)], vec![(0, 0, 0, tile)])
                .unwrap();
            builder.add_coverage("grid", ("float", 1., 0., None), vec![(ids[0], 1., 0., [None; 4])]);
            let db = Db::new(builder.finish().unwrap()).unwrap();
            crate::config::with_options(&[("TERRIO_MAX_BANDS", ""), ("TERRIO_MAX_DECLARED_BYTES", "")], || {
                assert!(matches!(read_db(&db, Some("grid"), Path::new("coverage.gpkg")), Err(Error::InvalidData(_))));
                for (key, value) in [("TERRIO_MAX_BANDS", "1"), ("TERRIO_MAX_DECLARED_BYTES", "8388608")] {
                    crate::config::with_options(&[(key, value)], || {
                        let result = read_db(&db, Some("grid"), Path::new("coverage.gpkg")).map(|_| ());
                        assert!(matches!(&result, Err(Error::ResourceLimit(message)) if message.contains(key)), "{result:?}");
                    });
                }
            });
        }
    }

    /// Reference: GDAL 3.13.3. A coverage tile supplies the real count before the grid is allocated.
    #[test]
    fn coverage_limits_count_multiband_tiles_before_allocating_the_grid() {
        let raster =
            common::make_raster(1, 1, 3, RasterData::F32(vec![1., 2., 3.]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let tile = super::super::gtiff_write::encode(&raster, &Default::default()).unwrap();
        let mut builder = super::super::vector::geopackage::Builder::new();
        let extent = [0., 0., 1024., 1024.];
        let ids = builder
            .add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, 1024, 1024, 1, 1, 1., 1.)], vec![(0, 0, 0, tile)])
            .unwrap();
        builder.add_coverage("grid", ("float", 1., 0., None), vec![(ids[0], 1., 0., [None; 4])]);
        let db = Db::new(builder.finish().unwrap()).unwrap();
        for (key, value) in [("TERRIO_MAX_BANDS", "1"), ("TERRIO_MAX_DECLARED_BYTES", "8388608")] {
            crate::config::with_options(&[(key, value)], || {
                let result = read_db(&db, Some("grid"), Path::new("coverage.gpkg"));
                assert!(matches!(result, Err(Error::ResourceLimit(_))), "{result:?}");
            });
        }
    }

    #[test]
    fn optional_raster_metadata_distinguishes_absence_from_corrupt_records() {
        use super::super::vector::sqlite as writer;
        for (data_type, name) in
            [(DataType::U8, "gpkg_metadata"), (DataType::U8, "gpkg_metadata_reference"), (DataType::U16, "gpkg_2d_gridded_tile_ancillary")]
        {
            let cfg = crate::raster::RasterConfig { cols: 1, rows: 1, bands: 1, data_type, ..Default::default() };
            let raster = crate::raster::Raster::from_data_native(cfg, RasterData::from_f64_vec(data_type, vec![7.0])).unwrap();
            let bytes = to_bytes(&raster, Some(0.0), "grid", None).unwrap();
            let db = Db::new(bytes.clone()).unwrap();
            let control = read_db(&db, Some("grid"), Path::new("raster.gpkg")).unwrap();
            assert_eq!(control.raster.data.to_f64_vec(), vec![7.0]);
            let schema = db.schema().unwrap();
            let root = schema.iter().find(|e| e.0 == "table" && e.1 == name).unwrap().3;
            let stored = db.stored_rows(root).unwrap();
            assert!(!stored.is_empty(), "{name}");
            let convert = |v: Value| match v {
                Value::Null => writer::Value::Null,
                Value::Int(v) => writer::Value::Int(v),
                Value::Real(v) => writer::Value::Real(v),
                Value::Text(v) => writer::Value::Text(v),
                Value::Blob(v) => writer::Value::Blob(v),
            };
            let values = stored[0].1.clone().into_iter().map(convert).collect::<Vec<_>>();
            let record = writer::record(&values);
            assert!(record[0] < 128 && record[1] < 128);
            let at = bytes.windows(record.len()).position(|b| b == record).unwrap();
            let mut corrupt = bytes.clone();
            corrupt[at + 1] = 10; // Reserved serial type: the table exists but its record is malformed.
            assert!(read_db(&Db::new(corrupt).unwrap(), Some("grid"), Path::new("raster.gpkg")).is_err(), "{name}");
            // Rebuild the same image with only the optional table absent.
            let tables = schema
                .into_iter()
                .filter(|e| e.0 == "table" && e.1 != name)
                .map(|e| writer::Table {
                    rows: db.stored_rows(e.3).unwrap().into_iter().map(|(id, row)| (id, row.into_iter().map(convert).collect())).collect(),
                    autoindexes: super::super::sqlite::autoindex_columns(&e.4),
                    name: e.1,
                    sql: e.4,
                })
                .collect::<Vec<_>>();
            let absent = writer::write_database(&tables, &[], 10400, 0x47504b47).unwrap();
            let fallback = read_db(&Db::new(absent).unwrap(), Some("grid"), Path::new("raster.gpkg")).unwrap();
            if name == "gpkg_metadata" {
                assert_eq!(fallback.raster.bands, 4);
                assert_eq!(fallback.nodata(), None);
            } else {
                assert_eq!(fallback.raster.data.to_f64_vec(), vec![7.0]);
            }
        }
    }

    #[test]
    fn malformed_srs_records_do_not_silently_drop_raster_crs() {
        use super::super::vector::sqlite as writer;
        let values = vec![
            writer::Value::Int(4326),
            writer::Value::Text("EPSG".into()),
            writer::Value::Int(4326),
            writer::Value::Text("broken".into()),
        ];
        let record = writer::record(&values);
        let table = writer::Table {
            name: "gpkg_spatial_ref_sys".into(),
            sql: "CREATE TABLE gpkg_spatial_ref_sys(srs_id INTEGER,organization TEXT,organization_coordsys_id INTEGER,definition TEXT)"
                .into(),
            rows: vec![(1, values)],
            autoindexes: vec![],
        };
        let mut bytes = writer::write_database(&[table], &[], 0, 0).unwrap();
        let at = bytes.windows(record.len()).position(|b| b == record).unwrap();
        bytes[at + record[0] as usize - 1] += 2;
        assert!(crs_for_srs(&Db::new(bytes).unwrap(), 4326).is_err());
        let absent = Db::new(writer::write_database(&[], &[], 0, 0).unwrap()).unwrap();
        assert!(crs_for_srs(&absent, 4326).unwrap().is_none());
    }

    #[test]
    fn layers_and_rasters_in_one_file() {
        let mut layer = crate::vector::Layer::new("points").with_epsg(4326);
        layer.add_feature(Some(crate::vector::Geometry::point(1.0, 2.0)), &[]).unwrap();
        let cfg =
            crate::raster::RasterConfig { cols: 300, rows: 2, bands: 1, data_type: DataType::U16, cell_size: 0.5, ..Default::default() };
        let data = RasterData::from_f64_vec(DataType::U16, (0..600).map(f64::from).collect());
        let raster = crate::raster::Raster::from_data_native(cfg, data).unwrap();
        let mut b = crate::drivers::vector::geopackage::Builder::new();
        b.add_layer(&layer).unwrap();
        add_raster(&mut b, &raster, None, "grid", None).unwrap();
        let bytes = b.finish().unwrap();
        let db = Db::new(bytes.clone()).unwrap();
        let (layers, rasters) = crate::drivers::vector::gpkg_read::contents(&db).unwrap();
        assert_eq!((layers.len(), rasters.len()), (1, 1));
        // Opens as its layers; the raster by its table.
        let crate::Dataset::Vector(v) = open_bytes(bytes.clone(), "m.gpkg", &Default::default()).unwrap() else { panic!() };
        assert_eq!(v.layers[0].name, "points");
        let r = read_bytes(bytes, Some("grid"), None).unwrap();
        assert_eq!((r.raster.cols, r.raster.rows, r.raster.data_type), (300, 2, DataType::U16));
        assert_eq!(r.raster.data.to_f64_vec(), raster.data.to_f64_vec());
        assert_eq!(parse_subdataset("GPKG:C:\\x.gpkg:grid"), Some(("C:\\x.gpkg".into(), "grid".into())));
    }

    /// A 2 x 2 Byte raster to write.
    fn small_raster() -> crate::raster::Raster {
        let cfg = crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U8, cell_size: 1.0, ..Default::default() };
        crate::raster::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::U8, vec![1.0, 2.0, 3.0, 4.0])).unwrap()
    }

    /// A GeoPackage on disk holding one point layer for each of `names`.
    fn write_layers(path: &Path, names: &[&str]) {
        let mut b = crate::drivers::vector::geopackage::Builder::new();
        for name in names {
            let mut layer = crate::vector::Layer::new(*name).with_epsg(4326);
            layer.add_feature(Some(crate::vector::Geometry::point(1.0, 2.0)), &[]).unwrap();
            b.add_layer(&layer).unwrap();
        }
        std::fs::write(path, b.finish().unwrap()).unwrap();
    }

    #[test]
    fn writing_a_raster_over_a_geopackage_of_layers_warns_with_their_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.gpkg");
        write_layers(&path, &["zones", "roads"]);
        let _ = crate::warnings::take();
        write(&small_raster(), None, &path, None, None).unwrap();
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("data.gpkg") && warnings[0].contains("zones") && warnings[0].contains("roads"), "{warnings:?}");
        // The file is replaced all the same.
        let (layers, rasters) = crate::drivers::vector::gpkg_read::contents(&Db::open(&path).unwrap()).unwrap();
        assert_eq!((layers.len(), rasters.len()), (0, 1));
    }

    #[test]
    fn a_vector_layer_named_like_the_raster_table_is_a_layer_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zones.gpkg");
        write_layers(&path, &["zones"]);
        let _ = crate::warnings::take();
        write(&small_raster(), None, &path, None, None).unwrap();
        let warnings = crate::warnings::take();
        assert!(warnings.len() == 1 && warnings[0].contains("dropping zones"), "{warnings:?}");
    }

    /// The reader leaves out contents that are not tables, such as views; they are lost all the same.
    #[test]
    fn contents_the_reader_leaves_out_are_layers_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.gpkg");
        write_layers(&path, &["zones"]);
        // The schema's entry for "zones" (its type, name and table) stops being a table's.
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.windows(15).position(|w| w == b"tablezoneszones").unwrap();
        bytes[at..at + 5].copy_from_slice(b"other");
        std::fs::write(&path, bytes).unwrap();
        assert!(crate::drivers::vector::gpkg_read::contents(&Db::open(&path).unwrap()).unwrap().0.is_empty());
        let _ = crate::warnings::take();
        write(&small_raster(), None, &path, None, None).unwrap();
        let warnings = crate::warnings::take();
        assert!(warnings.len() == 1 && warnings[0].contains("dropping zones"), "{warnings:?}");
    }

    #[test]
    fn a_write_that_fails_leaves_the_file_and_warns_of_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.gpkg");
        write_layers(&path, &["zones"]);
        let before = std::fs::read(&path).unwrap();
        let _ = crate::warnings::take();
        fn refused(_: &Path, _: &[u8]) -> std::io::Result<()> {
            Err(std::io::Error::other("refused"))
        }
        assert!(replace_file(&path, "data", b"new", refused).is_err());
        assert_eq!(crate::warnings::take(), Vec::<String>::new());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn the_warning_for_replaced_layers_lists_a_few_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.gpkg");
        let names: Vec<String> = (0..15).map(|i| format!("layer{i:02}")).collect();
        write_layers(&path, &names.iter().map(String::as_str).collect::<Vec<_>>());
        let _ = crate::warnings::take();
        write(&small_raster(), None, &path, None, None).unwrap();
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("layer00") && warnings[0].contains("layer09") && !warnings[0].contains("layer10"), "{warnings:?}");
        assert!(warnings[0].contains("5 more"), "{warnings:?}");
    }

    #[test]
    fn writing_a_raster_over_nothing_to_lose_does_not_warn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.gpkg");
        let _ = crate::warnings::take();
        // A new file, then the same raster table again, then an empty file and one that is no
        // GeoPackage.
        write(&small_raster(), None, &path, None, None).unwrap();
        write(&small_raster(), None, &path, None, None).unwrap();
        for content in [&b""[..], b"not a database"] {
            std::fs::write(&path, content).unwrap();
            write(&small_raster(), None, &path, None, None).unwrap();
        }
        assert_eq!(crate::warnings::take(), Vec::<String>::new());
    }

    /// `skip_features` and `max_features` keep that range of each layer's features, or of the
    /// layer named, in the table's order, counted after the spatial filter when there is one
    /// (#790): for a file, an archive member and bytes, as `memory::open_vector_bytes` and the
    /// in-memory codecs read them.
    #[test]
    fn a_feature_range_keeps_those_features_of_each_layer() {
        use std::io::Write as _;
        let points = |name: &str, n: u32| {
            let mut layer = crate::vector::Layer::new(name).with_epsg(4326);
            for i in 0..n {
                layer.add_feature(Some(crate::vector::Geometry::point(f64::from(i), 0.0)), &[]).unwrap();
            }
            layer
        };
        let mut b = crate::drivers::vector::geopackage::Builder::new();
        b.add_layer(&points("five", 5)).unwrap();
        b.add_layer(&points("three", 3)).unwrap();
        let bytes = b.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("points.gpkg");
        std::fs::write(&path, &bytes).unwrap();
        let path = path.to_str().unwrap();
        let archive = dir.path().join("points.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file("points.gpkg", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&bytes).unwrap();
        zip.finish().unwrap();
        let member = format!("/vsizip/{}/points.gpkg", archive.to_str().unwrap());
        // The x of each layer's points.
        let xs = |layers: &[crate::vector::Layer]| {
            let x = |f: &crate::vector::Feature| match &f.geometry {
                Some(crate::vector::Geometry::Point(c)) => c.x,
                other => panic!("not a point: {other:?}"),
            };
            layers.iter().map(|l| (l.name.clone(), l.features.iter().map(x).collect::<Vec<_>>())).collect::<Vec<_>>()
        };
        let vector = |d: crate::Dataset| match d {
            crate::Dataset::Vector(v) => xs(&v.layers),
            crate::Dataset::Raster(_) => panic!("a raster"),
        };
        type Read<'a> = &'a dyn Fn(&crate::VectorOpenOptions) -> Vec<(String, Vec<f64>)>;
        let reads: [(&str, Read); 5] = [
            ("a file", &|o: &crate::VectorOpenOptions| xs(&crate::open_vector(path, o).unwrap().layers)),
            ("an archive member", &|o: &crate::VectorOpenOptions| xs(&crate::open_vector(&member, o).unwrap().layers)),
            ("open_vector_bytes", &|o: &crate::VectorOpenOptions| {
                xs(&crate::memory::open_vector_bytes(bytes.clone(), "points.gpkg", o).unwrap().layers)
            }),
            ("the in-memory codecs", &|o: &crate::VectorOpenOptions| {
                vector(crate::memory::codec::open(bytes.clone(), "points.gpkg", o).unwrap())
            }),
            ("open_bytes", &|o: &crate::VectorOpenOptions| vector(open_bytes(bytes.clone(), "points.gpkg", o).unwrap())),
        ];
        // (layers named, skip_features, max_features, spatial_filter) and the x each layer read
        // keeps.
        type Case = (&'static [&'static str], usize, Option<usize>, Option<crate::drivers::vector::gpkg_read::Rect>, Kept);
        type Kept = &'static [(&'static str, &'static [f64])];
        let middle = Some((0.5, -1.0, 3.5, 1.0));
        let cases: [Case; 9] = [
            (&[], 1, Some(2), None, &[("five", &[1.0, 2.0]), ("three", &[1.0, 2.0])]),
            (&[], 4, None, None, &[("five", &[4.0]), ("three", &[])]),
            (&[], 0, Some(1), None, &[("five", &[0.0]), ("three", &[0.0])]),
            (&[], 5, None, None, &[("five", &[]), ("three", &[])]),
            (&[], 0, None, None, &[("five", &[0.0, 1.0, 2.0, 3.0, 4.0]), ("three", &[0.0, 1.0, 2.0])]),
            (&[], 0, None, middle, &[("five", &[1.0, 2.0, 3.0]), ("three", &[1.0, 2.0])]),
            (&[], 1, Some(1), middle, &[("five", &[2.0]), ("three", &[2.0])]),
            (&[], 0, Some(1), middle, &[("five", &[1.0]), ("three", &[1.0])]),
            (&["three"], 1, Some(1), None, &[("three", &[1.0])]),
        ];
        let (mut got, mut want) = (Vec::new(), Vec::new());
        for (entry, read) in reads {
            for (layers, skip_features, max_features, spatial_filter, kept) in cases {
                let layers: Vec<String> = layers.iter().map(|l| l.to_string()).collect();
                let options =
                    crate::VectorOpenOptions { layers: layers.clone(), skip_features, max_features, spatial_filter, ..Default::default() };
                let case = (entry, layers, skip_features, max_features, spatial_filter.is_some());
                got.push((case.clone(), read(&options)));
                want.push((case, kept.iter().map(|(l, x)| (l.to_string(), x.to_vec())).collect::<Vec<_>>()));
            }
        }
        assert_eq!(got, want);
    }

    #[test]
    fn out_of_range_tile_coordinates_and_invalid_tile_sizes() {
        let valid_raster =
            common::make_raster(1, 1, 1, RasterData::F32(vec![7.]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let valid_tile = super::super::gtiff_write::encode(&valid_raster, &Default::default()).unwrap();
        let far_raster =
            common::make_raster(1, 1, 1, RasterData::F32(vec![99.]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        let far_tile = super::super::gtiff_write::encode(&far_raster, &Default::default()).unwrap();

        // A tile whose column * tile_width would overflow i64 is computed in i128 and skipped by
        // the output bounds check instead of panicking or wrapping.
        let mut builder = super::super::vector::geopackage::Builder::new();
        let extent = [0., 0., 1., 1.];
        let tiles = vec![(0, 0, 0, valid_tile.clone()), (0, (i64::MAX / 256) + 1, 0, far_tile)];
        let ids = builder.add_tiles("grid", "2d-gridded-coverage", 0, extent, extent, &[(0, 1, 1, 256, 256, 1., 1.)], tiles).unwrap();
        builder.add_coverage("grid", ("float", 1., 0., None), ids.into_iter().map(|id| (id, 1., 0., [None; 4])).collect());
        let db = Db::new(builder.finish().unwrap()).unwrap();
        let ds = read_db(&db, Some("grid"), Path::new("overflow.gpkg")).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![7.0]);

        // Zero or negative tile dimensions in gpkg_tile_matrix are rejected.
        for (tw, th) in [(0, 256), (256, -1)] {
            let mut builder = super::super::vector::geopackage::Builder::new();
            let ids = builder
                .add_tiles(
                    "grid",
                    "2d-gridded-coverage",
                    0,
                    extent,
                    extent,
                    &[(0, 1, 1, tw, th, 1., 1.)],
                    vec![(0, 0, 0, valid_tile.clone())],
                )
                .unwrap();
            builder.add_coverage("grid", ("float", 1., 0., None), ids.into_iter().map(|id| (id, 1., 0., [None; 4])).collect());
            let db = Db::new(builder.finish().unwrap()).unwrap();
            let err = read_db(&db, Some("grid"), Path::new("bad_tile_size.gpkg")).unwrap_err();
            assert!(matches!(err, Error::InvalidData(_)), "({tw}, {th}): expected InvalidData, got: {err:?}");
        }
    }

    /// The pixels no tile covers hold band 1's nodata value as GDAL 3.13.3 converts it to a byte
    /// (rounded and clamped), the GeoPackage's or, when it records none, the `.aux.xml`'s, whole
    /// (by file and subdataset name) and by window. The nodata value is reported as written.
    #[test]
    fn missing_tiles_hold_the_nodata_value_as_gdal_converts_it() {
        let dir = tempfile::tempdir().unwrap();
        let png = |rgb: &[u8]| encode_png(8, 8, 3, false, rgb).unwrap();
        // (NODATA_VALUE, the sidecar's nodata, the nodata reported, the fill)
        let cases = [
            (Some("0.5"), None, Some(0.5), 1u8),
            (Some("256"), None, Some(256.), 255),
            (Some("-1"), None, Some(-1.), 0),
            (Some("7"), Some(9), Some(7.), 7),
            (None, Some(9), Some(9.), 9),
            (None, None, None, 0),
        ];
        for (i, (recorded, sidecar, nodata, fill)) in cases.into_iter().enumerate() {
            let path = dir.path().join(format!("{i}.gpkg"));
            let recorded = recorded.map(|v| format!(r#"<MDI key="NODATA_VALUE">{v}</MDI>"#)).unwrap_or_default();
            std::fs::write(&path, pyramid_with(png, &format!(r#"<MDI key="BAND_COUNT">3</MDI>{recorded}"#))).unwrap();
            if let Some(v) = sidecar {
                let xml = format!(r#"<PAMDataset><PAMRasterBand band="1"><NoDataValue>{v}</NoDataValue></PAMRasterBand></PAMDataset>"#);
                std::fs::write(format!("{}.aux.xml", path.display()), xml).unwrap();
            }
            let path = path.to_str().unwrap();
            let whole = crate::open_raster(path).unwrap();
            // The missing tile (1, 1).
            let window = LazyRaster::open(path).unwrap().read_window(Window::new(8, 8, 8, 8), &WindowOptions::default()).unwrap();
            // Whole by the subdataset name GDAL gives the table too.
            let table = crate::open_raster(&format!("GPKG:{path}:rgb")).unwrap();
            assert_eq!((whole.nodata(), window.nodata(), table.nodata()), (nodata, nodata, nodata), "case {i}");
            assert_eq!(whole.raster.data.to_f64_vec()[8 * 32 + 8], f64::from(fill), "case {i}");
            assert_eq!(table.raster.data.to_f64_vec()[8 * 32 + 8], f64::from(fill), "case {i}");
            assert_eq!(window.raster.data.to_f64_vec(), vec![f64::from(fill); 3 * 64], "case {i}");
        }
    }

    /// `read_db` takes no `.aux.xml` beside the name it is given (a label of bytes held in memory,
    /// for `check`): the pixels no tile covers hold the GeoPackage's own nodata value, or 0.
    #[test]
    fn read_db_ignores_a_sidecar_beside_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("label.gpkg");
        let xml = r#"<PAMDataset><PAMRasterBand band="1"><NoDataValue>9</NoDataValue></PAMRasterBand></PAMDataset>"#;
        std::fs::write(format!("{}.aux.xml", path.display()), xml).unwrap();
        let db = Db::new(pyramid_with(|rgb| encode_png(8, 8, 3, false, rgb).unwrap(), r#"<MDI key="BAND_COUNT">3</MDI>"#)).unwrap();
        let ds = read_db(&db, None, &path).unwrap();
        assert_eq!((ds.nodata(), ds.raster.data.to_f64_vec()[8 * 32 + 8]), (None, 0.0));
    }

    /// Of the lower zoom levels that have tiles, the overviews stop after the first smaller than a
    /// tile both ways, as in GDAL 3.13.3 (read-only opens): of 16, 8, 4 and 2 pixels with 8 x 8
    /// tiles, the 2-pixel level is not one.
    #[test]
    fn overviews_stop_after_the_first_smaller_than_a_tile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.gpkg");
        let tile = encode_png(8, 8, 3, false, &[0; 192]).unwrap();
        // Zoom levels 0 to 4, of 2 to 32 pixels: 16 to 1 units a pixel.
        let matrices: Vec<_> = (0..5)
            .map(|z| (z, [1, 1, 1, 2, 4][z as usize], [1, 1, 1, 2, 4][z as usize], 8, 8, f64::from(16 >> z), f64::from(16 >> z)))
            .collect();
        let tiles = (0..5).map(|z| (z, 0, 0, tile.clone())).collect();
        let mut builder = super::super::vector::geopackage::Builder::new();
        builder.add_tiles("rgb", "tiles", 0, [0., 0., 32., 32.], [0., 0., 32., 32.], &matrices, tiles).unwrap();
        std::fs::write(&path, builder.finish().unwrap()).unwrap();
        let lazy = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!((lazy.width(), lazy.overviews()), (32, vec![(16, 16), (8, 8), (4, 4)]));
    }

    /// A window of a tile pyramid is checked against the memory the process can use before it is
    /// filled with the nodata value, even where no tile covers it (as the grid was before reads
    /// went by window).
    #[test]
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    fn pyramid_window_is_checked_before_it_is_filled() {
        const CHILD: &str = "TERRIO_TEST_GPKG_PYRAMID_MEMORY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "drivers::gpkg::tests::pyramid_window_is_checked_before_it_is_filled"])
                .env(CHILD, "1")
                .env_remove("TERRIO_MAX_DECLARED_BYTES")
                .env_remove("TERRIO_MAX_BANDS")
                .output()
                .unwrap();
            assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
            return;
        }
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: valid pointers; only this isolated child's usable-memory policy is constrained.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_RSS, &mut limit), 0);
            limit.rlim_cur = limit.rlim_max.min(128 << 20);
            assert_eq!(libc::setrlimit(libc::RLIMIT_RSS, &limit), 0);
        }
        // RGBA without tiles, nodata 7: 4 MB, then 144 MB.
        for size in [1000i64, 6000] {
            let mut builder = super::super::vector::geopackage::Builder::new();
            let extent = [0., 0., size as f64, size as f64];
            builder.add_tiles("rgba", "tiles", 0, extent, extent, &[(0, 1, 1, size, size, 1., 1.)], Vec::new()).unwrap();
            let md = r#"<GDALMultiDomainMetadata><Metadata domain="IMAGE_STRUCTURE"><MDI key="NODATA_VALUE">7</MDI></Metadata></GDALMultiDomainMetadata>"#;
            builder.add_metadata("rgba", md.into());
            let db = Db::new(builder.finish().unwrap()).unwrap();
            let result = read_db(&db, None, Path::new("empty.gpkg"));
            if size == 1000 {
                let RasterData::U8(values) = result.unwrap().raster.data else { panic!("expected Byte samples") };
                assert!(values.len() == 4_000_000 && values.iter().all(|&v| v == 7));
            } else {
                let result = result.map(|_| ());
                assert!(matches!(result, Err(Error::ResourceLimit(_))), "{result:?}");
            }
        }
    }

    /// A GeoTIFF named `.gpkg` opens by window as a GeoTIFF, as GDAL identifies a file by its
    /// content; a `GPKG:` name is a GeoPackage's whatever the file holds.
    #[test]
    fn a_geotiff_named_gpkg_opens_by_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scene.gpkg");
        let raster = common::make_raster(2, 1, 1, RasterData::U8(vec![3, 4]), common::NO_GEOTRANSFORM, Default::default(), None).unwrap();
        std::fs::write(&path, super::super::gtiff_write::encode(&raster, &Default::default()).unwrap()).unwrap();
        let ds = LazyRaster::open(path.to_str().unwrap()).unwrap().read().unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), [3., 4.]);
        assert!(LazyRaster::open(&format!("GPKG:{}:t", path.display())).is_err());
    }
}
