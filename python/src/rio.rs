//! Helpers for `terrio.rio`, the rasterio-compatible API: the raw tags of a TIFF's images, CRS
//! details, and the output grid GDAL suggests for a reprojection.

use crate::Detach;
use crate::raster::GcpTuple;
use crate::{PyResultExt, invalid};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use std::io::{Read, Seek, SeekFrom};
use terrio::crs::SpatialRef;
use terrio::vfs::Location;

/// Registers the functions in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(resampled_region, m)?)?;
    m.add_function(wrap_pyfunction!(resampled_read, m)?)?;
    m.add_function(wrap_pyfunction!(tiff_tags, m)?)?;
    m.add_function(wrap_pyfunction!(tiff_infers_cog_layout, m)?)?;
    m.add_function(wrap_pyfunction!(gdal_compat, m)?)?;
    m.add_function(wrap_pyfunction!(crs_info, m)?)?;
    m.add_function(wrap_pyfunction!(crs_is_wkt, m)?)?;
    m.add_function(wrap_pyfunction!(proj_boolean_parameters, m)?)?;
    m.add_function(wrap_pyfunction!(crs_projjson, m)?)?;
    m.add_function(wrap_pyfunction!(crs_to_projjson, m)?)?;
    m.add_function(wrap_pyfunction!(crs_to_proj4, m)?)?;
    m.add_function(wrap_pyfunction!(crs_to_proj4_gdal, m)?)?;
    m.add_function(wrap_pyfunction!(crs_to_wkt1_strict, m)?)?;
    m.add_function(wrap_pyfunction!(crs_equals, m)?)?;
    m.add_function(wrap_pyfunction!(suggested_grid, m)?)?;
    m.add_function(wrap_pyfunction!(warped_vrt_type, m)?)?;
    m.add_function(wrap_pyfunction!(gcp_transform, m)?)?;
    m.add_function(wrap_pyfunction!(write_copy_vrt, m)?)?;
    m.add_class::<PyRpcTransformer>()?;
    Ok(())
}

/// The most images (IFDs) read.
const MAX_IFDS: usize = 512;
/// The largest tag value read, in bytes; larger values are skipped.
const MAX_VALUE: u64 = 1 << 22;
/// Tags whose values are not returned: the chunk offsets and byte counts.
const SKIPPED: [u16; 4] = [273, 279, 324, 325];

/// A tag's values.
enum TagValue {
    Ints(Vec<i64>),
    Floats(Vec<f64>),
    Ascii(String),
    Bytes(Vec<u8>),
}

/// The tags of each image of a TIFF.
type Ifds = Vec<Vec<(u16, TagValue)>>;

/// Reads the tags of every image of a TIFF stream. `None` when the stream is not a TIFF.
fn read_ifds<R: Read + Seek>(f: &mut R) -> std::io::Result<Option<Ifds>> {
    let mut header = [0u8; 16];
    f.seek(SeekFrom::Start(0))?;
    if f.read(&mut header[..8])? < 8 {
        return Ok(None);
    }
    let le = match &header[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Ok(None),
    };
    let rd = Reader { le };
    let big = match rd.u16(&header[2..4]) {
        42 => false,
        43 => true,
        _ => return Ok(None),
    };
    let mut next = if big {
        f.read_exact(&mut header[8..16])?;
        rd.u64(&header[8..16])
    } else {
        rd.u32(&header[4..8]) as u64
    };
    // GDAL's structural metadata (COGs), right after the header.
    let ghost = read_ghost(f, if big { 16 } else { 8 })?;
    let mut seen = Vec::new();
    let mut out: Ifds = Vec::new();
    while next != 0 && seen.len() < MAX_IFDS && !seen.contains(&next) {
        seen.push(next);
        f.seek(SeekFrom::Start(next))?;
        let count = if big {
            let mut b = [0u8; 8];
            f.read_exact(&mut b)?;
            rd.u64(&b)
        } else {
            let mut b = [0u8; 2];
            f.read_exact(&mut b)?;
            rd.u16(&b) as u64
        };
        let entry_len = if big { 20 } else { 12 };
        let mut entries = vec![0u8; count.min(4096) as usize * entry_len];
        f.read_exact(&mut entries)?;
        let mut b = [0u8; 8];
        let n = if big { 8 } else { 4 };
        f.read_exact(&mut b[..n])?;
        next = if big { rd.u64(&b) } else { rd.u32(&b) as u64 };
        let mut tags = Vec::new();
        for e in entries.chunks(entry_len) {
            let tag = rd.u16(&e[0..2]);
            if SKIPPED.contains(&tag) {
                continue;
            }
            let typ = rd.u16(&e[2..4]);
            let (n, inline) = if big { (rd.u64(&e[4..12]), &e[12..20]) } else { (rd.u32(&e[4..8]) as u64, &e[8..12]) };
            let size: u64 = match typ {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 | 16 | 17 | 18 => 8,
                _ => continue,
            };
            let Some(len) = n.checked_mul(size).filter(|l| *l <= MAX_VALUE) else { continue };
            let data = if len as usize <= inline.len() {
                inline[..len as usize].to_vec()
            } else {
                let off = if big { rd.u64(inline) } else { rd.u32(inline) as u64 };
                f.seek(SeekFrom::Start(off))?;
                let mut d = vec![0u8; len as usize];
                f.read_exact(&mut d)?;
                d
            };
            tags.push((tag, rd.value(typ, &data)));
        }
        out.push(tags);
    }
    if let (Some(g), Some(first)) = (ghost, out.first_mut()) {
        first.push((0, TagValue::Ascii(g)));
    }
    Ok(Some(out))
}

/// GDAL's structural metadata block (`GDAL_STRUCTURAL_METADATA_SIZE=...`) at `offset`, if any.
fn read_ghost<R: Read + Seek>(f: &mut R, offset: u64) -> std::io::Result<Option<String>> {
    const KEY: &[u8] = b"GDAL_STRUCTURAL_METADATA_SIZE=";
    f.seek(SeekFrom::Start(offset))?;
    let mut head = [0u8; 43];
    if f.read(&mut head)? < head.len() || !head.starts_with(KEY) {
        return Ok(None);
    }
    let size: usize = match std::str::from_utf8(&head[KEY.len()..KEY.len() + 6]).ok().and_then(|s| s.trim().parse().ok()) {
        Some(n) if n < 1 << 16 => n,
        _ => return Ok(None),
    };
    let mut body = vec![0u8; size];
    f.read_exact(&mut body)?;
    Ok(Some(String::from_utf8_lossy(&body).to_string()))
}

/// Decodes numbers in the file's byte order.
struct Reader {
    le: bool,
}

impl Reader {
    fn u16(&self, b: &[u8]) -> u16 {
        let a = [b[0], b[1]];
        if self.le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }
    }

    fn u32(&self, b: &[u8]) -> u32 {
        let a = [b[0], b[1], b[2], b[3]];
        if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    }

    fn u64(&self, b: &[u8]) -> u64 {
        let a: [u8; 8] = b[..8].try_into().unwrap_or_default();
        if self.le { u64::from_le_bytes(a) } else { u64::from_be_bytes(a) }
    }

    fn value(&self, typ: u16, d: &[u8]) -> TagValue {
        match typ {
            1 => TagValue::Ints(d.iter().map(|v| *v as i64).collect()),
            6 => TagValue::Ints(d.iter().map(|v| *v as i8 as i64).collect()),
            7 => TagValue::Bytes(d.to_vec()),
            2 => TagValue::Ascii(String::from_utf8_lossy(d).trim_end_matches('\0').to_string()),
            3 => TagValue::Ints(d.chunks(2).map(|c| self.u16(c) as i64).collect()),
            8 => TagValue::Ints(d.chunks(2).map(|c| self.u16(c) as i16 as i64).collect()),
            4 | 13 => TagValue::Ints(d.chunks(4).map(|c| self.u32(c) as i64).collect()),
            9 => TagValue::Ints(d.chunks(4).map(|c| self.u32(c) as i32 as i64).collect()),
            16 | 18 => TagValue::Ints(d.chunks(8).map(|c| self.u64(c) as i64).collect()),
            17 => TagValue::Ints(d.chunks(8).map(|c| self.u64(c) as i64).collect()),
            11 => TagValue::Floats(d.chunks(4).map(|c| f32::from_bits(self.u32(c)) as f64).collect()),
            12 => TagValue::Floats(d.chunks(8).map(|c| f64::from_bits(self.u64(c))).collect()),
            5 => TagValue::Floats(d.chunks(8).map(|c| self.u32(&c[..4]) as f64 / self.u32(&c[4..]).max(1) as f64).collect()),
            _ => TagValue::Floats(
                d.chunks(8)
                    .map(|c| {
                        let den = self.u32(&c[4..]) as i32;
                        self.u32(&c[..4]) as i32 as f64 / if den == 0 { 1 } else { den } as f64
                    })
                    .collect(),
            ),
        }
    }
}

/// Refuses a TIFF before its tags are read when the process-wide raster allow-list leaves out the
/// GTiff driver, as terrio's GeoTIFF reader refuses it. Other files are not TIFFs to this reader.
fn check_tiff<R: Read + Seek>(f: &mut R, path: &str) -> terrio::Result<()> {
    let mut magic = [0u8; 4];
    f.seek(SeekFrom::Start(0))?;
    let n = f.read(&mut magic)?;
    if terrio::formats::sniff(&magic[..n]) == Some("GTIFF") {
        terrio::formats::check_driver_allowed("GTiff", path, terrio::formats::Kind::Raster)?;
    }
    Ok(())
}

/// Reads the tags of a TIFF's images, at a path or URL.
fn tags_of(path: &str) -> terrio::Result<Option<Ifds>> {
    let loc = Location::parse(path);
    let tags = match &loc {
        // WebAssembly (Pyodide) builds have no HTTP client.
        #[cfg(not(target_arch = "wasm32"))]
        Location::Url(_) | Location::S3 { .. } => {
            let remote = loc.remote().ok_or_else(|| terrio::Error::InvalidArgument(format!("'{path}' is not remote")))?;
            let mut r = terrio::http::RangeReader::open(&remote)?;
            check_tiff(&mut r, path)?;
            read_ifds(&mut r)?
        }
        Location::Local(p) if p.is_file() => {
            let mut f = terrio::vfs::NearSeek::new(std::fs::File::open(p)?);
            check_tiff(&mut f, path)?;
            read_ifds(&mut f)?
        }
        Location::Local(_) => None,
        #[cfg(target_arch = "wasm32")]
        Location::Url(_) | Location::S3 { .. } => None,
        #[cfg(not(target_family = "wasm"))]
        Location::Subfile { .. } => match loc.open_subfile_reader(path)? {
            Some(mut r) => {
                check_tiff(&mut r, path)?;
                read_ifds(&mut r)?
            }
            None => None,
        },
        _ => {
            let local = terrio::vfs::resolve(path)?;
            let mut f = terrio::vfs::NearSeek::new(std::fs::File::open(local.path())?);
            check_tiff(&mut f, path)?;
            read_ifds(&mut f)?
        }
    };
    Ok(tags)
}

/// Reads the tags of every image (IFD) of a TIFF file, without its pixels.
///
/// Args:
///     path: A local path, a URL, an `s3://` object or a zip archive member.
///
/// Returns:
///     list[dict[int, object]] | None: One dictionary per image, from tag numbers to values: a
///     `str` for ASCII tags, `bytes` for undefined ones, else a list of ints or floats. The chunk
///     offsets and byte counts are left out. The first image's key 0 holds GDAL's structural
///     metadata (of COGs), when the file has some. `None` when the file is not a TIFF.
///
/// Raises:
///     TerrioIOError: If the file cannot be read.
#[pyfunction]
fn tiff_tags<'py>(py: Python<'py>, path: &str) -> PyResult<Option<Bound<'py, PyList>>> {
    let Some(ifds) = py.detach_result(|| tags_of(path)).py()? else { return Ok(None) };
    let out = PyList::empty(py);
    for tags in ifds {
        let d = PyDict::new(py);
        for (tag, v) in tags {
            match v {
                TagValue::Ints(v) => d.set_item(tag, v)?,
                TagValue::Floats(v) => d.set_item(tag, v)?,
                TagValue::Ascii(s) => d.set_item(tag, s)?,
                TagValue::Bytes(b) => d.set_item(tag, pyo3::types::PyBytes::new(py, &b))?,
            }
        }
        out.append(d)?;
    }
    Ok(Some(out))
}

/// Whether GDAL 3.13 reports `LAYOUT=COG` for a TIFF opened read-only without structural
/// metadata saying so (`GTiffDataset::CheckCOGLayout()`, which GDAL 3.12 does not have).
///
/// Args:
///     path: A local path, a URL, an `s3://` object or a zip archive member.
///
/// Returns:
///     bool: Whether the file's layout is one GDAL 3.13 reports as a COG's; False for files
///     that are not TIFFs.
///
/// Raises:
///     TerrioIOError: If the file cannot be read.
#[pyfunction]
fn tiff_infers_cog_layout(py: Python<'_>, path: &str) -> PyResult<bool> {
    py.detach_result(|| terrio::gdal_infers_cog_layout(path)).py()
}

/// The GDAL release whose behavior terrio reproduces where releases differ, for the calling
/// thread: the `TERRIO_GDAL_COMPAT` option (`Env` scopes, then the environment), else 3.13.
///
/// Returns:
///     str: `"3.12"` or `"3.13"`.
#[pyfunction]
fn gdal_compat() -> &'static str {
    terrio::ops::warp::KernelVersion::configured().as_str()
}

/// Describes a CRS.
///
/// Args:
///     crs: A CRS definition: `EPSG:4326`, WKT, a PROJ string...
///
/// Returns:
///     dict: `epsg` (int or None), `esri` (the ESRI code of a CRS without EPSG code, int or
///     None), `authority` (`(name, code)` or None), `wkt` (str or None), `proj4` (str or None),
///     `name` (str or None), `is_geographic` (bool), `axes` (tuples of name, abbreviation,
///     direction, unit name and unit factor) and `projjson` (str or None).
///
/// Raises:
///     CRSError: If the CRS cannot be parsed.
#[pyfunction]
fn crs_info<'py>(py: Python<'py>, crs: &str) -> PyResult<Bound<'py, PyDict>> {
    let s = SpatialRef::parse_literal(crs).py()?;
    let c = s.summary(Some(crs));
    let d = PyDict::new(py);
    d.set_item("epsg", c.epsg)?;
    d.set_item("esri", c.esri)?;
    d.set_item("authority", c.authority)?;
    d.set_item("wkt", c.wkt)?;
    d.set_item("proj4", c.proj4)?;
    d.set_item("name", c.name)?;
    d.set_item("is_geographic", c.is_geographic)?;
    d.set_item("is_projected", c.is_projected)?;
    d.set_item("is_wkt2", c.is_wkt2)?;
    d.set_item("horizontal_unit", c.horizontal_unit)?;
    d.set_item("datum_name", c.datum_name)?;
    d.set_item("has_explicit_transform", c.has_explicit_transform)?;
    let axes: Vec<(String, String, String, String, f64)> =
        c.axes.into_iter().map(|a| (a.name, a.abbrev, a.direction, a.unit_name, a.unit_conversion_factor)).collect();
    d.set_item("axes", axes)?;
    d.set_item("projjson", c.projjson)?;
    Ok(d)
}

/// Whether `text` parses as a syntactically valid WKT 1 or WKT 2 tree.
#[pyfunction]
fn crs_is_wkt(text: &str) -> bool {
    terrio::crs::is_valid_wkt(text)
}

/// Normalizes boolean PROJ parameters with the shared CRS parser.
///
/// Args:
///     definition: A PROJ parameter string.
///
/// Returns:
///     list: Parameter names and boolean values, in definition order.
///
/// Raises:
///     CRSError: Quoting or a recognized flag's value is invalid.
#[pyfunction]
fn proj_boolean_parameters(definition: &str) -> PyResult<Vec<(String, bool)>> {
    terrio::crs::proj_boolean_parameters(definition).py()
}

/// A CRS as PROJJSON, as GDAL (3.12.1, with PROJ 9.7.1) writes it, without PROJ.
///
/// Args:
///     crs: A CRS definition, as `crs_info` takes it.
///     database: Whether the CRS is the one GDAL builds from its EPSG code (`CRS.from_epsg`), with
///         what PROJ's database holds, rather than the one it reads from the CRS's WKT (a
///         dataset's CRS, `CRS.from_wkt`).
///
/// Returns:
///     str: The PROJJSON document.
///
/// Raises:
///     CRSError: If the CRS cannot be parsed, or terrio cannot write it as PROJJSON.
#[pyfunction]
fn crs_projjson(crs: &str, database: bool) -> PyResult<String> {
    let s = SpatialRef::parse_literal(crs).py()?;
    Ok(s.to_gdal_projjson(database).py()?.to_string())
}

/// The PROJJSON v0.7 of a CRS.
///
/// Raises:
///     CRSError: If the CRS cannot be parsed, or would be described wrongly.
#[pyfunction]
fn crs_to_projjson(crs: &str) -> PyResult<String> {
    SpatialRef::parse_literal(crs).and_then(|s| s.to_projjson()).py()
}

/// The PROJ string of a CRS as PROJ 9.9.1 writes it (`projinfo -o PROJ`, pyproj's
/// `CRS.to_proj4()`). Like PROJ's, it leaves out the datum transformation of an EPSG CRS, the
/// angular unit of a geographic CRS and most axis orders: keep the code or WKT to keep the CRS.
///
/// Returns:
///     str | None: The PROJ string, or None for a CRS PROJ has none for (an engineering CRS).
///
/// Raises:
///     CRSError: If the CRS cannot be parsed.
#[pyfunction]
fn crs_to_proj4(crs: &str) -> PyResult<Option<String>> {
    SpatialRef::parse_literal(crs).map(|s| s.to_proj4()).py()
}

/// The PROJ string GDAL 3.13.3 writes for a CRS (``OSRExportToProj4``, ``osr``'s
/// ``ExportToProj4()``): ``crs_to_proj4``'s without ``+type=crs``, and for an EPSG or ESRI code
/// (or a WKT whose root names one) with what GDAL adds: the datum transformation to WGS 84 as
/// ``+towgs84``, where PROJ finds a single one for the CRS's area of use, and a compound CRS's
/// geoid model as ``+geoidgrids`` and ``+geoid_crs``. A WKT with a datum shift of its own keeps
/// it. ``docs/crs.md`` lists where it differs from GDAL (a PROJJSON, ``+init=epsg:N``, compound
/// CRSs given by a definition).
///
/// Returns:
///     str | None: The PROJ string, or None for a CRS PROJ has none for (an engineering CRS,
///     for which GDAL writes an empty string).
///
/// Raises:
///     CRSError: If the CRS cannot be parsed.
#[pyfunction]
fn crs_to_proj4_gdal(crs: &str) -> PyResult<Option<String>> {
    SpatialRef::parse_literal(crs).map(|s| s.to_proj4_gdal()).py()
}

/// The WKT 1 of a CRS without GDAL's ``EXTENSION["PROJ4", ...]``, for formats whose readers
/// ignore it (a ``.prj`` file), as PROJ 9.9.1 exports ``WKT1_GDAL``. Web Mercator (EPSG:3857)
/// keeps GDAL's extension under its code.
///
/// Returns:
///     str | None: The WKT 1, or None where WKT 1 needs the extension (a datum grid, an axis
///     order or parameter it has no node for) or PROJ writes no WKT 1 (a geographic 3D CRS,
///     Equal Earth).
///
/// Raises:
///     CRSError: If the CRS cannot be parsed.
#[pyfunction]
fn crs_to_wkt1_strict(crs: &str) -> PyResult<Option<String>> {
    SpatialRef::parse_literal(crs).map(|s| s.to_wkt1_strict()).py()
}

/// Whether two literal CRS definitions are semantically equivalent, matching GDAL 3.12.1
/// (`OSRIsSameEx`), optionally ignoring axis order.
///
/// Args:
///     a: First CRS definition (authority code, WKT, PROJ or PROJJSON string).
///     b: Second CRS definition.
///     ignore_axis_order: Ignore axis-order differences such as `EPSG:4326` vs `OGC:CRS84`.
///
/// Returns:
///     bool: True when both describe the same CRS.
///
/// Raises:
///     CRSError: If either CRS cannot be parsed.
#[pyfunction]
#[pyo3(signature = (a, b, ignore_axis_order=false))]
fn crs_equals(a: &str, b: &str, ignore_axis_order: bool) -> PyResult<bool> {
    SpatialRef::is_same_definitions(a, b, ignore_axis_order).py()
}

/// The output grid GDAL suggests for a raster reprojected to another CRS
/// (`GDALSuggestedWarpOutput2()`).
///
/// Args:
///     width: The source width in pixels.
///     height: The source height in pixels.
///     transform: The source's GDAL-style geotransform.
///     src_crs: The source CRS.
///     dst_crs: The output CRS.
///     gcps: Ground control points georeferencing the source instead of `transform`:
///         `(pixel, line, x, y, z)` tuples.
///     order: The GCP polynomial order (0 picks GDAL's default).
///     gcp_method: `"auto"`, `"polynomial"`, `"tps"` or `"homography"`.
///     rpc: GDAL's `RPC` metadata items georeferencing the source instead (its CRS then WGS 84).
///     rpc_options: The RPC transformer's options, GDAL's `RPC_*` transformer options.
///     transform_options: The coordinate operation options (`ALLOW_BALLPARK`, `ONLY_BEST`,
///         `PROMOTE_TO_3D`).
///
/// Returns:
///     tuple: The output geotransform (6 floats), width and height.
///
/// Raises:
///     CRSError: If a CRS cannot be parsed or the transformation fails.
#[pyfunction]
#[pyo3(signature = (width, height, transform, src_crs, dst_crs, gcps=None, order=0, gcp_method="auto", rpc=None, rpc_options=None, transform_options=None))]
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn suggested_grid(
    py: Python<'_>,
    width: usize,
    height: usize,
    transform: [f64; 6],
    src_crs: &str,
    dst_crs: &str,
    gcps: Option<Vec<GcpTuple>>,
    order: u32,
    gcp_method: &str,
    rpc: Option<std::collections::HashMap<String, String>>,
    rpc_options: Option<std::collections::HashMap<String, String>>,
    transform_options: Option<std::collections::HashMap<String, String>>,
) -> PyResult<((f64, f64, f64, f64, f64, f64), usize, usize)> {
    use terrio::ops::warp::{GridSource, suggested_grid_with_options};
    let dst = SpatialRef::parse_literal(dst_crs).py()?;
    let operation = parse_transform_options(transform_options)?;
    if let Some(items) = rpc {
        let rpc = parse_rpc(items)?;
        let opts = parse_rpc_options(rpc_options)?;
        let src = SpatialRef::from_epsg(4326).py()?;
        let source = GridSource::Rpc(&rpc, &opts);
        let (g, w, h) = py.detach_result(|| suggested_grid_with_options(width, height, source, &src, &dst, &operation)).py()?;
        return Ok(((g[0], g[1], g[2], g[3], g[4], g[5]), w, h));
    }
    let src = SpatialRef::parse_literal(src_crs).py()?;
    let gcps = crate::raster::parse_gcps(gcps);
    let method = terrio::ops::gcp::GcpMethod::parse(gcp_method).py()?;
    if gcps.is_empty() && transform[1] * transform[5] - transform[2] * transform[4] == 0.0 {
        return Err(invalid("the source transform is degenerate"));
    }
    let source = if gcps.is_empty() { GridSource::GeoTransform(transform) } else { GridSource::Gcps(&gcps, method, order) };
    let (g, w, h) = py.detach_result(|| suggested_grid_with_options(width, height, source, &src, &dst, &operation)).py()?;
    Ok(((g[0], g[1], g[2], g[3], g[4], g[5]), w, h))
}

/// The coordinate operation options of a dict, which holds no others.
pub(crate) fn parse_transform_options(
    options: Option<std::collections::HashMap<String, String>>,
) -> PyResult<terrio::crs::TransformOptions> {
    terrio::crs::TransformOptions::from_strict_options(&options.unwrap_or_default().into_iter().collect::<Vec<_>>()).py()
}

/// The data type of the bands of a warped VRT created without one, and the source nodata values
/// its warp uses, as GDAL's `GDALCreateWarpedVRT()` resolves them
/// (`GDALWarpResolveWorkingDataType()`): the source's type widened to hold the nodata values.
///
/// Args:
///     src_type: The source's data type, as GDAL names it (`"Byte"`...).
///     src_nodata: One source nodata value (or None) per band.
///     dst_nodata: The output nodata values (or None): one per band, or one for every band.
///     kernel_version: The GDAL release whose resolution to reproduce, "3.12" (from Byte: an
///         Int8 source gives Int16) or "3.13" (from the source's type). By default the
///         `TERRIO_GDAL_COMPAT` option's, else "3.13".
///
/// Returns:
///     tuple: GDAL's name of the type, and the source nodata values (None for every band when no
///     band's type holds its value: GDAL drops them).
///
/// Raises:
///     ValueError: If the type is unknown.
#[pyfunction]
#[pyo3(signature = (src_type, src_nodata, dst_nodata, kernel_version=None))]
fn warped_vrt_type(
    src_type: &str,
    src_nodata: Vec<Option<f64>>,
    dst_nodata: Vec<Option<f64>>,
    kernel_version: Option<&str>,
) -> PyResult<(&'static str, Vec<Option<f64>>)> {
    let t = terrio::ops::parse_data_type(src_type).py()?;
    let version = terrio::ops::warp::KernelVersion::parse_or_configured(kernel_version).py()?;
    let (w, src_nodata) = terrio::ops::warp::warped_vrt_type(version, t, src_nodata, &dst_nodata);
    Ok((terrio::ops::data_type_name(w), src_nodata))
}

/// Transforms coordinates with GCPs, as GDAL's GCP transformers do: from pixel/line to
/// georeferenced coordinates, or back with `inverse`.
///
/// Args:
///     gcps: The ground control points, `(pixel, line, x, y, z)` tuples.
///     xs: The first coordinates (columns, or map x with `inverse`).
///     ys: The second coordinates (rows, or map y).
///     inverse: Map coordinates to pixel/line.
///     method: `"polynomial"`, `"tps"`, `"homography"` or `"auto"`.
///     order: The polynomial order (0 picks GDAL's default).
///
/// Returns:
///     tuple: The transformed `(xs, ys)`.
///
/// Raises:
///     InvalidArgumentError: If the GCPs cannot be fitted.
#[pyfunction]
#[pyo3(signature = (gcps, xs, ys, inverse=false, method="polynomial", order=0))]
fn gcp_transform(
    gcps: Vec<GcpTuple>,
    xs: Vec<f64>,
    ys: Vec<f64>,
    inverse: bool,
    method: &str,
    order: u32,
) -> PyResult<(Vec<f64>, Vec<f64>)> {
    if xs.len() != ys.len() {
        return Err(invalid("xs and ys differ in length"));
    }
    let gcps = crate::raster::parse_gcps(Some(gcps));
    let method = terrio::ops::gcp::GcpMethod::parse(method).py()?;
    let t = terrio::ops::gcp::GcpTransformer::new(&gcps, method, order).py()?;
    Ok(xs.iter().zip(&ys).map(|(&x, &y)| if inverse { t.to_pixel(x, y) } else { t.to_geo(x, y) }).unzip())
}

/// A resampled read's description (see `terrio::ops::rasterio::ResampledWindow`).
#[allow(clippy::too_many_arguments)]
fn resampled_window(
    resampling: &str,
    raster_size: (usize, usize),
    window: (i64, i64, i64, i64),
    fwindow: (f64, f64, f64, f64),
    buf: (usize, usize),
    block_width: usize,
    dataset: bool,
) -> terrio::ops::rasterio::ResampledWindow {
    terrio::ops::rasterio::ResampledWindow {
        resampling: resampling.to_string(),
        raster: raster_size,
        window,
        fwindow,
        buf,
        block_width,
        dataset,
    }
}

/// The source region GDAL's resampled `RasterIO` reads for a window, `(x, y, width, height)`.
///
/// Args:
///     resampling: `"bilinear"`, `"cubic"`, `"cubicspline"`, `"lanczos"`, `"average"`, `"rms"`
///         or `"mode"`.
///     raster_size: The `(width, height)` of the level read.
///     window: The integer window GDAL is given, `(x, y, width, height)`.
///     fwindow: The floating-point window.
///     buf: The buffer's `(width, height)`.
///     block_width: The band's block width.
///     dataset: Resample as `GDALDataset::RasterIOResampled` does.
#[pyfunction]
#[pyo3(signature = (resampling, raster_size, window, fwindow, buf, block_width, dataset=false))]
#[allow(clippy::too_many_arguments)]
fn resampled_region(
    resampling: &str,
    raster_size: (usize, usize),
    window: (i64, i64, i64, i64),
    fwindow: (f64, f64, f64, f64),
    buf: (usize, usize),
    block_width: usize,
    dataset: bool,
) -> PyResult<(usize, usize, usize, usize)> {
    resampled_window(resampling, raster_size, window, fwindow, buf, block_width, dataset).region().py()
}

/// Resamples bands of a source region into a buffer, as GDAL's `RasterIOResampled` does.
///
/// Args:
///     data: The region's pixels, `(bands, height, width)`.
///     region: The region, as `resampled_region` gives it.
///     resampling: As for `resampled_region`.
///     raster_size: As for `resampled_region`.
///     window: As for `resampled_region`.
///     fwindow: As for `resampled_region`.
///     buf: As for `resampled_region`.
///     block_width: As for `resampled_region`.
///     nodata: The bands' nodata value.
///     masks: Each band's mask over the region, `(bands, height, width)` uint8 (0 for invalid
///         pixels, or alpha values). By default, the nodata masks.
///     dataset: As for `resampled_region`.
///
/// Returns:
///     numpy.ndarray: `(bands, buf_height, buf_width)`, of the data's type.
#[pyfunction]
#[pyo3(signature = (
    data, region, resampling, raster_size, window, fwindow, buf, block_width, nodata=None, masks=None, dataset=false
))]
#[allow(clippy::too_many_arguments)]
fn resampled_read<'py>(
    py: Python<'py>,
    data: &Bound<'py, numpy::PyUntypedArray>,
    region: (usize, usize, usize, usize),
    resampling: &str,
    raster_size: (usize, usize),
    window: (i64, i64, i64, i64),
    fwindow: (f64, f64, f64, f64),
    buf: (usize, usize),
    block_width: usize,
    nodata: Option<f64>,
    masks: Option<numpy::PyReadonlyArray3<'py, u8>>,
    dataset: bool,
) -> PyResult<Bound<'py, PyAny>> {
    use numpy::PyUntypedArrayMethods;
    let bands = data.shape().first().copied().unwrap_or(0);
    let src = crate::raster::from_numpy(data)?;
    let n = region.2.checked_mul(region.3).ok_or_else(|| invalid("the region dimensions overflow"))?;
    let masks: Vec<Option<Vec<u8>>> = match masks {
        Some(m) => {
            let all: Vec<u8> = m.as_array().iter().copied().collect();
            let expected = bands.checked_mul(n).ok_or_else(|| invalid("the mask dimensions overflow"))?;
            if all.len() != expected {
                return Err(invalid("the masks do not match the region"));
            }
            if n == 0 { vec![Some(Vec::new()); bands] } else { all.chunks(n).map(|c| Some(c.to_vec())).collect() }
        }
        None => Vec::new(),
    };
    let cancel = crate::cancel::current_cancellation(py)?;
    if let Some(c) = &cancel {
        c.check().py()?;
    }
    let w = resampled_window(resampling, raster_size, window, fwindow, buf, block_width, dataset);
    let out = py.detach_result(|| w.resample_with_cancel(&src, region, bands, masks, nodata, cancel.as_ref())).py()?;
    crate::raster::to_numpy(py, out, &[bands, buf.1, buf.0])
}

/// GDAL's `RPC` metadata items as RPCs.
pub(crate) fn parse_rpc(items: std::collections::HashMap<String, String>) -> PyResult<terrio::ops::rpc::Rpc> {
    let items: Vec<(String, String)> = items.into_iter().collect();
    terrio::ops::rpc::Rpc::from_metadata(&items).py()
}

/// GDAL's `RPC_*` transformer options as the RPC transformer's options.
pub(crate) fn parse_rpc_options(options: Option<std::collections::HashMap<String, String>>) -> PyResult<terrio::ops::rpc::RpcOptions> {
    let items: Vec<(String, String)> = options.unwrap_or_default().into_iter().collect();
    terrio::ops::rpc::RpcOptions::from_options(&items).py()
}

/// Serializes and writes a single-source GDAL-compatible VRT referencing an existing dataset.
#[pyfunction]
fn write_copy_vrt(py: Python<'_>, dst_path: String, spec: &Bound<'_, PyDict>) -> PyResult<()> {
    use terrio::ops::vrt::{VrtCopyBand, VrtCopyGcp, VrtCopySpec};

    fn get_opt<'py>(d: &Bound<'py, PyDict>, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
        d.get_item(key)
    }
    fn get_req<'py>(d: &Bound<'py, PyDict>, key: &str) -> PyResult<Bound<'py, PyAny>> {
        d.get_item(key)?.ok_or_else(|| invalid(format!("missing required VRT copy key '{key}'")))
    }
    fn extract_pairs(d: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<(String, String)>> {
        match get_opt(d, key)? {
            Some(v) if !v.is_none() => v.extract(),
            _ => Ok(Vec::new()),
        }
    }
    type MetadataDomain = (String, Vec<(String, String)>);

    fn extract_domains(d: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<MetadataDomain>> {
        match get_opt(d, key)? {
            Some(v) if !v.is_none() => v.extract(),
            _ => Ok(Vec::new()),
        }
    }

    let source: String = get_req(spec, "source")?.extract()?;
    let source_base_dir: Option<String> = get_opt(spec, "source_base_dir")?.map(|v| v.extract()).transpose()?.flatten();
    let width: usize = get_req(spec, "width")?.extract()?;
    let height: usize = get_req(spec, "height")?.extract()?;
    let srs: Option<String> = get_opt(spec, "srs")?.map(|v| v.extract()).transpose()?.flatten();
    let geo_transform: Option<[f64; 6]> = get_opt(spec, "geo_transform")?.map(|v| v.extract()).transpose()?.flatten();
    let metadata = extract_pairs(spec, "metadata")?;
    let metadata_domains = extract_domains(spec, "metadata_domains")?;
    let gcp_srs: Option<String> = get_opt(spec, "gcp_srs")?.map(|v| v.extract()).transpose()?.flatten();
    let has_mask: bool = get_opt(spec, "has_mask")?.map(|v| v.extract()).transpose()?.unwrap_or(false);
    let mask_block_size: (usize, usize) = get_opt(spec, "mask_block_size")?.map(|v| v.extract()).transpose()?.unwrap_or((width, height));

    let mut gcps = Vec::new();
    if let Some(raw_gcps) = get_opt(spec, "gcps")?
        && !raw_gcps.is_none()
    {
        for item in raw_gcps.cast::<PyList>()? {
            let gd = item.cast::<PyDict>()?;
            gcps.push(VrtCopyGcp {
                id: get_opt(gd, "id")?.map(|v| v.extract()).transpose()?.flatten().unwrap_or_default(),
                pixel: get_req(gd, "pixel")?.extract()?,
                line: get_req(gd, "line")?.extract()?,
                x: get_req(gd, "x")?.extract()?,
                y: get_req(gd, "y")?.extract()?,
                z: get_opt(gd, "z")?.map(|v| v.extract()).transpose()?.flatten(),
                info: get_opt(gd, "info")?.map(|v| v.extract()).transpose()?.flatten(),
            });
        }
    }

    let mut bands = Vec::new();
    for item in get_req(spec, "bands")?.cast::<PyList>()? {
        let bd = item.cast::<PyDict>()?;
        bands.push(VrtCopyBand {
            data_type: get_req(bd, "data_type")?.extract()?,
            block_size: get_req(bd, "block_size")?.extract()?,
            description: get_opt(bd, "description")?.map(|v| v.extract()).transpose()?.flatten(),
            nodata: get_opt(bd, "nodata")?.map(|v| v.extract()).transpose()?.flatten(),
            unit: get_opt(bd, "unit")?.map(|v| v.extract()).transpose()?.flatten(),
            offset: get_opt(bd, "offset")?.map(|v| v.extract()).transpose()?.flatten(),
            scale: get_opt(bd, "scale")?.map(|v| v.extract()).transpose()?.flatten(),
            color_interp: get_opt(bd, "color_interp")?.map(|v| v.extract()).transpose()?.flatten(),
            color_table: get_opt(bd, "color_table")?.map(|v| v.extract()).transpose()?.unwrap_or_default(),
            metadata: extract_pairs(bd, "metadata")?,
            metadata_domains: extract_domains(bd, "metadata_domains")?,
        });
    }

    let vrt_spec = VrtCopySpec {
        source,
        source_base_dir: source_base_dir.map(std::path::PathBuf::from),
        width,
        height,
        srs,
        geo_transform,
        metadata,
        metadata_domains,
        gcps,
        gcp_srs,
        bands,
        has_mask,
        mask_block_size,
    };
    #[cfg(not(target_os = "emscripten"))]
    {
        py.detach_result(move || vrt_spec.write(&dst_path)).py()
    }
    // Pyodide: terrio reads no VRT files in WebAssembly, so it writes none either.
    #[cfg(target_os = "emscripten")]
    {
        let _ = (py, vrt_spec, dst_path);
        Err::<(), _>(terrio::Error::Unsupported("VRT files are not supported in WebAssembly".into())).py()
    }
}

/// GDAL's RPC transformer (`GDALCreateRPCTransformerV2`): pixel/line to WGS 84 longitude and
/// latitude by GDAL's iterative solution, and back by evaluating the polynomials, at the heights
/// given plus `RPC_HEIGHT` or a DEM's (`RPC_DEM`).
///
/// Args:
///     rpc: GDAL's `RPC` metadata items (`{"LINE_OFF": "...", ...}`).
///     options: GDAL's RPC transformer options (`RPC_HEIGHT`, `RPC_HEIGHT_SCALE`, `RPC_DEM`,
///         `RPC_DEMINTERPOLATION`, `RPC_DEM_MISSING_VALUE`, `RPC_DEM_SRS`,
///         `RPC_DEM_APPLY_VDATUM_SHIFT`, `RPC_PIXEL_ERROR_THRESHOLD`, `RPC_MAX_ITERATIONS`).
///
/// Raises:
///     InvalidArgumentError: If the RPCs or the options are invalid.
#[pyclass(module = "terrio", name = "RpcTransformer", frozen)]
pub(crate) struct PyRpcTransformer {
    inner: terrio::ops::rpc::RpcTransformer,
}

#[pymethods]
impl PyRpcTransformer {
    #[new]
    #[pyo3(signature = (rpc, options=None))]
    fn new(
        py: Python<'_>,
        rpc: std::collections::HashMap<String, String>,
        options: Option<std::collections::HashMap<String, String>>,
    ) -> PyResult<Self> {
        let rpc = parse_rpc(rpc)?;
        let opts = parse_rpc_options(options)?;
        let inner = py.detach_result(|| terrio::ops::rpc::RpcTransformer::new(&rpc, &opts)).py()?;
        Ok(Self { inner })
    }

    /// Transforms points: pixel/line to longitude/latitude, or back with `to_pixel`.
    ///
    /// Args:
    ///     xs: Columns (or longitudes).
    ///     ys: Rows (or latitudes).
    ///     zs: Heights above `RPC_HEIGHT` or the DEM, one per point.
    ///     to_pixel: Longitude/latitude to pixel/line.
    ///
    /// Returns:
    ///     tuple: The transformed `(xs, ys)` and whether each point succeeded (failed points
    ///     are infinite, as GDAL leaves them).
    #[pyo3(signature = (xs, ys, zs, to_pixel=false))]
    fn transform(
        &self,
        py: Python<'_>,
        mut xs: Vec<f64>,
        mut ys: Vec<f64>,
        zs: Vec<f64>,
        to_pixel: bool,
    ) -> PyResult<(Vec<f64>, Vec<f64>, Vec<bool>)> {
        if xs.len() != ys.len() || xs.len() != zs.len() {
            return Err(invalid("xs, ys and zs differ in length"));
        }
        let t = &self.inner;
        let ok = py.detach_value(|| {
            let mut ok = vec![true; xs.len()];
            if to_pixel {
                t.to_pixel_many(&mut xs, &mut ys, Some(&zs), &mut ok);
            } else {
                for i in 0..xs.len() {
                    match t.to_geo(xs[i], ys[i], zs[i]) {
                        Some((a, b)) => (xs[i], ys[i]) = (a, b),
                        None => ok[i] = false,
                    }
                }
            }
            for i in 0..xs.len() {
                if !ok[i] {
                    (xs[i], ys[i]) = (f64::INFINITY, f64::INFINITY);
                }
            }
            ok
        })?;
        Ok((xs, ys, ok))
    }
}
