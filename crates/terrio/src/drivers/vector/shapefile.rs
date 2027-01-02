// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrgeometryfactory.cpp
//     ogr/ogrsf_frmts/shape/ogrshapelayer.cpp
//     ogr/ogrsf_frmts/shape/shptree.c
//     apps/ogr2ogr_lib.cpp
//     ogr/ogrsf_frmts/shape/shape2ogr.cpp
//   GEOS newest:
//     src/operation/polygonize/
// No code is translated from these sources.

//! Esri Shapefile: `.shp`, `.shx`, `.dbf`, `.cpg` and `.prj`.
//!
//! Reading keeps Z and M values, groups polygon rings into polygons by orientation and
//! containment, and decodes text as the `.cpg` file (or the DBF language driver) declares, falling
//! back to Latin-1 for text that is not UTF-8.
//!
//! Writing stores text as UTF-8, declared in a `.cpg` file. Field names are truncated to 10 bytes
//! and made unique the way `ogr2ogr` does it (`populati_1`, `NAME2`), and field widths follow GDAL's: 9 or 18
//! digits for integers, 24 with 15 decimals for reals, 80 characters (or the longest value) for
//! strings.

use super::profile::LayerProfile;
use super::stored_crs::quote_text;
use crate::crs::SpatialRef;
use crate::vector::open_ring;
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring};
use crate::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const NULL_SHAPE: i32 = 0;
const MULTIPATCH: i32 = 31;

const PART_TRIANGLE_STRIP: i32 = 0;
const PART_TRIANGLE_FAN: i32 = 1;
const PART_OUTER_RING: i32 = 2;
const PART_INNER_RING: i32 = 3;
const PART_FIRST_RING: i32 = 4;
const PART_RING: i32 = 5;

/// The geometry output path: replace a recognized vector or companion extension with `.shp`,
/// or append `.shp` to other names. An existing `.shp` retains its case.
/// Derive sidecars from this full path so unknown dotted suffixes remain part of the basename.
pub(crate) fn output_path(path: &str) -> PathBuf {
    let path = Path::new(path);
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    if extension.eq_ignore_ascii_case("shp") {
        path.to_path_buf()
    } else if crate::formats::VectorDriver::for_extension(&path.to_string_lossy()).is_some()
        || ["shx", "dbf", "prj", "cpg"].iter().any(|e| extension.eq_ignore_ascii_case(e))
    {
        path.with_extension("shp")
    } else {
        let mut name = path.as_os_str().to_os_string();
        name.push(".shp");
        name.into()
    }
}

/// Component spellings, preferring lowercase then uppercase before mixed-case extensions.
fn component_variants(path: &Path, ext: &str) -> impl Iterator<Item = PathBuf> {
    let upper = (1usize << ext.len()) - 1;
    [0, upper].into_iter().chain(1..upper).map(move |mask| {
        let extension: String =
            ext.bytes().enumerate().map(|(i, c)| if mask & (1 << i) != 0 { c.to_ascii_uppercase() } else { c } as char).collect();
        path.with_extension(extension)
    })
}

/// Finds a sidecar file (`dbf`, `prj`, `cpg`) next to the `.shp`, including mixed case.
pub(crate) fn sidecar(path: &Path, ext: &str) -> Option<PathBuf> {
    component_variants(path, ext).find(|p| p.exists())
}

/// Whether a file that writing the Shapefile at `path` replaces or removes exists, whatever the case
/// of its extension: the geometry, a companion or a spatial index.
pub(crate) fn any_component_exists(path: &str) -> bool {
    let base = output_path(path);
    ["shp", "shx", "dbf", "prj", "cpg", "qix"].iter().any(|ext| sidecar(&base, ext).is_some())
}

/// Reads a `.cpg` sidecar next to the `.shp`, if present.
pub(crate) fn read_cpg(base: &Path) -> Option<String> {
    sidecar(base, "cpg").and_then(|p| std::fs::read(p).ok()).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Removes superseded spellings after creating all replacement files. `path` is the SHP path.
/// Any existing `.qix` spatial index is also removed because terrio does not write one.
pub(crate) fn remove_stale_components(path: &Path, has_prj: bool) -> Result<()> {
    for ext in ["shp", "shx", "dbf", "cpg", "prj", "qix"] {
        let keep = match ext {
            "qix" => None,
            "prj" if !has_prj => None,
            "shp" => Some(path.to_path_buf()),
            _ => Some(path.with_extension(ext)),
        };
        #[cfg(unix)]
        let identity = keep.as_ref().map(std::fs::metadata).transpose()?.map(|metadata| {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        });
        #[cfg(not(unix))]
        let canonical = keep.as_ref().map(std::fs::canonicalize).transpose()?;
        for candidate in component_variants(path, ext) {
            if !candidate.exists() || keep.as_ref() == Some(&candidate) {
                continue;
            }
            // Different spellings can name the replacement itself on a case-insensitive filesystem.
            #[cfg(unix)]
            let same_file = identity.is_some_and(|kept| {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(&candidate).is_ok_and(|actual| (actual.dev(), actual.ino()) == kept)
            });
            #[cfg(not(unix))]
            let same_file = canonical.as_ref().is_some_and(|kept| std::fs::canonicalize(&candidate).is_ok_and(|actual| &actual == kept));
            if same_file {
                continue;
            }
            std::fs::remove_file(candidate)?;
        }
    }
    Ok(())
}

/// Decode a present `.prj` without silently treating unreadable text as a missing CRS.
/// Invalid UTF-8 remains unsupported; never guess an encoding or alter a CRS name.
pub(crate) fn decode_prj(bytes: Vec<u8>, name: &str) -> Option<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) => {
            let name = quote_text(name);
            crate::warnings::warn(format!("{name} is not UTF-8 text ({}): the layer is read without a CRS", error.utf8_error()));
            None
        }
    }
}

/// Read a sidecar that was found next to a Shapefile. Absence is handled by the caller.
pub(crate) fn read_prj(path: &Path) -> Option<String> {
    match std::fs::read(path) {
        Ok(bytes) => decode_prj(bytes, &path.display().to_string()),
        Err(error) => {
            warn_prj_read_error(&path.to_string_lossy(), &error);
            None
        }
    }
}

/// Report a present sidecar whose payload cannot be read, including an archive member.
pub(crate) fn warn_prj_read_error(name: &str, error: &impl std::fmt::Display) {
    let name = quote_text(name);
    crate::warnings::warn(format!("{name} cannot be read ({error}): the layer is read without a CRS"));
}

/// How the rings of a polygon record make polygons: the methods of GDAL's
/// `OGR_ORGANIZE_POLYGONS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OrganizePolygons {
    /// Clockwise rings are exteriors and each counter-clockwise ring a hole of the smallest
    /// exterior containing it (`ONLY_CCW`, GDAL's default for shapefiles).
    #[default]
    OnlyCcw,
    /// By containment, whatever their winding (`DEFAULT`): a ring inside an odd number of others
    /// is a hole of the smallest ring containing it. For files that wind every ring one way.
    Containment,
    /// Each counter-clockwise ring is a hole of the clockwise ring before it
    /// (`CCW_INNER_JUST_AFTER_CW_OUTER`). When the first ring is not clockwise, as `ONLY_CCW`.
    CcwInnerJustAfterCwOuter,
    /// Every ring is a polygon of its own (`SKIP`).
    Skip,
}

impl OrganizePolygons {
    /// The method GDAL names `name` (`ONLY_CCW`, `DEFAULT`, `CCW_INNER_JUST_AFTER_CW_OUTER` or
    /// `SKIP`), in any letter case.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_uppercase().as_str() {
            "ONLY_CCW" => Self::OnlyCcw,
            "DEFAULT" => Self::Containment,
            "CCW_INNER_JUST_AFTER_CW_OUTER" => Self::CcwInnerJustAfterCwOuter,
            "SKIP" => Self::Skip,
            _ => return None,
        })
    }
}

/// Options for reading shapefiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShapefileOptions {
    /// How the rings of a polygon record make polygons. By default, the method the
    /// `TERRIO_ORGANIZE_POLYGONS` or `OGR_ORGANIZE_POLYGONS` environment variable names, and
    /// otherwise `ONLY_CCW`, as in GDAL.
    pub organize_polygons: Option<OrganizePolygons>,
    /// Character encoding override for `.dbf` text (`ENCODING` open option). When set, overrides
    /// `SHAPE_ENCODING`, the `.cpg` sidecar and the `.dbf` language driver id.
    pub encoding: Option<String>,
}

impl ShapefileOptions {
    /// Sets an option by name: `ORGANIZE_POLYGONS` (one of the methods of GDAL's
    /// `OGR_ORGANIZE_POLYGONS`: `ONLY_CCW`, `DEFAULT`, `CCW_INNER_JUST_AFTER_CW_OUTER`, `SKIP`)
    /// or `ENCODING` (a Shapefile DBF character encoding name or code page such as `UTF-8`,
    /// `CP1252`, `1252`, `ISO-8859-1`, `LATIN1`, `65001`). Returns `false` for other names.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        if key.eq_ignore_ascii_case("ORGANIZE_POLYGONS") {
            let method = OrganizePolygons::from_name(value)
                .ok_or_else(|| Error::InvalidArgument(format!("unknown ORGANIZE_POLYGONS method '{value}'")))?;
            self.organize_polygons = Some(method);
            return Ok(true);
        }
        if key.eq_ignore_ascii_case("ENCODING") {
            DbfEncoding::parse_explicit(value)?;
            self.encoding = Some(value.to_string());
            return Ok(true);
        }
        Ok(false)
    }

    /// The method in effect: the option, else the environment's, else `ONLY_CCW`.
    pub(crate) fn method(&self) -> OrganizePolygons {
        self.organize_polygons.or_else(|| method_from_env(|name| std::env::var(name).ok())).unwrap_or_default()
    }

    /// Validates and returns any explicit encoding override set on these options.
    pub(crate) fn encoding(&self) -> Result<Option<DbfEncoding>> {
        self.encoding.as_deref().map(DbfEncoding::parse_explicit).transpose()
    }
}

/// The method of the first of `TERRIO_ORGANIZE_POLYGONS` and `OGR_ORGANIZE_POLYGONS` that names
/// one, so a variable set to an unknown method does not hide the next.
fn method_from_env(get: impl Fn(&str) -> Option<String>) -> Option<OrganizePolygons> {
    ["TERRIO_ORGANIZE_POLYGONS", "OGR_ORGANIZE_POLYGONS"].iter().find_map(|&name| get(name).and_then(|v| OrganizePolygons::from_name(&v)))
}

/// Reads a shapefile. `path` names the `.shp` file.
pub fn read(path: &str, options: &ShapefileOptions) -> Result<Layer> {
    let base = Path::new(path);
    let shp = std::fs::read(path)?;
    let dbf = sidecar(base, "dbf").map(std::fs::read).transpose()?;
    let prj = sidecar(base, "prj").as_deref().and_then(read_prj);
    if prj.is_some() {
        crate::crs::prefetch();
    }
    let cpg = read_cpg(base);
    let name = base.file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    parse(&shp, dbf.as_deref(), prj.as_deref(), cpg.as_deref(), name, options).map_err(|e| match e {
        Error::InvalidData(m) if m == "not a shapefile" => Error::InvalidData(format!("'{path}' is not a shapefile")),
        e => e,
    })
}

/// Reads up to `max` live features after skipping `skip` live features (`None`: to the end).
/// Deleted DBF slots count toward physical FIDs, but not toward either range bound.
/// Only the selected SHP records and DBF attributes are decoded. Finding their positions scans
/// DBF deletion flags and uses the `.shx` index, or scans SHP headers when the index is absent.
/// Memory holds the SHP offset index, the selected features, DBF/SHP record buffers and up to
/// 64 KiB for scanning short DBF rows. Wide rows retain sparse one-byte flag reads.
/// Every deep page scans the skipped physical prefix: short rows read that prefix in buffered
/// blocks, while wide rows require one flag read/seek per slot. No per-file deletion index is cached.
pub fn read_range(path: &str, skip: usize, max: Option<usize>, options: &ShapefileOptions) -> Result<Layer> {
    use std::io::{Read, Seek, SeekFrom};
    let method = options.method();
    options.encoding()?;
    let not_a_shapefile = || Error::InvalidData(format!("'{path}' is not a shapefile"));
    let base = Path::new(path);
    let name = base.file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let mut shp = std::io::BufReader::new(std::fs::File::open(path)?);
    let shp_len = shp.get_ref().metadata()?.len();
    let mut head = [0u8; 100];
    shp.read_exact(&mut head).map_err(|_| not_a_shapefile())?;
    let mut layer = header_layer(&head, name).map_err(|_| not_a_shapefile())?;
    let prj = sidecar(base, "prj").as_deref().and_then(read_prj);
    if prj.is_some() {
        crate::crs::prefetch();
    }
    let cpg = read_cpg(base);

    // Where each record of the .shp starts: from the .shx when it indexes the file, else a scan
    // of the record headers.
    let shx = sidecar(base, "shx").map(std::fs::read).transpose()?.filter(|x| x.len() >= 100 && (x.len() - 100) % 8 == 0);
    let offsets: Vec<u64> = match &shx {
        Some(x) => x[100..].as_chunks::<8>().0.iter().map(|e| 2 * u64::from(u32::from_be_bytes([e[0], e[1], e[2], e[3]]))).collect(),
        None => {
            let mut found = Vec::new();
            let mut pos = 100u64;
            while pos + 8 <= shp_len {
                found.push(pos);
                shp.seek(SeekFrom::Start(pos + 4))?;
                let mut w = [0u8; 4];
                shp.read_exact(&mut w)?;
                pos = (pos + 8 + 2 * u64::from(u32::from_be_bytes(w))).min(shp_len);
            }
            found
        }
    };

    let (fields, dbf_total, mut dbf) = match sidecar(base, "dbf") {
        Some(p) => {
            let mut f = std::fs::File::open(p)?;
            let len = f.metadata()?.len();
            let mut first = [0u8; 32];
            f.read_exact(&mut first).map_err(|_| Error::InvalidData("truncated .dbf file".into()))?;
            let header_len = dbf_header_len(&first)?;
            let mut header = first.to_vec();
            header.resize(header_len.max(32).min(len as usize), 0);
            f.read_exact(&mut header[32..]).map_err(|_| Error::InvalidData("truncated .dbf file".into()))?;
            let l = dbf_layout(&header, cpg.as_deref(), options.encoding.as_deref())?;
            declare_encoding(name, l.encoding);
            let held = (len as usize).saturating_sub(l.header_len) / l.record_len.max(1);
            let total = if l.record_len == 0 { 0 } else { l.count.min(held) };
            // Dense short records benefit from batched reads. Wide records keep sparse flag
            // reads instead of fetching tens of KiB of skipped attributes for each flag.
            let capacity = if l.record_len <= 256 { 64 * 1024 } else { 1 };
            (l.fields.clone(), total, Some((std::io::BufReader::with_capacity(capacity, f), l)))
        }
        None => (Vec::new(), 0, None),
    };
    for f in fields {
        layer.add_field(f);
    }
    let n = if dbf_total == 0 { offsets.len() } else { dbf_total.max(offsets.len()) };
    let width = layer.schema.len();
    let bound = max.map_or(n.saturating_sub(skip), |m| m.min(n.saturating_sub(skip)));
    layer.features.try_reserve_exact(bound).map_err(|_| Error::ResourceLimit("cannot allocate features".into()))?;
    let mut content = Vec::new();
    let mut record = Vec::new();
    let mut skipped = 0;
    let mut dbf_position = dbf.as_ref().map_or(0, |(_, l)| l.header_len);
    for fid in 0..n {
        if max.is_some_and(|m| layer.features.len() >= m) {
            break;
        }
        let mut flag = *b" ";
        if let Some((f, l)) = dbf.as_mut().filter(|_| fid < dbf_total) {
            // Skip within a bounded buffer when records are small, avoiding a seek/read pair
            // per slot. Large strides still seek without reading skipped attribute payloads.
            let position = l.header_len + fid * l.record_len;
            f.seek_relative((position - dbf_position) as i64)?;
            f.read_exact(&mut flag)?;
            dbf_position = position + 1;
            if flag[0] == b'*' {
                continue;
            }
        }
        if skipped < skip {
            skipped += 1;
            continue;
        }
        let attributes = if let Some((f, l)) = dbf.as_mut().filter(|_| fid < dbf_total) {
            // The deletion flag was read above; decode only this selected live record.
            if record.len() != l.record_len {
                record.try_reserve_exact(l.record_len).map_err(|_| Error::ResourceLimit("cannot allocate a .dbf record".into()))?;
                record.resize(l.record_len, 0);
            }
            record[0] = flag[0];
            f.read_exact(&mut record[1..])?;
            dbf_position += record.len() - 1;
            l.record(&record)
        } else {
            // Missing DBF slots are live shapes with null attributes, not deletions.
            vec![FieldValue::Null; width]
        };
        let geometry = match offsets.get(fid) {
            Some(&at) if at + 8 <= shp_len => {
                shp.seek(SeekFrom::Start(at + 4))?;
                let mut w = [0u8; 4];
                shp.read_exact(&mut w)?;
                let len = (2 * u64::from(u32::from_be_bytes(w))).min(shp_len - at - 8) as usize;
                content.clear();
                content.resize(len, 0);
                shp.read_exact(&mut content)?;
                parse_shape(&content, method)
            }
            _ => None,
        };
        layer.push(Feature { fid: fid as u64, geometry, attributes });
    }
    apply_prj(&mut layer, prj.as_deref());
    Ok(layer)
}

/// Fast bounding-box check on the first up-to-36 bytes of a `.shp` record's content (after its
/// 8-byte record header). Returns `false` only when the record is provably null, unsupported,
/// truncated (which `parse_shape` also discards as `None`), or its stored bounding box / point
/// coordinate cannot intersect `rect` (normalized via [`super::corners_extent`]). Returns `true`
/// when it overlaps or needs full decoding.
pub(crate) fn shape_head_may_intersect(head: &[u8], (x0, y0, x1, y1): (f64, f64, f64, f64)) -> bool {
    if x0 > x1 || y0 > y1 {
        return false;
    }
    let Some(st_bytes) = head.get(0..4) else {
        return false;
    };
    let st = i32::from_le_bytes([st_bytes[0], st_bytes[1], st_bytes[2], st_bytes[3]]);
    if st == NULL_SHAPE {
        return false;
    }
    let f64_at = |o: usize| head.get(o..o + 8).map(|b| f64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    if matches!(st, 1 | 11 | 21) {
        let (Some(x), Some(y)) = (f64_at(4), f64_at(12)) else {
            return false;
        };
        return x >= x0 && x <= x1 && y >= y0 && y <= y1;
    }
    if !matches!(st, 3 | 13 | 23 | 5 | 15 | 25 | 8 | 18 | 28 | MULTIPATCH) {
        return false;
    }
    let (Some(rmin_x), Some(rmin_y), Some(rmax_x), Some(rmax_y)) = (f64_at(4), f64_at(12), f64_at(20), f64_at(28)) else {
        return false;
    };
    if rmin_x.is_nan() || rmin_y.is_nan() || rmax_x.is_nan() || rmax_y.is_nan() || rmin_x > rmax_x || rmin_y > rmax_y {
        return true;
    }
    rmax_x >= x0 && rmin_x <= x1 && rmax_y >= y0 && rmin_y <= y1
}

/// Whether a decoded geometry's bounding box intersects `rect` (normalized via
/// [`super::corners_extent`]).
pub(crate) fn geometry_intersects(geometry: &Geometry, (x0, y0, x1, y1): (f64, f64, f64, f64)) -> bool {
    geometry.bbox().is_some_and(|b| b.max_x >= x0 && b.min_x <= x1 && b.max_y >= y0 && b.min_y <= y1)
}

/// The longest subtree of a `.qix` that a search over a remote file fetches whole when it enters
/// it (see [`qix_candidates`]): a box's nodes lie in the subtrees it enters, so bytes the search
/// does not read come along, and the requests of the search, one for each block it seeks to, do
/// not.
pub(crate) const QIX_FETCH_BYTES: u64 = 2 << 20;

/// Searches a Shapelib / GDAL `.qix` quadtree spatial index (`SQT`) for 0-based shape indices
/// whose containing node overlaps `rect = (min_x, min_y, max_x, max_y)` (already normalized via
/// [`super::corners_extent`]). Reads the 16-byte file header and each visited node's header,
/// seeking past the subtrees of non-overlapping nodes.
///
/// Returns `Ok(None)` when the `.qix` file is malformed, truncated, or disagrees with `shx_count`,
/// so the caller can fall back to an unindexed `.shp` scan.
///
/// `fetch` is told the byte range of each visited node's subtree that is at most
/// [`QIX_FETCH_BYTES`] long, once, before its nodes are read: a remote `.qix` fetches it in one
/// request, where the search would otherwise wait for one block after another as it seeks from
/// node to node.
///
/// Reference: GDAL 3.13.3 (`ogr/ogrsf_frmts/shape/shptree.c`).
pub(crate) fn qix_candidates(
    qix: &mut (impl std::io::Read + std::io::Seek),
    qix_len: u64,
    rect: (f64, f64, f64, f64),
    shx_count: usize,
    fetch: crate::sparse::Prefetch<'_>,
) -> Result<Option<Vec<usize>>> {
    use std::io::SeekFrom;
    const MAX_DEPTH: usize = 64;
    const MAX_SUBNODES: i32 = 16;

    if rect.0 > rect.2 || rect.1 > rect.3 {
        return Ok(Some(Vec::new()));
    }
    if qix_len < 16 {
        return Ok(None);
    }
    let read_exact_opt = |r: &mut dyn std::io::Read, buf: &mut [u8]| -> Result<bool> {
        match r.read_exact(buf) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e.into()),
        }
    };
    qix.seek(SeekFrom::Start(0))?;
    let mut head = [0u8; 16];
    if !read_exact_opt(qix, &mut head)? || &head[0..3] != b"SQT" {
        return Ok(None);
    }
    let le = match head[3] {
        1 => true,
        2 => false,
        _ => return Ok(None),
    };
    let read_i32 = |b: &[u8]| {
        let arr: [u8; 4] = [b[0], b[1], b[2], b[3]];
        if le { i32::from_le_bytes(arr) } else { i32::from_be_bytes(arr) }
    };
    let read_u32 = |b: &[u8]| {
        let arr: [u8; 4] = [b[0], b[1], b[2], b[3]];
        if le { u32::from_le_bytes(arr) } else { u32::from_be_bytes(arr) }
    };
    let read_f64 = |b: &[u8]| {
        let arr: [u8; 8] = b.try_into().unwrap_or([0; 8]);
        if le { f64::from_le_bytes(arr) } else { f64::from_be_bytes(arr) }
    };
    let total_shapes = read_u32(&head[8..12]) as usize;
    if total_shapes != shx_count {
        return Ok(None);
    }
    if qix_len == 16 {
        return Ok((shx_count == 0).then(Vec::new));
    }

    let max_ids = (shx_count.saturating_mul(4)).min((qix_len / 4) as usize);
    let mut ids = Vec::new();
    let mut raw_ids = Vec::new();
    // Each stack frame is `(remaining_children, subtree_end_limit, exact_end)`.
    let mut stack: Vec<(u32, u64, bool)> = vec![(1, qix_len, false)];
    let mut pos = 16u64;
    let mut cur_pos = 16u64;
    // The end of the last subtree fetched: the subtrees inside it are fetched with it.
    let mut fetched_until = 0u64;

    while let Some(&mut (ref mut rem, limit, exact)) = stack.last_mut() {
        if *rem == 0 {
            let expected = limit;
            let must_match = exact;
            stack.pop();
            if must_match && pos != expected {
                return Ok(None);
            }
            continue;
        }
        *rem -= 1;
        if stack.len() > MAX_DEPTH || pos.checked_add(44).is_none_or(|p| p > limit) {
            return Ok(None);
        }
        if cur_pos != pos {
            qix.seek(SeekFrom::Start(pos))?;
            cur_pos = pos;
        }
        let mut node = [0u8; 40];
        if !read_exact_opt(qix, &mut node)? {
            return Ok(None);
        }
        cur_pos += 40;
        let offset = read_i32(&node[0..4]);
        let num_shapes = read_i32(&node[36..40]);
        if offset < 0 || num_shapes < 0 {
            return Ok(None);
        }
        let Some(ids_bytes) = (num_shapes as u64).checked_mul(4) else {
            return Ok(None);
        };
        let Some(end) = pos.checked_add(44).and_then(|p| p.checked_add(ids_bytes)) else {
            return Ok(None);
        };
        let Some(subtree_end) = end.checked_add(offset as u64) else {
            return Ok(None);
        };
        if subtree_end > limit {
            return Ok(None);
        }

        let (x0, y0, x1, y1) = (read_f64(&node[4..12]), read_f64(&node[12..20]), read_f64(&node[20..28]), read_f64(&node[28..36]));
        let has_nan = x0.is_nan() || y0.is_nan() || x1.is_nan() || y1.is_nan();
        if x0 > x1 || y0 > y1 {
            return Ok(None);
        }
        if !has_nan && (x0 > rect.2 || x1 < rect.0 || y0 > rect.3 || y1 < rect.1) {
            pos = subtree_end;
            continue;
        }

        if subtree_end > fetched_until && subtree_end - pos <= QIX_FETCH_BYTES {
            fetch(&[(pos, subtree_end - pos)])?;
            fetched_until = subtree_end;
        }
        const ID_CHUNK_BYTES: usize = 64 << 10;
        let count = num_shapes as usize;
        if ids.len().checked_add(count).is_none_or(|n| n > max_ids) {
            return Ok(None);
        }
        // Read shape IDs in bounded chunks so a spoofed `Content-Range` length with a huge
        // `num_shapes` in a short `.qix` cannot trigger an unbounded upfront allocation.
        let mut remaining = ids_bytes;
        while remaining > 0 {
            let take = remaining.min(ID_CHUNK_BYTES as u64) as usize;
            if raw_ids.len() < take {
                raw_ids.resize(take, 0);
            }
            if !read_exact_opt(qix, &mut raw_ids[..take])? {
                return Ok(None);
            }
            cur_pos += take as u64;
            remaining -= take as u64;
            if ids.try_reserve(take / 4).is_err() {
                return Ok(None);
            }
            for chunk in raw_ids[..take].as_chunks::<4>().0 {
                let id = read_i32(chunk);
                if id < 0 || (id as usize) >= shx_count {
                    return Ok(None);
                }
                ids.push(id as usize);
            }
        }
        let mut sub_bytes = [0u8; 4];
        if !read_exact_opt(qix, &mut sub_bytes)? {
            return Ok(None);
        }
        cur_pos += 4;
        let num_subnodes = read_i32(&sub_bytes);
        if !(0..=MAX_SUBNODES).contains(&num_subnodes) {
            return Ok(None);
        }
        pos = end;
        if num_subnodes == 0 {
            if offset != 0 {
                return Ok(None);
            }
        } else {
            stack.push((num_subnodes as u32, subtree_end, true));
        }
    }

    ids.sort_unstable();
    ids.dedup();
    Ok(Some(ids))
}

/// Opens a shapefile's `.shx` and `.qix` sidecars to search for candidate `(fid, shp_offset)`
/// pairs overlapping `rect` (already normalized via [`super::corners_extent`]). Validates every
/// candidate's `.shx` offset against `shp_len` before returning; returns `Ok(None)` when either
/// sidecar is missing, malformed, or points outside `.shp`, so callers fall back to an unindexed
/// `.shp` scan before emitting any features.
pub(crate) fn open_qix_candidates(base: &Path, rect: (f64, f64, f64, f64), shp_len: u64) -> Result<Option<Vec<(usize, u64)>>> {
    let (Some(shx_path), Some(qix_path)) = (sidecar(base, "shx"), sidecar(base, "qix")) else {
        return Ok(None);
    };
    let mut shx = std::fs::File::open(shx_path)?;
    let shx_len = shx.metadata()?.len();
    let mut qix = std::fs::File::open(qix_path)?;
    let qix_len = qix.metadata()?.len();
    Ok(qix_candidates_of(
        Sidecar { reader: &mut shx, len: shx_len, fetch: None },
        Sidecar { reader: &mut qix, len: qix_len, fetch: None },
        rect,
        shp_len,
        &|_| true,
    )?
    .map(|v| v.into_iter().map(|(fid, off, _)| (fid, off)).collect()))
}

/// A sidecar's bytes, `len` long, and what announces the ranges about to be read from it (see
/// [`qix_candidates`]), which a remote file fetches together: none for a local one.
pub(crate) struct Sidecar<'a, R> {
    pub(crate) reader: &'a mut R,
    pub(crate) len: u64,
    pub(crate) fetch: Option<crate::sparse::Prefetch<'a>>,
}

/// [`open_qix_candidates`] over the bytes of the two sidecars, returning `(fid, shp_offset, content_words)`
/// from each `.shx` entry. `proceed` is given the record numbers the `.qix` found, and the `.shx`
/// entries of those records are announced before they are read.
pub(crate) fn qix_candidates_of(
    shx: Sidecar<impl std::io::Read + std::io::Seek>,
    qix: Sidecar<impl std::io::Read + std::io::Seek>,
    rect: (f64, f64, f64, f64),
    shp_len: u64,
    proceed: &dyn Fn(&[usize]) -> bool,
) -> Result<Option<Vec<(usize, u64, u32)>>> {
    use std::io::SeekFrom;
    let (shx_len, shx, fetch) = (shx.len, shx.reader, shx.fetch);
    if shx_len < 100 || !(shx_len - 100).is_multiple_of(8) {
        return Ok(None);
    }
    let mut shx_magic = [0u8; 4];
    shx.seek(SeekFrom::Start(0))?;
    shx.read_exact(&mut shx_magic)?;
    if u32::from_be_bytes(shx_magic) != 9994 {
        return Ok(None);
    }
    let Some(shx_count) = usize::try_from((shx_len - 100) / 8).ok() else {
        return Ok(None);
    };
    let no_fetch = |_: &[(u64, u64)]| Ok(());
    let Some(ids) = qix_candidates(qix.reader, qix.len, rect, shx_count, qix.fetch.unwrap_or(&no_fetch))? else {
        return Ok(None);
    };
    // The records found, by number, before their `.shx` entries are fetched: a caller that would
    // rather not read them one by one (`proceed` false) is told so with `None`.
    if !proceed(&ids) {
        return Ok(None);
    }
    if let Some(fetch) = fetch {
        fetch(&ids.iter().map(|&fid| (100 + 8 * fid as u64, 8)).collect::<Vec<_>>())?;
    }
    let mut candidates = Vec::with_capacity(ids.len());
    let mut entry = [0u8; 8];
    for fid in ids {
        shx.seek(SeekFrom::Start(100 + 8 * fid as u64))?;
        shx.read_exact(&mut entry)?;
        let shp_off = 2 * u64::from(u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]));
        let content_words = u32::from_be_bytes([entry[4], entry[5], entry[6], entry[7]]);
        if shp_off < 100 || shp_off + 8 > shp_len {
            return Ok(None);
        }
        candidates.push((fid, shp_off, content_words));
    }
    Ok(Some(candidates))
}

/// Reads and decodes a single `.shp` record at `shp_off` (pre-validated against `shp_len`) when
/// its bounding box intersects `rect`, returning `Ok(None)` when the record is null or outside
/// `rect`.
pub(crate) fn read_indexed_shape_if_intersects(
    shp: &mut (impl std::io::Read + std::io::Seek),
    shp_len: u64,
    shp_off: u64,
    rect: (f64, f64, f64, f64),
    method: OrganizePolygons,
    content: &mut Vec<u8>,
) -> Result<Option<Geometry>> {
    use std::io::SeekFrom;
    if shp_off < 100 || shp_off + 8 > shp_len {
        return Ok(None);
    }
    // Read the 4-byte record content length and up to 36 bytes of record content in one call.
    shp.seek(SeekFrom::Start(shp_off + 4))?;
    let probe_len = 40.min((shp_len - shp_off - 4) as usize);
    let mut probe = [0u8; 40];
    shp.read_exact(&mut probe[..probe_len])?;
    let rec_len = usize::try_from((2 * u64::from(u32::from_be_bytes([probe[0], probe[1], probe[2], probe[3]]))).min(shp_len - shp_off - 8))
        .map_err(|_| Error::ResourceLimit("cannot allocate a .shp record".into()))?;
    let head_len = rec_len.min(probe_len - 4);
    if !shape_head_may_intersect(&probe[4..4 + head_len], rect) {
        return Ok(None);
    }
    let rec_slice = if rec_len <= head_len {
        &probe[4..4 + rec_len]
    } else {
        content.clear();
        content.try_reserve_exact(rec_len).map_err(|_| Error::ResourceLimit("cannot allocate a .shp record".into()))?;
        content.extend_from_slice(&probe[4..4 + head_len]);
        content.resize(rec_len, 0);
        shp.read_exact(&mut content[head_len..])?;
        content.as_slice()
    };
    Ok(parse_shape(rec_slice, method).filter(|g| geometry_intersects(g, rect)))
}

/// Scans a buffered `.shp` stream from `*pos` (at record `*fid`) for the next record whose
/// bounding box intersects `rect`, skipping non-overlapping record payloads without decoding.
/// Returns `Ok(Some((fid, geometry)))` for the next match or `Ok(None)` at EOF.
pub(crate) fn scan_next_shape_if_intersects(
    shp: &mut std::io::BufReader<impl std::io::Read + std::io::Seek>,
    shp_len: u64,
    pos: &mut u64,
    fid: &mut usize,
    rect: (f64, f64, f64, f64),
    method: OrganizePolygons,
    content: &mut Vec<u8>,
) -> Result<Option<(usize, Geometry)>> {
    use std::io::Read;
    while *pos + 8 <= shp_len {
        let mut rec_head = [0u8; 8];
        shp.read_exact(&mut rec_head)?;
        let words = u32::from_be_bytes([rec_head[4], rec_head[5], rec_head[6], rec_head[7]]);
        let rec_len_u64 = (2 * u64::from(words)).min(shp_len - *pos - 8);
        let rec_len = usize::try_from(rec_len_u64).map_err(|_| Error::ResourceLimit("cannot allocate a .shp record".into()))?;
        let head_len = rec_len.min(36);
        let mut probe = [0u8; 36];
        shp.read_exact(&mut probe[..head_len])?;
        let next_pos = *pos + 8 + rec_len_u64;
        let slot = *fid;
        *fid += 1;
        *pos = next_pos;
        if !shape_head_may_intersect(&probe[..head_len], rect) {
            if rec_len > head_len {
                shp.seek_relative((rec_len - head_len) as i64)?;
            }
            continue;
        }
        let rec_slice = if rec_len <= head_len {
            &probe[..rec_len]
        } else {
            content.clear();
            content.try_reserve_exact(rec_len).map_err(|_| Error::ResourceLimit("cannot allocate a .shp record".into()))?;
            content.extend_from_slice(&probe[..head_len]);
            content.resize(rec_len, 0);
            shp.read_exact(&mut content[head_len..])?;
            content.as_slice()
        };
        if let Some(geometry) = parse_shape(rec_slice, method).filter(|g| geometry_intersects(g, rect)) {
            return Ok(Some((slot, geometry)));
        }
    }
    Ok(None)
}

/// Reads a single `.dbf` slot at `fid` from an unbuffered file. Returns `Ok(None)` when the slot
/// is marked deleted (`*`), or `Ok(Some(attributes))` when live (filling nulls past `dbf_total`).
pub(crate) fn read_dbf_slot<R: std::io::Read + std::io::Seek>(
    dbf: Option<&mut (R, DbfLayout, usize)>,
    fid: usize,
    fields: usize,
    record: &mut Vec<u8>,
) -> Result<Option<Vec<FieldValue>>> {
    use std::io::SeekFrom;
    let Some((f, layout, _)) = dbf.filter(|(_, _, total)| fid < *total) else {
        return Ok(Some(vec![FieldValue::Null; fields]));
    };
    if record.len() != layout.record_len {
        record.try_reserve_exact(layout.record_len).map_err(|_| Error::ResourceLimit("cannot allocate a .dbf record".into()))?;
        record.resize(layout.record_len, 0);
    }
    f.seek(SeekFrom::Start(layout.header_len as u64 + fid as u64 * layout.record_len as u64))?;
    f.read_exact(record)?;
    if record.first() == Some(&b'*') {
        return Ok(None);
    }
    Ok(Some(layout.record(record)))
}

/// The error of a `.dbf` header read: a truncated file at its end, else the read's own error (the
/// failed request of a `.dbf` read at a URL).
fn truncated_dbf(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::UnexpectedEof { Error::InvalidData("truncated .dbf file".into()) } else { Error::Io(e) }
}

/// Opens a shapefile's `.dbf` sidecar for random-access slot reads, returning its layout and
/// record count (bounded by actual file size).
pub(crate) fn open_dbf_random(
    base: &Path,
    cpg: Option<&str>,
    encoding_override: Option<&str>,
) -> Result<Option<(std::fs::File, DbfLayout, usize)>> {
    let Some(p) = sidecar(base, "dbf") else {
        return Ok(None);
    };
    let f = std::fs::File::open(p)?;
    let len = f.metadata()?.len();
    dbf_random(f, len, cpg, encoding_override).map(Some)
}

/// [`open_dbf_random`] over the bytes of a `.dbf` file `len` long, read from its start.
pub(crate) fn dbf_random<R: std::io::Read + std::io::Seek>(
    mut f: R,
    len: u64,
    cpg: Option<&str>,
    encoding_override: Option<&str>,
) -> Result<(R, DbfLayout, usize)> {
    f.seek(std::io::SeekFrom::Start(0))?;
    let mut first = [0u8; 32];
    f.read_exact(&mut first).map_err(truncated_dbf)?;
    let header_len = dbf_header_len(&first)?;
    let mut header = first.to_vec();
    header.resize(header_len.max(32).min(len as usize), 0);
    f.read_exact(&mut header[32..]).map_err(truncated_dbf)?;
    let layout = dbf_layout(&header, cpg, encoding_override)?;
    let held = (len as usize).saturating_sub(layout.header_len) / layout.record_len.max(1);
    let total = if layout.record_len == 0 { 0 } else { layout.count.min(held) };
    Ok((f, layout, total))
}

/// What `info` reports of a shapefile, from its headers: its layer (name, fields and CRS, no
/// features), the number of records the `.shx` holds, its geometry type and the `.shp` header's
/// bounds (`None` for no records), as GDAL 3.13.3's `ogrinfo -so` reports them: the records the
/// `.dbf` marks deleted are counted and inside the bounds, where a read of the features leaves
/// them out.
pub(crate) struct Summary {
    pub layer: Layer,
    pub feature_count: usize,
    pub geometry_type: String,
    pub extent: Option<(f64, f64, f64, f64)>,
}

/// The most bytes of `.shx` entries and `.shp` records [`summarize`] reads to find whether the
/// geometries have Z or M values: past it the files are read whole instead, as they would be
/// anyway, rather than record by record.
const SAMPLED_BYTES: u64 = 1 << 20;

/// The [`Summary`] of the shapefile whose `.shp` starts with `head` and is `shp_len` long, its
/// `.shx` `shx_len` long, its `.dbf` opened by [`dbf_random`] and its `.prj` text (`prj` is
/// called only once the summary is certain, so a `.prj` that is not UTF-8 is warned of once,
/// whether the summary or the read of the features follows): the files are
/// read for their headers, and a type with Z or M values for its first 100 live geometries, as
/// [`crate::vector::geometry_type_name`] looks at a layer read whole. `None` for a shapefile to
/// read whole instead: an unknown or null shape type, a `.shx` that is not one, bounds that are
/// not finite, or more than [`SAMPLED_BYTES`] to read for those geometries (judged first from
/// the records' mean size, so that large records are not fetched at all).
#[allow(clippy::too_many_arguments)]
pub(crate) fn summarize<S: std::io::Read + std::io::Seek, X: std::io::Read + std::io::Seek, D: std::io::Read + std::io::Seek>(
    head: &[u8; 100],
    name: &str,
    mut shp: S,
    shp_len: u64,
    mut shx: X,
    shx_len: u64,
    mut dbf: Option<(D, DbfLayout, usize)>,
    prj: impl FnOnce() -> Option<String>,
) -> Result<Option<Summary>> {
    let mut layer = header_layer(head, name)?;
    let shape_type = i32::from_le_bytes([head[32], head[33], head[34], head[35]]);
    if layer.geom_type.is_none() || shx_len < 100 || !(shx_len - 100).is_multiple_of(8) {
        return Ok(None);
    }
    // An `.shx` starts as a `.shp` does, with the file code 9994.
    let mut code = [0u8; 4];
    shx.seek(std::io::SeekFrom::Start(0))?;
    shx.read_exact(&mut code)?;
    if u32::from_be_bytes(code) != 9994 {
        return Ok(None);
    }
    let Ok(feature_count) = usize::try_from((shx_len - 100) / 8) else { return Ok(None) };
    let bound = |i: usize| f64::from_le_bytes(head[36 + 8 * i..44 + 8 * i].try_into().expect("8 bytes of a 100-byte header"));
    let extent = (feature_count > 0).then(|| (bound(0), bound(1), bound(2), bound(3)));
    if extent.is_some_and(|(a, b, c, d)| [a, b, c, d].iter().any(|v| !v.is_finite())) {
        return Ok(None);
    }
    if let Some((_, l, _)) = &dbf {
        for f in &l.fields {
            layer.add_field(f.clone());
        }
    }
    // A 2D type's geometries have neither Z nor M.
    let (mut has_z, mut has_m) = (false, false);
    if !matches!(shape_type, 1 | 3 | 5 | 8) {
        // 100 records of the mean size (in the `.shp` after its header) would not fit.
        if (shp_len.saturating_sub(100) / feature_count.max(1) as u64 + 8).saturating_mul(100) > SAMPLED_BYTES {
            return Ok(None);
        }
        let (fields, method, everywhere) =
            (layer.schema.len(), ShapefileOptions::default().method(), (f64::MIN, f64::MIN, f64::MAX, f64::MAX));
        let (mut content, mut record, mut entry) = (Vec::new(), Vec::new(), [0u8; 8]);
        let (mut fid, mut geometries, mut read) = (0, 0, 0u64);
        while geometries < 100 && fid < feature_count {
            shx.seek(std::io::SeekFrom::Start(100 + 8 * fid as u64))?;
            shx.read_exact(&mut entry)?;
            // The entry, the record's 8-byte header and its content, of the length (in 16-bit
            // words) the `.shx` gives or, when larger, the one the record's header gives, which
            // its read takes.
            let words = |b: &[u8]| 2 * u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let offset = words(&entry[..4]);
            read += 16 + words(&entry[4..]);
            if read > SAMPLED_BYTES {
                return Ok(None);
            }
            let mut record_head = [0u8; 8];
            if offset + 8 <= shp_len {
                shp.seek(std::io::SeekFrom::Start(offset))?;
                shp.read_exact(&mut record_head)?;
                if read + words(&record_head[4..]).saturating_sub(words(&entry[4..])) > SAMPLED_BYTES {
                    return Ok(None);
                }
            }
            if let Some(geometry) = read_indexed_shape_if_intersects(&mut shp, shp_len, offset, everywhere, method, &mut content)?
                && read_dbf_slot(dbf.as_mut(), fid, fields, &mut record)?.is_some()
            {
                let (z, m) = crate::vector::geometry_dims(&geometry);
                (has_z, has_m, geometries) = (has_z | z, has_m | m, geometries + 1);
            }
            fid += 1;
        }
    }
    // The type is declared: the geometries' own types do not change its name.
    let geometry_type = crate::vector::geometry_type_name_of(layer.geom_type, std::iter::empty(), has_z, has_m);
    if let Some((_, l, _)) = &dbf {
        declare_encoding(name, l.encoding);
    }
    apply_prj(&mut layer, prj().as_deref());
    Ok(Some(Summary { layer, feature_count, geometry_type, extent }))
}

/// The [`Summary`] of the shapefile at the local `path`, read by [`summarize`]. `None` when it has
/// no `.shx` or `.dbf` (as for one at a URL), or [`summarize`] reads it whole.
pub(crate) fn summary(path: &str) -> Result<Option<Summary>> {
    use std::io::Read;
    let base = Path::new(path);
    let Some(shx_path) = sidecar(base, "shx") else { return Ok(None) };
    let mut shp = std::fs::File::open(path)?;
    let shp_len = shp.metadata()?.len();
    let mut head = [0u8; 100];
    if shp.read_exact(&mut head).is_err() {
        return Ok(None);
    }
    let shx = std::fs::File::open(shx_path)?;
    let shx_len = shx.metadata()?.len();
    let name = base.file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let Some(dbf) = open_dbf_random(base, read_cpg(base).as_deref(), None)? else { return Ok(None) };
    let prj = || sidecar(base, "prj").as_deref().and_then(read_prj);
    summarize(&head, name, std::io::BufReader::new(shp), shp_len, std::io::BufReader::new(shx), shx_len, Some(dbf), prj)
}

/// Reads the live features of a shapefile whose bounding box intersects `bbox`, honoring `skip`
/// and `max` over matching live features. Uses the `.qix` quadtree spatial index and `.shx` when
/// both are present and valid; otherwise scans `.shp` record bounding boxes without decoding
/// non-overlapping geometries or reading their `.dbf` rows.
pub fn read_filtered(path: &str, bbox: (f64, f64, f64, f64), skip: usize, max: Option<usize>, options: &ShapefileOptions) -> Result<Layer> {
    use std::io::Read;
    let rect = super::corners_extent(bbox);
    let method = options.method();
    options.encoding()?;
    let not_a_shapefile = || Error::InvalidData(format!("'{path}' is not a shapefile"));
    let base = Path::new(path);
    let name = base.file_stem().and_then(|s| s.to_str()).unwrap_or("layer");

    let mut shp_file = std::fs::File::open(path)?;
    let shp_len = shp_file.metadata()?.len();
    let mut head = [0u8; 100];
    shp_file.read_exact(&mut head).map_err(|_| not_a_shapefile())?;
    let mut layer = header_layer(&head, name).map_err(|_| not_a_shapefile())?;

    let prj = sidecar(base, "prj").as_deref().and_then(read_prj);
    if prj.is_some() {
        crate::crs::prefetch();
    }
    let cpg = read_cpg(base);
    let mut dbf = open_dbf_random(base, cpg.as_deref(), options.encoding.as_deref())?;
    if let Some((_, l, _)) = &dbf {
        declare_encoding(name, l.encoding);
        for f in &l.fields {
            layer.add_field(f.clone());
        }
    }
    let fields = layer.schema.len();
    let mut content = Vec::new();
    let mut record = Vec::new();
    let mut skipped = 0usize;

    if max != Some(0) && rect.0 <= rect.2 && rect.1 <= rect.3 {
        if let Some(candidates) = open_qix_candidates(base, rect, shp_len)? {
            for (fid, shp_off) in candidates {
                if max.is_some_and(|m| layer.features.len() >= m) {
                    break;
                }
                let Some(geometry) = read_indexed_shape_if_intersects(&mut shp_file, shp_len, shp_off, rect, method, &mut content)? else {
                    continue;
                };
                let Some(attributes) = read_dbf_slot(dbf.as_mut(), fid, fields, &mut record)? else {
                    continue;
                };
                if skipped < skip {
                    skipped += 1;
                    continue;
                }
                layer.push(Feature { fid: fid as u64, geometry: Some(geometry), attributes });
            }
        } else {
            let mut shp = std::io::BufReader::with_capacity(1 << 20, shp_file);
            let mut pos = 100u64;
            let mut fid = 0usize;
            while max.is_none_or(|m| layer.features.len() < m)
                && let Some((slot, geometry)) =
                    scan_next_shape_if_intersects(&mut shp, shp_len, &mut pos, &mut fid, rect, method, &mut content)?
            {
                let Some(attributes) = read_dbf_slot(dbf.as_mut(), slot, fields, &mut record)? else {
                    continue;
                };
                if skipped < skip {
                    skipped += 1;
                    continue;
                }
                layer.push(Feature { fid: slot as u64, geometry: Some(geometry), attributes });
            }
        }
    }

    apply_prj(&mut layer, prj.as_deref());
    Ok(layer)
}

/// Reads a shapefile from the contents of its `.shp`, `.dbf`, `.prj` and `.cpg` files. `name`
/// names the layer.
pub fn parse(
    shp: &[u8],
    dbf: Option<&[u8]>,
    prj: Option<&str>,
    cpg: Option<&str>,
    name: &str,
    options: &ShapefileOptions,
) -> Result<Layer> {
    let mut layer = header_layer(shp, name)?;
    let method = options.method();
    options.encoding()?;

    let mut geometries = Vec::new();
    let mut pos = 100;
    while pos + 8 <= shp.len() {
        let words = u32::from_be_bytes([shp[pos + 4], shp[pos + 5], shp[pos + 6], shp[pos + 7]]) as usize;
        let end = pos.checked_add(8).and_then(|p| words.checked_mul(2).and_then(|b| p.checked_add(b))).unwrap_or(shp.len()).min(shp.len());
        geometries.push(parse_shape(&shp[pos + 8..end], method));
        pos = end;
    }

    let (fields, records) = match dbf {
        Some(d) => {
            let (fields, records, encoding) = parse_dbf(d, cpg, options.encoding.as_deref())?;
            declare_encoding(name, encoding);
            (fields, records)
        }
        None => (Vec::new(), Vec::new()),
    };
    for f in fields {
        layer.add_field(f);
    }
    let n = if records.is_empty() { geometries.len() } else { records.len().max(geometries.len()) };
    let mut records = records.into_iter();
    let mut geometries = geometries.into_iter();
    for fid in 0..n {
        let geometry = geometries.next().flatten();
        // Past the DBF's records, empty attributes; a record the DBF marks deleted (`None`) is
        // skipped, and the next features keep their physical FIDs.
        let Some(attributes) = records.next().unwrap_or_else(|| Some(vec![FieldValue::Null; layer.schema.len()])) else {
            continue;
        };
        layer.push(Feature { fid: fid as u64, geometry, attributes });
    }
    apply_prj(&mut layer, prj);
    Ok(layer)
}

/// The layer of a `.shp` header (its first 100 bytes), without fields or features.
pub(crate) fn header_layer(shp: &[u8], name: &str) -> Result<Layer> {
    if shp.len() < 100 || u32::from_be_bytes([shp[0], shp[1], shp[2], shp[3]]) != 9994 {
        return Err(Error::InvalidData("not a shapefile".into()));
    }
    let shape_type = i32::from_le_bytes([shp[32], shp[33], shp[34], shp[35]]);
    let mut layer = Layer::new(name);
    layer.geom_type = match shape_type {
        1 | 11 | 21 => Some(GeometryType::Point),
        3 | 13 | 23 => Some(GeometryType::LineString),
        5 | 15 | 25 => Some(GeometryType::Polygon),
        8 | 18 | 28 => Some(GeometryType::MultiPoint),
        MULTIPATCH => Some(GeometryType::MultiPolygon),
        _ => None,
    };
    Ok(layer)
}

/// Sets a layer's CRS from a `.prj` file, as GDAL's Shapefile driver does (FindBestMatch()):
/// the EPSG CRS the `.prj` is identified as, and otherwise its definition.
///
/// A definition is kept as it is when it has the form of one (see `stored_crs::definition`), whether terrio
/// reads it or not, or when terrio reads it (`SpatialRef::parse_literal`) and it is not WKT: a
/// PROJ string, PROJJSON. WKT goes by its form alone, since the parser reads its first root and
/// not what follows. Any other text leaves the layer without a CRS, with a warning that quotes it;
/// an empty `.prj` leaves it without, silently, as no `.prj` does. A leading byte-order mark is not
/// part of the definition.
pub(crate) fn apply_prj(layer: &mut Layer, prj: Option<&str>) {
    let source = format!("{}.prj", layer.name);
    let Some(prj) = prj.and_then(|text| super::stored_crs::definition(text, Some(&source))) else { return };
    match SpatialRef::from_wkt(prj).epsg.and_then(|code| SpatialRef::from_epsg(code).ok()) {
        Some(s) => s.apply_to_layer(layer),
        None => {
            SpatialRef::from_wkt(prj).apply_to_layer(layer);
            layer.set_crs_wkt(Some(prj.to_string()));
        }
    }
}

/// Decodes a `.shp` record's content (after its 8-byte record header).
pub(crate) fn decode_shape(rec: &[u8], method: OrganizePolygons) -> Option<Geometry> {
    parse_shape(rec, method)
}

fn parse_shape(rec: &[u8], method: OrganizePolygons) -> Option<Geometry> {
    let i32_at = |o: usize| rec.get(o..o + 4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let f64_at = |o: usize| rec.get(o..o + 8).map(|b| f64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    let st = i32_at(0)?;
    if st == MULTIPATCH {
        return parse_multipatch(rec);
    }
    let (has_z, has_m) = (st / 10 == 1, st / 10 == 1 || st / 10 == 2);
    // M values below -1e38 mean "no data".
    let m_value = |v: Option<f64>| v.filter(|m| *m > -1e38);
    if st % 10 == 1 {
        let (x, y) = (f64_at(4)?, f64_at(12)?);
        let z = if has_z { f64_at(20) } else { None };
        let m = m_value(if has_z {
            f64_at(28)
        } else if has_m {
            f64_at(20)
        } else {
            None
        });
        return Some(Geometry::Point(Coord { x, y, z, m }));
    }
    if !matches!(st % 10, 3 | 5 | 8) {
        return None;
    }
    let multipoint = st % 10 == 8;
    let count = |o: usize| i32_at(o).and_then(|v| usize::try_from(v).ok());
    let (num_parts, num_points, parts_at) = if multipoint { (1, count(36)?, 40) } else { (count(36)?, count(40)?, 44) };
    // Counts the record cannot hold are corrupt (GDAL reads no geometry either).
    if num_parts > rec.len() / 4 || num_points > rec.len() / 16 {
        return None;
    }
    let points_at = parts_at + if multipoint { 0 } else { 4 * num_parts };
    let mut starts: Vec<usize> = if multipoint {
        vec![0]
    } else {
        (0..num_parts).map(|i| i32_at(parts_at + 4 * i).and_then(|v| usize::try_from(v).ok())).collect::<Option<_>>()?
    };
    starts.push(num_points);
    if !starts.windows(2).all(|w| w[0] <= w[1]) {
        return None;
    }
    let z_at = points_at + 16 * num_points + 16;
    let m_at = if has_z { z_at + 8 * num_points + 16 } else { z_at };
    let coords: Vec<Coord> = (0..num_points)
        .map(|i| {
            Some(Coord {
                x: f64_at(points_at + 16 * i)?,
                y: f64_at(points_at + 16 * i + 8)?,
                z: if has_z { f64_at(z_at + 8 * i) } else { None },
                m: if has_m { m_value(f64_at(m_at + 8 * i)) } else { None },
            })
        })
        .collect::<Option<_>>()?;
    let parts: Vec<Vec<Coord>> =
        starts.windows(2).filter(|w| w[0] < w[1] && w[1] <= coords.len()).map(|w| coords[w[0]..w[1]].to_vec()).collect();
    if parts.is_empty() {
        return None;
    }
    Some(match st % 10 {
        8 => Geometry::MultiPoint(coords),
        3 if parts.len() == 1 => Geometry::LineString(parts.into_iter().next()?),
        3 => Geometry::MultiLineString(parts),
        _ => organize(parts, method)?,
    })
}

/// Decodes an Esri Shapefile MultiPatch record (shape type 31) into a 3D `MultiPolygon`.
///
/// Follows the Esri Shapefile Technical Description (July 1998) and GDAL 3.13.3
/// (`ogr/ogrsf_frmts/shape/shape2ogr.cpp`):
/// - `TriangleStrip` (0) emits a triangle for every three consecutive vertices `[i, i+1, i+2]`.
/// - `TriangleFan` (1) emits a triangle `[0, i, i+1]` anchored at the part's first vertex.
/// - `OuterRing` (2) and `FirstRing` (4) start a new polygon exterior ring.
/// - `InnerRing` (3) and `Ring` (5) append an interior ring to the open ring polygon, or start a
///   new polygon when no ring polygon is open (such as at record start or after a triangle strip
///   or fan).
/// - Unknown part types (outside `0..=5`) are skipped and close any open ring polygon, while the
///   remaining valid parts of the record are still emitted; the record returns `None` if no
///   polygons remain. This matches GDAL's handling of unrecognized part types in mixed records.
/// - Optional M values (when present after the Z array and above `-1e38`) are preserved.
fn parse_multipatch(rec: &[u8]) -> Option<Geometry> {
    let i32_at = |o: usize| rec.get(o..o + 4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let f64_at = |o: usize| rec.get(o..o + 8).map(|b| f64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    let m_value = |v: Option<f64>| v.filter(|m| *m > -1e38);

    let num_parts = i32_at(36).and_then(|v| usize::try_from(v).ok())?;
    let num_points = i32_at(40).and_then(|v| usize::try_from(v).ok())?;
    if num_parts == 0 || num_points == 0 {
        return None;
    }

    let parts_at = 44usize;
    let part_types_at = parts_at.checked_add(num_parts.checked_mul(4)?)?;
    let points_at = part_types_at.checked_add(num_parts.checked_mul(4)?)?;
    let z_range_at = points_at.checked_add(num_points.checked_mul(16)?)?;
    let z_at = z_range_at.checked_add(16)?;
    let z_end = z_at.checked_add(num_points.checked_mul(8)?)?;
    if z_end > rec.len() {
        return None;
    }

    let m_at = z_end.checked_add(16);
    let has_m = m_at.and_then(|o| o.checked_add(num_points.checked_mul(8)?)).is_some_and(|m_end| m_end <= rec.len());

    let mut starts: Vec<usize> =
        (0..num_parts).map(|i| i32_at(parts_at + 4 * i).and_then(|v| usize::try_from(v).ok())).collect::<Option<_>>()?;
    starts.push(num_points);
    if !starts.windows(2).all(|w| w[0] <= w[1]) {
        return None;
    }
    let part_types: Vec<i32> = (0..num_parts).map(|i| i32_at(part_types_at + 4 * i)).collect::<Option<_>>()?;

    let coords: Vec<Coord> = (0..num_points)
        .map(|i| {
            Some(Coord {
                x: f64_at(points_at + 16 * i)?,
                y: f64_at(points_at + 16 * i + 8)?,
                z: Some(f64_at(z_at + 8 * i)?),
                m: if has_m { m_value(f64_at(m_at? + 8 * i)) } else { None },
            })
        })
        .collect::<Option<_>>()?;

    let mut polygons: Vec<(Ring, Vec<Ring>)> = Vec::new();
    let mut open_ring_polygon = false;

    for (part_type, span) in part_types.into_iter().zip(starts.windows(2)) {
        let slice = &coords[span[0]..span[1]];
        match part_type {
            PART_TRIANGLE_STRIP => {
                open_ring_polygon = false;
                for tri in slice.windows(3) {
                    polygons.push((Ring::new(tri.to_vec()), Vec::new()));
                }
            }
            PART_TRIANGLE_FAN => {
                open_ring_polygon = false;
                if slice.len() >= 3 {
                    let origin = &slice[0];
                    for pair in slice[1..].windows(2) {
                        polygons.push((Ring::new(vec![origin.clone(), pair[0].clone(), pair[1].clone()]), Vec::new()));
                    }
                }
            }
            PART_OUTER_RING | PART_FIRST_RING => {
                if slice.is_empty() {
                    open_ring_polygon = false;
                } else {
                    polygons.push((open_ring(slice.to_vec()), Vec::new()));
                    open_ring_polygon = true;
                }
            }
            PART_INNER_RING | PART_RING => {
                if !slice.is_empty() {
                    if open_ring_polygon && let Some((_, interiors)) = polygons.last_mut() {
                        interiors.push(open_ring(slice.to_vec()));
                    } else {
                        polygons.push((open_ring(slice.to_vec()), Vec::new()));
                        open_ring_polygon = true;
                    }
                }
            }
            _ => {
                open_ring_polygon = false;
            }
        }
    }

    if polygons.is_empty() { None } else { Some(Geometry::MultiPolygon(polygons)) }
}

/// Groups a polygon record's rings into polygons by `method`. Since 3.13, GDAL first splits the
/// self-touching rings of a record of several parts, whatever the method (see [`split_parts`]).
fn organize(parts: Vec<Vec<Coord>>, method: OrganizePolygons) -> Option<Geometry> {
    let clockwise = |cs: &[Coord]| Ring::new(cs.to_vec()).signed_area() <= 0.0;
    match method {
        OrganizePolygons::OnlyCcw => Some(organize_rings(parts)),
        OrganizePolygons::Containment => super::polygons_from_rings(split_parts(parts).0),
        // As GDAL, which takes this method only when the first ring is clockwise, and which, when
        // it splits a ring, organizes them as it does for ONLY_CCW.
        OrganizePolygons::CcwInnerJustAfterCwOuter if !parts.first().is_some_and(|cs| clockwise(cs)) || split_parts(parts.clone()).1 => {
            Some(organize_rings(parts))
        }
        OrganizePolygons::CcwInnerJustAfterCwOuter => {
            let mut polygons: Vec<(Ring, Vec<Ring>)> = Vec::new();
            for cs in parts {
                let exterior = clockwise(&cs);
                match polygons.last_mut() {
                    Some((_, holes)) if !exterior => holes.push(open_ring(cs)),
                    _ => polygons.push((open_ring(cs), Vec::new())),
                }
            }
            Some(polygon_or_multi(polygons))
        }
        OrganizePolygons::Skip => Some(polygon_or_multi(split_parts(parts).0.into_iter().map(|cs| (open_ring(cs), Vec::new())).collect())),
    }
}

/// Strips a spatially closing vertex before [`split_self_touching`] so a distinct closing M does
/// not look like a duplicate start vertex to the 2D loop splitter, while keeping that closing M
/// intact when the ring is not split.
fn split_ring_for_self_touching(mut cs: Vec<Coord>, split: bool) -> (Vec<Coord>, Vec<Vec<Coord>>) {
    let distinct_closing = if cs.len() > 1 && crate::vector::coord_spatial_eq(&cs[0], &cs[cs.len() - 1]) {
        let last = cs.pop().unwrap();
        (!crate::vector::coord_eq(&cs[0], &last)).then_some(last)
    } else {
        None
    };
    let (mut ring, loops) = if split { split_self_touching(cs) } else { (cs, Vec::new()) };
    if loops.is_empty()
        && let Some(last) = distinct_closing
    {
        ring.push(last);
    }
    (ring, loops)
}

/// The rings of a record as GDAL's `organizePolygons` takes them since 3.13: in a record of
/// several parts, each ring that touches itself to enclose loops (see [`split_self_touching`]) is
/// replaced by its pieces, after the other rings. Also whether a ring was split.
fn split_parts(parts: Vec<Vec<Coord>>) -> (Vec<Vec<Coord>>, bool) {
    if parts.len() < 2 {
        return (parts, false);
    }
    let mut rings = Vec::with_capacity(parts.len());
    let mut pieces = Vec::new();
    for cs in parts {
        match split_ring_for_self_touching(cs, true) {
            (ring, loops) if loops.is_empty() => rings.push(ring),
            (ring, loops) => {
                pieces.push(ring);
                pieces.extend(loops);
            }
        }
    }
    let split = !pieces.is_empty();
    rings.extend(pieces);
    (rings, split)
}

/// One polygon as a polygon, several as a multipolygon.
fn polygon_or_multi(mut polygons: Vec<(Ring, Vec<Ring>)>) -> Geometry {
    if polygons.len() == 1 {
        let (exterior, interiors) = polygons.pop().unwrap_or_default();
        Geometry::Polygon { exterior, interiors }
    } else {
        Geometry::MultiPolygon(polygons)
    }
}

/// Groups rings into polygons: clockwise rings are exteriors, and each counter-clockwise ring is
/// a hole of the smallest exterior containing it.
fn organize_rings(parts: Vec<Vec<Coord>>) -> Geometry {
    // GDAL organizes, and since 3.13 splits self-touching rings, only in records of several parts.
    let several = parts.len() > 1;
    let mut rings: Vec<Ring> = Vec::with_capacity(parts.len());
    let mut split_loops: Vec<Ring> = Vec::new();
    for cs in parts {
        let (ring, loops) = split_ring_for_self_touching(cs, several);
        rings.push(Ring::new(ring));
        split_loops.extend(loops.into_iter().map(Ring::new));
    }
    // After the stored rings, where GDAL puts them.
    rings.extend(split_loops);
    let (mut exteriors, mut holes): (Vec<Ring>, Vec<Ring>) = rings.into_iter().partition(|r| r.signed_area() <= 0.0);
    if exteriors.is_empty() {
        // Wrongly wound: take every ring as an exterior.
        exteriors = std::mem::take(&mut holes);
    }
    let mut polygons: Vec<(Ring, Vec<Ring>)> = exteriors.into_iter().map(|r| (r, Vec::new())).collect();
    for h in holes {
        // Tested at the midpoint of the hole's first edge (to the first vertex that differs, as
        // the first may be repeated): a vertex of a hole may lie on the exterior (a hole may touch
        // it), where the even-odd test is unreliable.
        let Some(a) = h.0.first() else { continue };
        let b = h.0.iter().find(|b| (b.x, b.y) != (a.x, a.y)).unwrap_or(a);
        let (x, y) = ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
        let owner = polygons
            .iter()
            .enumerate()
            .filter(|(_, (e, _))| ring_contains(e, x, y))
            .min_by(|a, b| a.1.0.signed_area().abs().total_cmp(&b.1.0.signed_area().abs()))
            .map(|(i, _)| i);
        match owner {
            Some(i) => polygons[i].1.push(h),
            None => polygons.push((Ring::new(h.0.into_iter().rev().collect()), Vec::new())),
        }
    }
    polygon_or_multi(polygons)
}

/// Splits off the loops of an Esri ring that touches itself at a vertex to enclose them. Esri
/// accepts such a ring; OGC simple features don't. Since 3.13, GDAL makes it valid in
/// `organizePolygons` when GEOS finds it valid under `ALLOW_SELFTOUCHING_RING_FORMING_HOLE`.
///
/// `cs` is an open ring, without its closing vertex. It is cut into cycles at each vertex it
/// passes twice: the loops between two occurrences of a vertex, and the rest, which holds the
/// stored start. The cycle with the largest area is the outer one, wherever the ring starts; the
/// ring is split when every other cycle has an area, winds the other way round and lies inside
/// it: holes of an exterior, or islands inside a hole part. The outer cycle and the others are
/// returned. Otherwise (a figure-eight, a loop outside, a spike) the ring is returned as it is,
/// with no others, as it is when it never touches itself. Consecutive duplicate points are not
/// loops.
///
/// The rings start where GEOS's polygonizer, which rebuilds them for GDAL, starts them: one vertex
/// after the stored start for the rest when it is the outer cycle, and otherwise one vertex after
/// the vertex a cycle hangs from. When the rest is inside, it comes after the loops.
fn split_self_touching(cs: Vec<Coord>) -> (Vec<Coord>, Vec<Vec<Coord>>) {
    // `+ 0.0` makes -0.0 and 0.0 the same vertex, as GDAL's comparison of doubles does.
    let key = |c: &Coord| ((c.x + 0.0).to_bits(), (c.y + 0.0).to_bits());
    let mut path: Vec<Coord> = Vec::with_capacity(cs.len());
    let mut at: HashMap<(u64, u64), usize> = HashMap::with_capacity(cs.len());
    let mut loops: Vec<Vec<Coord>> = Vec::new();
    for c in &cs {
        match at.get(&key(c)) {
            Some(&i) if i + 1 == path.len() => {}
            Some(&i) => {
                let mut lp = vec![path[i].clone()];
                lp.extend(path.split_off(i + 1));
                for removed in &lp[1..] {
                    at.remove(&key(removed));
                }
                loops.push(lp);
            }
            None => {
                at.insert(key(c), path.len());
                path.push(c.clone());
            }
        }
    }
    if loops.is_empty() {
        return (cs, Vec::new());
    }
    // The rest first, then the loops, each starting at the vertex it hangs from.
    let mut cycles = Vec::with_capacity(loops.len() + 1);
    cycles.push(path);
    cycles.append(&mut loops);
    let areas: Vec<f64> = cycles.iter().map(|c| Ring::new(c.clone()).signed_area()).collect();
    let Some(outer_i) = (0..cycles.len()).max_by(|&a, &b| areas[a].abs().total_cmp(&areas[b].abs())) else {
        return (cs, Vec::new());
    };
    let outer = areas[outer_i];
    let split = {
        let shell = Ring::new(cycles[outer_i].clone());
        // Tested at the midpoint of a cycle's first edge: its first vertex may lie on the outer
        // cycle, and no cycle holds consecutive duplicates, so the edge has a length.
        let inside = |i: usize| {
            let c = &cycles[i];
            c.len() >= 3
                && areas[i] != 0.0
                && (areas[i] > 0.0) != (outer > 0.0)
                && ring_contains(&shell, (c[0].x + c[1].x) / 2.0, (c[0].y + c[1].y) / 2.0)
        };
        outer != 0.0 && cycles[outer_i].len() >= 3 && (0..cycles.len()).filter(|&i| i != outer_i).all(inside)
    };
    if !split {
        return (cs, Vec::new());
    }
    let mut rest = cycles.remove(0);
    for lp in &mut cycles {
        lp.rotate_left(1);
    }
    if outer_i == 0 {
        rest.rotate_left(1);
        return (rest, cycles);
    }
    // The outer cycle is a loop, as when the stored ring starts inside a hole: the rest hangs from
    // the outer cycle's vertex, now its last, and starts one vertex after it.
    let outer = cycles.remove(outer_i - 1);
    if let Some(k) = outer.last().and_then(|t| rest.iter().position(|c| (c.x, c.y) == (t.x, t.y))) {
        rest.rotate_left(k + 1);
    }
    cycles.push(rest);
    (outer, cycles)
}

/// Whether a point is inside a ring (even-odd rule).
pub(crate) fn ring_contains(r: &Ring, x: f64, y: f64) -> bool {
    let cs = &r.0;
    let mut inside = false;
    let mut j = cs.len().wrapping_sub(1);
    for i in 0..cs.len() {
        let (a, b) = (&cs[i], &cs[j]);
        if (a.y > y) != (b.y > y) && x < (b.x - a.x) * (y - a.y) / (b.y - a.y) + a.x {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// The encoding of a `.dbf` file's text, decided as GDAL's Shapefile driver decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbfEncoding {
    Utf8,
    /// A single-byte code page: the characters of bytes 0x80 to 0xFF.
    Table(&'static [char; 128]),
    /// A multi-byte code page: 932, 936, 949 or 950.
    Cjk(u16),
    /// GDAL does not recode the text (no `.cpg`, no language driver id, or an encoding it cannot
    /// recode from): its bytes reach the caller as they are, and pyogrio decodes them as
    /// ISO-8859-1.
    Raw,
}

#[path = "shapefile_codepages.rs"]
mod codepages;

#[path = "shapefile_cjk.rs"]
mod cjk;

/// Upper half for US-ASCII: bytes 0x80..=0xFF are undefined and skipped on decode.
const ASCII: [char; 128] = [codepages::UNDEFINED; 128];

thread_local! {
    /// The `(layer_name, pyogrio_encoding)` pairs (`"UTF-8"` or `"ISO-8859-1"`) of Shapefile
    /// layers read on this thread inside [`with_declared_encodings`]; `None` outside it.
    static DECLARED_ENCODINGS: std::cell::RefCell<Option<Vec<(String, &'static str)>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f`, an open of vector datasets, and returns with its result the `(layer_name, encoding)`
/// pairs pyogrio's `read_info` reports (`"UTF-8"` when native UTF-8 or recoded to UTF-8,
/// `"ISO-8859-1"` when unrecoded bytes are left as Latin-1) for each Shapefile `.dbf` that `f`
/// opened on this thread.
pub fn with_declared_encodings<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, &'static str)>) {
    /// Restores the enclosing call's record, also when `f` panics.
    struct Scope(Option<Vec<(String, &'static str)>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            let outer = self.0.take();
            DECLARED_ENCODINGS.with(|d| *d.borrow_mut() = outer);
        }
    }
    let scope = Scope(DECLARED_ENCODINGS.with(|d| d.replace(Some(Vec::new()))));
    let out = f();
    let declared = DECLARED_ENCODINGS.with(|d| d.borrow_mut().take()).unwrap_or_default();
    drop(scope);
    (out, declared)
}

/// Records a resolved `.dbf` encoding for `layer_name` under [`with_declared_encodings`].
pub(crate) fn declare_encoding(layer_name: &str, encoding: DbfEncoding) {
    DECLARED_ENCODINGS.with(|d| {
        if let Some(encodings) = d.borrow_mut().as_mut() {
            encodings.push((layer_name.to_string(), encoding.pyogrio_name()));
        }
    });
}

impl DbfEncoding {
    /// The encoding of a `.dbf` given an explicit open-option override (`ENCODING`), its `.cpg`
    /// text (its first line counts, with any leading UTF-8 BOM skipped) and its header's language
    /// driver id `ldid` (byte 29).
    ///
    /// Precedence matches GDAL 3.13.3 (`ogrshapelayer.cpp`): explicit `ENCODING` open option,
    /// then `SHAPE_ENCODING` configuration option (an empty string disables recoding), then `.cpg`,
    /// then `ldid`, else unrecoded (`Raw`).
    pub(crate) fn resolve(override_encoding: Option<&str>, cpg: Option<&str>, ldid: u8) -> Result<Self> {
        if let Some(enc) = override_encoding {
            return Self::parse_explicit(enc);
        }
        if let Some(env) = crate::config::get_including_empty("SHAPE_ENCODING") {
            let trimmed = env.strip_prefix('\u{feff}').unwrap_or(&env).trim();
            if trimmed.is_empty() {
                return Ok(Self::Raw);
            }
            return Ok(Self::from_code_page(trimmed).unwrap_or(Self::Raw));
        }
        let cpg_line = cpg
            .map(|c| c.strip_prefix('\u{feff}').unwrap_or(c).split(['\n', '\r', '\0']).next().unwrap_or_default().trim())
            .filter(|c| !c.is_empty());
        if let Some(c) = cpg_line {
            return Ok(Self::from_code_page(c).unwrap_or(Self::Raw));
        }
        if ldid != 0 {
            return Ok(Self::from_ldid(ldid));
        }
        Ok(Self::Raw)
    }

    /// Parses an explicit encoding override (`ENCODING` open option or `encoding=` argument).
    /// Rejects empty or unrecognized names instead of silently falling back to unrecoded bytes.
    pub(crate) fn parse_explicit(value: &str) -> Result<Self> {
        Self::from_code_page_strict(value).ok_or_else(|| Error::InvalidArgument(format!("unsupported shapefile encoding '{value}'")))
    }

    /// The encoding name pyogrio's `read_info` reports for a Shapefile decoded with this
    /// encoding: `"ISO-8859-1"` when bytes are not recoded (`Raw`, matching GDAL's
    /// `OLCStringsAsUTF8 == false`), and `"UTF-8"` otherwise (native UTF-8 or recoded to UTF-8).
    pub(crate) fn pyogrio_name(self) -> &'static str {
        match self {
            Self::Raw => "ISO-8859-1",
            Self::Utf8 | Self::Table(_) | Self::Cjk(_) => "UTF-8",
        }
    }

    /// Strict parser for explicit encoding names: exact code page numbers (`65001`, `1252`,
    /// `ANSI 1252`), `8859...`, or known encoding names/aliases. Rejects trailing garbage.
    fn from_code_page_strict(c: &str) -> Option<Self> {
        Self::parse_strict_with_name(c).map(|(enc, _)| enc)
    }

    /// Like [`Self::from_code_page_strict`], returning both the [`DbfEncoding`] and the canonical
    /// glibc/iconv encoding name (such as `"UTF-8"`, `"CP1252"`, `"ISO-8859-1"`, `"CP932"`).
    fn parse_strict_with_name(c: &str) -> Option<(Self, String)> {
        let c = c.strip_prefix('\u{feff}').unwrap_or(c).trim();
        if c.is_empty() {
            return None;
        }
        let upper = c.to_ascii_uppercase();
        let number = upper.strip_prefix("ANSI ").unwrap_or(&upper).trim();
        if !number.is_empty() && number.len() <= 9 && number.bytes().all(|b| b.is_ascii_digit()) {
            let n: u32 = number.parse().ok()?;
            if n == 65001 {
                return Some((Self::Utf8, "UTF-8".into()));
            }
            if (437..=950).contains(&n) || (1250..=1258).contains(&n) {
                return Self::from_iconv_name_with_canonical(&format!("CP{n}"));
            }
        }
        if let Some(rest) = upper.strip_prefix("8859") {
            let suffix = rest.strip_prefix('-').or_else(|| rest.strip_prefix('_')).unwrap_or(rest);
            return Self::from_iconv_name_with_canonical(&format!("ISO-8859-{suffix}"));
        }
        Self::from_iconv_name_with_canonical(&upper)
    }

    /// GDAL's `OGRShapeLayer::ConvertCodePage` of a `.cpg` or `SHAPE_ENCODING` value, plus
    /// `65001` (the Windows UTF-8 code page) and leading UTF-8 BOM handling: exact names via
    /// [`Self::from_code_page_strict`], else leading code page numbers (as `atoi` reads them) of
    /// 437 to 950, 1250 to 1258, or 65001, or a `UTF-8...` prefix.
    fn from_code_page(c: &str) -> Option<Self> {
        let c = c.strip_prefix('\u{feff}').unwrap_or(c).trim();
        if c.is_empty() {
            return None;
        }
        if let Some(enc) = Self::from_code_page_strict(c) {
            return Some(enc);
        }
        let upper = c.to_ascii_uppercase();
        // ESRI writes `ANSI 1252`, which GDAL reads as the code page number.
        let number = upper.strip_prefix("ANSI ").unwrap_or(&upper);
        let digits: String = number.trim_start().chars().take_while(char::is_ascii_digit).take(9).collect();
        let n: u32 = digits.parse().unwrap_or(0);
        if n == 65001 {
            return Some(Self::Utf8);
        }
        if (437..=950).contains(&n) || (1250..=1258).contains(&n) {
            return Self::from_iconv_name(&format!("CP{n}"));
        }
        if upper.starts_with("UTF-8") {
            return Some(Self::Utf8);
        }
        None
    }

    /// The encoding known by `name` (upper case), for the encodings terrio decodes; `None` when
    /// unrecognized.
    fn from_iconv_name(name: &str) -> Option<Self> {
        Self::from_iconv_name_with_canonical(name).map(|(enc, _)| enc)
    }

    /// Like [`Self::from_iconv_name`], also returning the canonical glibc/iconv name for GDAL.
    fn from_iconv_name_with_canonical(name: &str) -> Option<(Self, String)> {
        let iso = |n: &str| format!("ISO-8859-{n}");
        let canonical = match name {
            "UTF-8" | "UTF8" | "UTF_8" | "CP65001" | "CP-65001" | "CP_65001" | "WINDOWS-65001" | "WINDOWS_65001" => {
                return Some((Self::Utf8, "UTF-8".into()));
            }
            "ASCII" | "US-ASCII" | "US_ASCII" | "ANSI_X3.4-1968" | "ISO646-US" => {
                return Some((Self::Table(&ASCII), "ASCII".into()));
            }
            // Multi-byte CJK code pages (tables match glibc's iconv as GDAL uses it).
            // glibc's `SJIS`/`SHIFT_JIS` uses a different table from CP932 (for example `81 60`
            // -> U+301C instead of U+FF5E, `81 61` -> U+2016 instead of U+2225, and `5C` ->
            // U+00A5), so only the CP932 spellings (`CP932`, `WINDOWS-31J`, `MS932`, `932`) are
            // accepted here.
            "CP932" | "CP-932" | "CP_932" | "WINDOWS-31J" | "WINDOWS_31J" | "MS932" => {
                return Some((Self::Cjk(932), "CP932".into()));
            }
            "CP936" | "CP-936" | "CP_936" | "GBK" | "MS936" | "WINDOWS-936" | "WINDOWS_936" => {
                return Some((Self::Cjk(936), "CP936".into()));
            }
            "CP949" | "CP-949" | "CP_949" | "UHC" | "MS949" | "WINDOWS-949" | "WINDOWS_949" => {
                return Some((Self::Cjk(949), "CP949".into()));
            }
            "CP950" | "CP-950" | "CP_950" | "BIG5" | "BIG-5" | "BIG_5" | "MS950" | "WINDOWS-950" | "WINDOWS_950" => {
                return Some((Self::Cjk(950), "CP950".into()));
            }
            "LATIN1" | "LATIN-1" | "LATIN_1" | "L1" | "ISO88591" | "ISO-IR-100" | "CP819" | "IBM819" => iso("1"),
            "LATIN2" | "LATIN-2" | "LATIN_2" | "L2" => iso("2"),
            "LATIN3" | "LATIN-3" | "LATIN_3" | "L3" => iso("3"),
            "LATIN4" | "LATIN-4" | "LATIN_4" | "L4" => iso("4"),
            "CYRILLIC" => iso("5"),
            "ARABIC" => iso("6"),
            "GREEK" => iso("7"),
            "HEBREW" => iso("8"),
            "LATIN5" | "LATIN-5" | "LATIN_5" | "L5" => iso("9"),
            "LATIN6" | "LATIN-6" | "LATIN_6" | "L6" => iso("10"),
            "LATIN7" | "LATIN-7" | "LATIN_7" | "L7" => iso("13"),
            "LATIN8" | "LATIN-8" | "LATIN_8" | "L8" => iso("14"),
            "LATIN9" | "LATIN-9" | "LATIN_9" | "L9" => iso("15"),
            "LATIN10" | "LATIN-10" | "LATIN_10" | "L10" => iso("16"),
            "KOI8-R" | "KOI8_R" | "KOI8R" => "KOI8-R".into(),
            "KOI8-U" | "KOI8_U" | "KOI8U" => "KOI8-U".into(),
            "MS-ANSI" => "CP1252".into(),
            "MS-EE" => "CP1250".into(),
            "MS-CYRL" => "CP1251".into(),
            "MS-GREEK" => "CP1253".into(),
            "MS-TURK" => "CP1254".into(),
            "MS-HEBR" => "CP1255".into(),
            "MS-ARAB" => "CP1256".into(),
            "WINBALTRIM" => "CP1257".into(),
            n => {
                if let Some(cp) = n
                    .strip_prefix("WINDOWS-")
                    .or_else(|| n.strip_prefix("WINDOWS_"))
                    .or_else(|| n.strip_prefix("WINDOWS"))
                    .or_else(|| n.strip_prefix("WIN-"))
                    .or_else(|| n.strip_prefix("WIN_"))
                    .or_else(|| n.strip_prefix("WIN"))
                    .or_else(|| n.strip_prefix("IBM-"))
                    .or_else(|| n.strip_prefix("IBM_"))
                    .or_else(|| n.strip_prefix("IBM"))
                    .or_else(|| n.strip_prefix("CP-"))
                    .or_else(|| n.strip_prefix("CP_"))
                {
                    format!("CP{cp}")
                } else if let Some(rest) = n
                    .strip_prefix("ISO-8859-")
                    .or_else(|| n.strip_prefix("ISO-8859_"))
                    .or_else(|| n.strip_prefix("ISO_8859-"))
                    .or_else(|| n.strip_prefix("ISO_8859_"))
                    .or_else(|| n.strip_prefix("ISO8859-"))
                    .or_else(|| n.strip_prefix("ISO8859_"))
                    .or_else(|| n.strip_prefix("ISO8859"))
                {
                    iso(rest)
                } else {
                    n.to_string()
                }
            }
        };
        codepages::table(&canonical).map(|t| (Self::Table(t), canonical))
    }

    /// GDAL's code page of a DBF language driver id (`LDID/<n>`).
    fn from_ldid(ldid: u8) -> Self {
        let cp = match ldid {
            87 => return Self::from_iconv_name("ISO-8859-1").unwrap_or(Self::Raw),
            1 | 11 | 13 | 15 | 18 | 21 | 24 | 25 | 27 => 437,
            2 | 10 | 14 | 16 | 20 | 22 | 26 | 29 | 37 | 55 => 850,
            3 | 88 | 89 => 1252,
            8 | 17 | 23 | 102 => 865,
            19 | 123 => 932,
            28 | 108 => 863,
            31 | 34 | 35 | 64 | 100 | 135 => 852,
            36 => 860,
            38 | 101 => 866,
            77 | 122 => 936,
            78 | 121 => 949,
            79 | 120 => 950,
            80 | 124 => 874,
            103 => 861,
            106 | 134 => 737,
            107 | 136 => 857,
            200 => 1250,
            201 => 1251,
            202 => 1254,
            203 => 1253,
            204 => 1257,
            _ => return Self::Raw,
        };
        Self::from_iconv_name(&format!("CP{cp}")).unwrap_or(Self::Raw)
    }

    /// Decodes text in this encoding. Invalid UTF-8 is replaced; bytes a code page leaves
    /// undefined are skipped, as iconv's recoding in GDAL skips them.
    pub(crate) fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Self::Raw => bytes.iter().map(|&b| b as char).collect(),
            Self::Table(t) => bytes
                .iter()
                .map(|&b| if b < 0x80 { b as char } else { t[usize::from(b - 0x80)] })
                .filter(|&c| c != codepages::UNDEFINED)
                .collect(),
            Self::Cjk(cp) => decode_cjk(cp, bytes),
        }
    }
}

/// Validates an explicit Shapefile encoding override and returns its canonical glibc/iconv name
/// (such as `"UTF-8"`, `"CP1252"`, `"ISO-8859-1"`, `"CP932"`) for forwarding to GDAL's `ENCODING`
/// open option.
#[cfg(any(feature = "gdal", test))]
pub(crate) fn canonical_encoding_name(value: &str) -> Result<String> {
    DbfEncoding::parse_strict_with_name(value)
        .map(|(_, name)| name)
        .ok_or_else(|| Error::InvalidArgument(format!("unsupported shapefile encoding '{value}'")))
}

/// Decodes a multi-byte code page as GDAL's recoding (glibc's iconv) does: `encoding_rs`'s
/// decoder where the two agree, glibc's differences from [`cjk`], and iconv's error handling in
/// GDAL: a byte that starts no character is skipped, and a character cut by the end of the text
/// ends it.
fn decode_cjk(cp: u16, bytes: &[u8]) -> String {
    use std::cmp::Ordering;
    let (encoding, invalid, chars, swallowed) = match cp {
        932 => (encoding_rs::SHIFT_JIS, cjk::INVALID_932, cjk::CHARS_932, cjk::SWALLOWED_932),
        936 => (encoding_rs::GBK, cjk::INVALID_936, cjk::CHARS_936, cjk::SWALLOWED_936),
        949 => (encoding_rs::EUC_KR, cjk::INVALID_949, cjk::CHARS_949, cjk::SWALLOWED_949),
        _ => (encoding_rs::BIG5, cjk::INVALID_950, cjk::CHARS_950, cjk::SWALLOWED_950),
    };
    // The character glibc decodes from `seq` (one byte, or a lead byte and a trail byte), whose
    // code is `code`.
    let glibc = |code: u16, seq: &[u8]| -> Option<char> {
        let rejected = invalid.binary_search_by(|&(a, b)| {
            if code < a {
                Ordering::Greater
            } else if code > b {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        });
        if rejected.is_ok() {
            return None;
        }
        if let Ok(i) = chars.binary_search_by_key(&code, |&(c, _)| c) {
            return Some(chars[i].1);
        }
        let text = encoding.decode_without_bom_handling_and_without_replacement(seq)?;
        let mut it = text.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        }
    };
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            out.push(char::from(b));
            i += 1;
        } else if let Some(c) = glibc(u16::from(b), &bytes[i..=i]) {
            out.push(c);
            i += 1;
        } else if let Some(&t) = bytes.get(i + 1) {
            let code = u16::from_be_bytes([b, t]);
            if swallowed.contains(&code) {
                // glibc consumes the two bytes, writes nothing and reports an error: GDAL skips
                // one more byte.
                i += 3;
                continue;
            }
            match glibc(code, &bytes[i..i + 2]) {
                Some(c) => {
                    out.push(c);
                    i += 2;
                }
                None => i += 1,
            }
        } else {
            break;
        }
    }
    out
}

/// The fields and record layout of a `.dbf` file.
pub(crate) struct DbfLayout {
    /// The fields.
    pub fields: Vec<FieldDef>,
    layout: Vec<(usize, usize, u8)>,
    pub(crate) encoding: DbfEncoding,
    /// The number of records the header declares.
    pub count: usize,
    /// The length of the header, where the records start.
    pub header_len: usize,
    /// The length of a record.
    pub record_len: usize,
}

/// The length of a `.dbf` header from its first 32 bytes.
pub(crate) fn dbf_header_len(d: &[u8]) -> Result<usize> {
    if d.len() < 32 {
        return Err(Error::InvalidData("truncated .dbf file".into()));
    }
    Ok(u16::from_le_bytes([d[8], d[9]]) as usize)
}

/// Reads a `.dbf` header (`d` holds at least the header).
pub(crate) fn dbf_layout(d: &[u8], cpg: Option<&str>, encoding_override: Option<&str>) -> Result<DbfLayout> {
    let header_len = dbf_header_len(d)?;
    let encoding = DbfEncoding::resolve(encoding_override, cpg, d[29])?;
    let count = u32::from_le_bytes([d[4], d[5], d[6], d[7]]) as usize;
    let record_len = u16::from_le_bytes([d[10], d[11]]) as usize;
    let mut fields = Vec::new();
    let mut layout = Vec::new();
    let mut offset = 1;
    let mut pos = 32;
    while pos + 32 <= d.len().min(header_len) && d[pos] != 0x0D {
        let raw = &d[pos..pos + 11];
        let name = encoding.decode(&raw[..raw.iter().position(|&b| b == 0).unwrap_or(11)]).trim().to_string();
        let kind = d[pos + 11];
        let width = d[pos + 16] as usize;
        let decimals = d[pos + 17] as usize;
        // As shapelib and GDAL type them: numbers without decimals are integers below 19 digits.
        let t = match kind {
            b'N' | b'F' if decimals == 0 && width < 19 => FieldType::Integer,
            b'N' | b'F' | b'O' => FieldType::Float,
            b'I' => FieldType::Integer,
            b'L' => FieldType::Boolean,
            b'D' => FieldType::Date,
            _ => FieldType::Text,
        };
        let mut def = FieldDef::new(name, t).width(width);
        if t == FieldType::Float {
            def = def.precision(decimals);
        }
        fields.push(def);
        layout.push((offset, width, kind));
        offset += width;
        pos += 32;
    }
    Ok(DbfLayout { fields: super::unique_field_defs(fields).collect(), layout, encoding, count, header_len, record_len })
}

impl DbfLayout {
    /// Decodes a record, with shapelib's rules for null values and blanks as GDAL builds it
    /// (`TRIM_DBF_WHITESPACE`: text loses its leading and trailing spaces).
    pub(crate) fn record(&self, rec: &[u8]) -> Vec<FieldValue> {
        let encoding = self.encoding;
        self.layout
            .iter()
            .zip(&self.fields)
            .map(|(&(off, width, kind), def)| {
                let raw = rec.get(off..(off + width).min(rec.len())).unwrap_or_default();
                if kind == b'I' && raw.len() == 4 {
                    return FieldValue::Integer(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as i64);
                }
                let raw = raw.split(|&b| b == 0).next().unwrap_or_default();
                let start = raw.iter().position(|&b| b != b' ').unwrap_or(raw.len());
                let end = raw.iter().rposition(|&b| b != b' ').map_or(start, |e| e + 1);
                let v = &raw[start..end];
                let null = match kind {
                    b'N' | b'F' => v.first() == Some(&b'*') || v.is_empty(),
                    b'D' => v.is_empty() || v.starts_with(b"00000000") || v == b"0",
                    b'L' => v.first() == Some(&b'?'),
                    _ => v.is_empty(),
                };
                if null {
                    return FieldValue::Null;
                }
                let ascii = || std::str::from_utf8(v).unwrap_or_default();
                match def.field_type {
                    FieldType::Integer => ascii().parse().map(FieldValue::Integer).unwrap_or(FieldValue::Null),
                    FieldType::Float => ascii().parse().map(FieldValue::Float).unwrap_or(FieldValue::Null),
                    FieldType::Boolean => FieldValue::Boolean(matches!(v.first(), Some(b'T' | b't' | b'Y' | b'y'))),
                    FieldType::Date if v.len() == 8 && v.iter().all(u8::is_ascii_digit) => {
                        let v = ascii();
                        FieldValue::Date(format!("{}-{}-{}", &v[..4], &v[4..6], &v[6..]))
                    }
                    FieldType::Date => FieldValue::Null,
                    _ => FieldValue::Text(encoding.decode(v)),
                }
            })
            .collect()
    }
}

/// A physical DBF slot; None marks a deleted record.
type DbfRecord = Option<Vec<FieldValue>>;

/// Parses a `.dbf` file into field definitions, records and its resolved encoding.
fn parse_dbf(d: &[u8], cpg: Option<&str>, encoding_override: Option<&str>) -> Result<(Vec<FieldDef>, Vec<DbfRecord>, DbfEncoding)> {
    let l = dbf_layout(d, cpg, encoding_override)?;
    let encoding = l.encoding;
    let records = read_dbf_records(d, &l, |rec| l.record(rec))?;
    Ok((l.fields, records, encoding))
}

/// Collect physical slots, invoking the record factory only for live records.
fn read_dbf_records(d: &[u8], l: &DbfLayout, make_record: impl Fn(&[u8]) -> Vec<FieldValue> + Sync) -> Result<Vec<DbfRecord>> {
    // The header's record count is not trusted: only the records the file holds are read, and
    // their list is allocated fallibly.
    let held = d.len().saturating_sub(l.header_len) / l.record_len.max(1);
    let count = if l.record_len == 0 { 0 } else { l.count.min(held) };
    let mut records: Vec<DbfRecord> = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| Error::ResourceLimit(format!("the .dbf file declares {count} records, more than memory holds")))?;
    // Keep per-record vectors, decoded strings and dates on the caller's allocator arena.
    // Returning pool-thread allocations here strands freed storage in those arenas when the
    // caller drops the dataset and allocates its next working buffers (glibc; see #729).
    // Every record below `count` is whole in the file.
    let record = |i: usize| {
        let start = l.header_len + i * l.record_len;
        (d[start] != b'*').then(|| make_record(&d[start..start + l.record_len]))
    };
    #[cfg(any(target_arch = "wasm32", all(target_os = "linux", target_env = "gnu")))]
    records.extend((0..count).map(record));
    #[cfg(not(any(target_arch = "wasm32", all(target_os = "linux", target_env = "gnu"))))]
    crate::par::install(|| {
        use rayon::prelude::*;
        #[allow(clippy::disallowed_methods)] // On terrio's pool, inside `par::install`.
        records.par_extend((0..count).into_par_iter().map(record));
    });
    Ok(records)
}

/// The WKT of a layer's `.prj`: that of its horizontal CRS for a compound CRS, as the ESRI WKT of
/// `.prj` files has no compound CRS. WKT 2 is written as WKT 1 when WKT 1 can describe it, as in
/// rasters' `.prj` files: GDAL 3.13.4 reads no CRS from a WKT 2 `.prj`.
pub(crate) fn prj_wkt(layer: &Layer) -> Option<String> {
    let wkt = super::output_wkt(layer)?;
    let wkt = crate::crs_fallback::compound_horizontal(&wkt).map(str::to_string).unwrap_or(wkt);
    let root = wkt.trim_start().split(['[', '(']).next().unwrap_or_default().trim_end().to_ascii_uppercase();
    if !["PROJCRS", "PROJECTEDCRS", "GEOGCRS", "GEOGRAPHICCRS", "GEODCRS", "GEODETICCRS", "BOUNDCRS"].contains(&root.as_str()) {
        return Some(wkt);
    }
    let Some(wkt1) = crate::crs::SpatialRef::parse_literal(&wkt).ok().and_then(|crs| crs.to_wkt1_strict()) else { return Some(wkt) };
    // The conversion leaves a CRS without a code unnamed.
    let named = wkt1.split_once("[\"unknown\"").and_then(|(root, body)| {
        let name = root_name(&wkt)?;
        ["PROJCS", "GEOGCS", "GEOCCS"].contains(&root).then(|| format!("{root}[{name}{body}"))
    });
    Some(named.unwrap_or(wkt1))
}

/// The first name in a WKT, its root's (a bound CRS's source CRS's), as it is written: with its
/// quotes, a quote in it doubled.
fn root_name(wkt: &str) -> Option<&str> {
    let start = wkt.find('"')?;
    let mut end = start + 1;
    loop {
        end += wkt[end..].find('"')? + 1;
        if !wkt[end..].starts_with('"') {
            return Some(&wkt[start..end]);
        }
        end += 1;
    }
}

/// Writes a layer as a shapefile. Recognized vector or companion extensions become `.shp`;
/// other names get `.shp` appended. Companion files are written next to that geometry file.
pub fn write(layer: &Layer, path: &str) -> Result<()> {
    let geometry_path = output_path(path);
    let base = geometry_path.as_path();
    let (shp, shx) = encode_shapes(layer)?;
    std::fs::write(&geometry_path, shp)?;
    std::fs::write(base.with_extension("shx"), shx)?;
    std::fs::write(base.with_extension("dbf"), encode_dbf(layer)?)?;
    std::fs::write(base.with_extension("cpg"), "UTF-8")?;
    // The source definition when there is one; GDAL reads OGC WKT in `.prj` files too.
    let prj = prj_wkt(layer);
    let has_prj = prj.is_some();
    let prj_path = base.with_extension("prj");
    match prj {
        Some(wkt) => std::fs::write(prj_path, wkt)?,
        None if prj_path.exists() => std::fs::remove_file(prj_path)?,
        None => {}
    }
    remove_stale_components(base, has_prj)
}

/// Writes one layer to a ZIP containing `.shp`, `.shx`, `.dbf`, `.cpg` and,
/// when present, `.prj`. Pure Rust on native and WebAssembly, without filesystem I/O.
/// Save the returned bytes as `{stem}.shp.zip`, MIME type `application/zip`.
///
/// `stem` must be a single nonempty filename stem. Point/MultiPoint, line and
/// polygon (including multipart) geometries support XY and Z; M is refused.
/// Fields support text, integer, finite real, boolean, date and null values. DBF
/// names are laundered to ten bytes; reals use width 24 and 15 decimal places,
/// rounding to that precision (tiny magnitudes can become zero). Reals that do not
/// fit that fixed layout are refused; convert them to text explicitly.
/// Text over 254 UTF-8 bytes, empty/trailing-space/NUL text, integers requiring
/// over 18 decimal columns, and non-scalar/blob/datetime fields are refused rather
/// than silently losing data. Convert such fields explicitly before writing.
pub fn to_zip_bytes(layer: &Layer, stem: &str) -> Result<Vec<u8>> {
    use std::io::{Cursor, Write};
    if stem.is_empty() || matches!(stem, "." | "..") || stem.contains(['/', '\\', '\0', ':']) {
        return Err(Error::InvalidArgument("Shapefile archive stem must be a single nonempty filename stem".into()));
    }
    let profile = LayerProfile::of(layer);
    if profile.geometry.has_m {
        return Err(Error::Unsupported("Shapefile ZIP writing does not support M coordinates".into()));
    }
    if layer.features.iter().any(|f| f.attributes.len() > layer.schema.len()) {
        return Err(Error::InvalidArgument("Shapefile feature has more attributes than its schema".into()));
    }
    let fields = dbf_fields(layer, &profile);
    for (i, field) in layer.schema.fields().iter().enumerate() {
        let refuse = |reason: &str| Error::Unsupported(format!("Shapefile archive field '{}': {reason}", field.name));
        if !matches!(field.field_type, FieldType::Text | FieldType::Integer | FieldType::Float | FieldType::Boolean | FieldType::Date) {
            return Err(refuse("supports text, integer, finite real, boolean and date scalars only; convert explicitly"));
        }
        if field.field_type == FieldType::Integer && fields[i].width > 18 {
            return Err(refuse("integers requiring more than 18 decimal columns must be converted to text"));
        }
        for feature in &layer.features {
            let value = feature.attributes.get(i).unwrap_or(&FieldValue::Null);
            let valid = match (field.field_type, value) {
                (_, FieldValue::Null) => true,
                (FieldType::Text, FieldValue::Text(text)) => {
                    if text.len() > 254 {
                        return Err(refuse("text exceeds the DBF limit of 254 UTF-8 bytes; use a sidecar or another format"));
                    }
                    if text.is_empty() || text.ends_with(' ') || text.contains('\0') {
                        return Err(refuse("empty, trailing-space or NUL text cannot round-trip through DBF"));
                    }
                    true
                }
                (FieldType::Integer, FieldValue::Integer(_)) | (FieldType::Boolean, FieldValue::Boolean(_)) => true,
                (FieldType::Float, FieldValue::Float(x)) => {
                    if x.is_finite() && format!("{x:.15}").len() > 24 {
                        return Err(refuse("real exceeds the DBF width of 24 columns at 15 decimal places; convert to text"));
                    }
                    x.is_finite()
                }
                (FieldType::Date, FieldValue::Date(text)) => super::datetime::parse_date(text).is_some(),
                _ => false,
            };
            if !valid {
                return Err(refuse("value does not match its scalar field type or is not finite/a valid date"));
            }
        }
    }
    let (shp, shx) = encode_shapes(layer)?;
    let mut members = vec![("shp", shp), ("shx", shx), ("dbf", encode_dbf(layer)?), ("cpg", b"UTF-8".to_vec())];
    if let Some(wkt) = prj_wkt(layer) {
        members.push(("prj", wkt.into_bytes()));
    }
    members.sort_by_key(|(ext, _)| *ext);
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (ext, bytes) in members {
        zip.start_file(format!("{stem}.{ext}"), opts)?;
        zip.write_all(&bytes)?;
    }
    Ok(zip.finish()?.into_inner())
}

/// The shape type for the layer's geometries, as GDAL chooses it.
fn shape_type(layer: &Layer, profile: &LayerProfile) -> Result<i32> {
    let has_z = profile.geometry.has_z;
    let has_m = profile.geometry.has_m;
    let base = match profile.features_type() {
        None if profile.no_geometry() => return Ok(NULL_SHAPE),
        Some(GeometryType::Point) => 1,
        Some(GeometryType::MultiPoint) => 8,
        Some(
            GeometryType::LineString
            | GeometryType::MultiLineString
            | GeometryType::CircularString
            | GeometryType::CompoundCurve
            | GeometryType::MultiCurve,
        ) => 3,
        Some(GeometryType::Polygon | GeometryType::MultiPolygon | GeometryType::CurvePolygon | GeometryType::MultiSurface) => 5,
        _ => {
            return Err(Error::Unsupported(format!(
                "a shapefile holds one geometry type, and layer '{}' mixes types or has collections",
                layer.name
            )));
        }
    };
    Ok(if has_z {
        base + 10
    } else if has_m {
        base + 20
    } else {
        base
    })
}

#[derive(Clone, Copy)]
pub(crate) struct Bounds([f64; 8]);

impl Bounds {
    pub(crate) fn empty() -> Self {
        Self([
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ])
    }
    fn add(&mut self, c: &Coord) {
        let b = &mut self.0;
        b[0] = b[0].min(c.x);
        b[1] = b[1].min(c.y);
        b[2] = b[2].max(c.x);
        b[3] = b[3].max(c.y);
        let z = c.z.unwrap_or(0.0);
        b[4] = b[4].min(z);
        b[5] = b[5].max(z);
        if let Some(m) = c.m.filter(|m| m.is_finite() && *m > -1e38) {
            b[6] = b[6].min(m);
            b[7] = b[7].max(m);
        }
    }
    fn or_zero(self) -> [f64; 8] {
        if !self.0[0].is_finite() {
            return [0.0; 8];
        }
        let mut out = self.0;
        if !out[6].is_finite() || !out[7].is_finite() {
            out[6] = 0.0;
            out[7] = 0.0;
        }
        out
    }
}

/// Encodes the `.shp` and `.shx` files.
fn encode_shapes(layer: &Layer) -> Result<(Vec<u8>, Vec<u8>)> {
    let enc = ShpEncoder::new(layer, &LayerProfile::of(layer))?;
    let mut total = Bounds::empty();
    let mut shp = vec![0u8; 100];
    let mut shx = vec![0u8; 100];
    for (i, f) in layer.features.iter().enumerate() {
        let (rec, idx) = enc.record(i as u64, f, shp.len() as u64, &mut total)?;
        shx.extend_from_slice(&idx);
        shp.extend_from_slice(&rec);
    }
    let (shp_len, shx_len) = (shp.len() as u64, shx.len() as u64);
    shp[..100].copy_from_slice(&enc.header(shp_len, &total));
    shx[..100].copy_from_slice(&enc.header(shx_len, &total));
    Ok((shp, shx))
}

/// Encodes a layer's features as shapefile records (`.shp`, `.shx` and `.dbf`), with the shape
/// type and field widths its profile decides.
pub(crate) struct ShpEncoder {
    st: i32,
    has_z: bool,
    has_m: bool,
    fields: Vec<DbfField>,
}

impl ShpEncoder {
    /// An encoder for the features of `layer` (its fields), which `profile` describes.
    pub(crate) fn new(layer: &Layer, profile: &LayerProfile) -> Result<Self> {
        let st = shape_type(layer, profile)?;
        let fields = dbf_fields(layer, profile);
        let record_len = 1 + fields.iter().map(|f| f.width).sum::<usize>();
        let header_len = 32 + 32 * fields.len() + 1;
        if record_len > 65535 || header_len > 65535 {
            return Err(Error::Unsupported("too many fields for a shapefile".into()));
        }
        Ok(Self { st, has_z: (11..=18).contains(&st), has_m: (21..=28).contains(&st), fields })
    }

    /// The `.shp` record of the `i`-th feature (from 0), written at byte `offset` of the file,
    /// with its `.shx` entry. Adds the feature's coordinates to `total`.
    pub(crate) fn record(&self, i: u64, f: &Feature, offset: u64, total: &mut Bounds) -> Result<(Vec<u8>, [u8; 8])> {
        let rec = match &f.geometry {
            Some(g) => encode_shape(g, self.st, self.has_z, self.has_m, total),
            None => NULL_SHAPE.to_le_bytes().to_vec(),
        };
        if (offset as usize + 8 + rec.len()) / 2 > i32::MAX as usize {
            return Err(Error::Unsupported("the shapefile would be larger than the format's 4 GB limit".into()));
        }
        let mut idx = [0u8; 8];
        idx[..4].copy_from_slice(&((offset / 2) as u32).to_be_bytes());
        idx[4..].copy_from_slice(&((rec.len() / 2) as u32).to_be_bytes());
        let mut out = Vec::with_capacity(rec.len() + 8);
        out.extend_from_slice(&((i + 1) as u32).to_be_bytes());
        out.extend_from_slice(&((rec.len() / 2) as u32).to_be_bytes());
        out.extend_from_slice(&rec);
        Ok((out, idx))
    }

    /// The 100-byte header of a `.shp` or `.shx` file of `len` bytes whose shapes are within
    /// `total`.
    pub(crate) fn header(&self, len: u64, total: &Bounds) -> [u8; 100] {
        let b = total.or_zero();
        let mut buf = [0u8; 100];
        buf[0..4].copy_from_slice(&9994u32.to_be_bytes());
        buf[24..28].copy_from_slice(&((len / 2) as u32).to_be_bytes());
        buf[28..32].copy_from_slice(&1000u32.to_le_bytes());
        buf[32..36].copy_from_slice(&self.st.to_le_bytes());
        let zmin = if self.has_z { b[4] } else { 0.0 };
        let zmax = if self.has_z { b[5] } else { 0.0 };
        for (k, v) in [b[0], b[1], b[2], b[3], zmin, zmax, b[6], b[7]].iter().enumerate() {
            buf[36 + 8 * k..44 + 8 * k].copy_from_slice(&v.to_le_bytes());
        }
        buf
    }

    /// The `.dbf` header of a file of `count` records.
    pub(crate) fn dbf_header(&self, count: u64) -> Vec<u8> {
        let fields = &self.fields;
        let record_len = 1 + fields.iter().map(|f| f.width).sum::<usize>();
        let header_len = 32 + 32 * fields.len() + 1;
        let mut out = Vec::with_capacity(header_len);
        out.push(0x03);
        out.extend_from_slice(&[125, 1, 1]); // last update (2025-01-01): a fixed date keeps outputs reproducible
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&(header_len as u16).to_le_bytes());
        out.extend_from_slice(&(record_len as u16).to_le_bytes());
        out.extend_from_slice(&[0u8; 20]);
        for f in fields {
            let mut name = [0u8; 11];
            name[..f.name.len()].copy_from_slice(f.name.as_bytes());
            out.extend_from_slice(&name);
            out.push(f.kind);
            out.extend_from_slice(&[0u8; 4]);
            out.push(f.width as u8);
            out.push(f.decimals as u8);
            out.extend_from_slice(&[0u8; 14]);
        }
        out.push(0x0D);
        out
    }

    /// Appends a feature's `.dbf` record.
    pub(crate) fn dbf_record(&self, feat: &Feature, out: &mut Vec<u8>) {
        out.push(b' ');
        for (i, f) in self.fields.iter().enumerate() {
            let v = feat.attributes.get(i).unwrap_or(&FieldValue::Null);
            let cell: Vec<u8> = match (f.kind, v) {
                (b'N', FieldValue::Null) => vec![b'*'; f.width],
                (b'D', FieldValue::Null) => vec![b'0'; f.width],
                (b'L', FieldValue::Null) => vec![b'?'],
                (_, FieldValue::Null) => vec![b' '; f.width],
                (b'N', v) => {
                    let s = if f.decimals == 0 {
                        v.as_i64().or_else(|| v.as_f64().map(|x| x.round() as i64)).map(|x| x.to_string()).unwrap_or_default()
                    } else {
                        v.as_f64().map(|x| format_real(x, f.width, f.decimals)).unwrap_or_default()
                    };
                    format!("{s:>w$}", w = f.width).into_bytes()
                }
                (b'L', v) => vec![if v.as_bool().unwrap_or(false) { b'T' } else { b'F' }],
                (b'D', v) => {
                    let digits: String = text(v).chars().filter(char::is_ascii_digit).take(8).collect();
                    format!("{digits:0<8}").into_bytes()
                }
                (_, v) => {
                    let s = text(v);
                    let mut end = s.len().min(f.width);
                    while !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    let mut b = s.as_bytes()[..end].to_vec();
                    b.resize(f.width, b' ');
                    b
                }
            };
            out.extend_from_slice(&cell[..f.width.min(cell.len())]);
            out.extend(std::iter::repeat_n(b' ', f.width.saturating_sub(cell.len())));
        }
    }
}

/// Closes a ring and orients it: clockwise for exterior rings, counter-clockwise for holes.
fn oriented(r: &Ring, exterior: bool) -> Vec<Coord> {
    let mut cs = r.0.clone();
    if crate::vector::ring_needs_closing(&cs) {
        cs.push(cs[0].clone());
    }
    let clockwise = Ring::new(cs.clone()).signed_area() < 0.0;
    if clockwise != exterior {
        cs.reverse();
    }
    cs
}

fn encode_shape(g: &Geometry, st: i32, has_z: bool, has_m: bool, total: &mut Bounds) -> Vec<u8> {
    let lin = g.as_linear();
    let parts: Vec<Vec<Coord>> = match lin.as_ref() {
        Geometry::Point(c) => vec![vec![c.clone()]],
        Geometry::MultiPoint(cs) => vec![cs.clone()],
        Geometry::LineString(cs) => vec![cs.clone()],
        Geometry::MultiLineString(ls) => ls.clone(),
        Geometry::Polygon { exterior, interiors } => {
            std::iter::once(oriented(exterior, true)).chain(interiors.iter().map(|r| oriented(r, false))).collect()
        }
        Geometry::MultiPolygon(ps) => {
            ps.iter().flat_map(|(e, hs)| std::iter::once(oriented(e, true)).chain(hs.iter().map(|r| oriented(r, false)))).collect()
        }
        Geometry::GeometryCollection(_) => Vec::new(),
        Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => unreachable!("linearized above"),
    };
    let parts: Vec<Vec<Coord>> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return NULL_SHAPE.to_le_bytes().to_vec();
    }
    let mut out = st.to_le_bytes().to_vec();
    let mut b = Bounds::empty();
    for c in parts.iter().flatten() {
        b.add(c);
        total.add(c);
    }
    let put = |out: &mut Vec<u8>, v: f64| out.extend_from_slice(&v.to_le_bytes());
    let measure = |c: &Coord| c.m.filter(|m| m.is_finite() && *m > -1e38);
    if st % 10 == 1 {
        let c = &parts[0][0];
        put(&mut out, c.x);
        put(&mut out, c.y);
        if has_z {
            put(&mut out, c.z.unwrap_or(0.0));
            if let Some(m) = measure(c) {
                put(&mut out, m);
            }
        } else if has_m {
            put(&mut out, measure(c).unwrap_or(-1e39));
        }
        return out;
    }
    let b = b.0;
    for v in &b[..4] {
        put(&mut out, *v);
    }
    let points: Vec<&Coord> = parts.iter().flatten().collect();
    let multipoint = st % 10 == 8;
    if !multipoint {
        out.extend_from_slice(&(parts.len() as i32).to_le_bytes());
    }
    out.extend_from_slice(&(points.len() as i32).to_le_bytes());
    if !multipoint {
        let mut start = 0i32;
        for p in &parts {
            out.extend_from_slice(&start.to_le_bytes());
            start += p.len() as i32;
        }
    }
    for c in &points {
        put(&mut out, c.x);
        put(&mut out, c.y);
    }
    if has_z {
        put(&mut out, b[4]);
        put(&mut out, b[5]);
        for c in &points {
            put(&mut out, c.z.unwrap_or(0.0));
        }
        let ms: Vec<f64> = points.iter().filter_map(|c| measure(c)).collect();
        // Z-only records omit the optional M section, as GDAL does. When real
        // measures exist, missing samples do not participate in the M range.
        if !ms.is_empty() {
            put(&mut out, ms.iter().copied().fold(f64::INFINITY, f64::min));
            put(&mut out, ms.iter().copied().fold(f64::NEG_INFINITY, f64::max));
            for c in points {
                put(&mut out, measure(c).unwrap_or(-1e39));
            }
        }
    } else if has_m {
        let ms: Vec<f64> = points.iter().filter_map(|c| measure(c)).collect();
        let (mmin, mmax) = if ms.is_empty() {
            (0.0, 0.0)
        } else {
            (ms.iter().copied().fold(f64::INFINITY, f64::min), ms.iter().copied().fold(f64::NEG_INFINITY, f64::max))
        };
        put(&mut out, mmin);
        put(&mut out, mmax);
        for c in points {
            put(&mut out, measure(c).unwrap_or(-1e39));
        }
    }
    out
}

/// Field names as `ogr2ogr` writes them into a shapefile, unique ignoring case.
///
/// First `ogr2ogr`'s renaming: a name already taken (ignoring case) gets the first number suffix,
/// from 2, that makes it unique among the names written and the source's names (`NAME` after
/// `name` becomes `NAME2`, or `NAME3` when the source has a `name2`; the next `Name`, `Name4`).
/// Then the Shapefile driver's: at most 10 bytes, trailing spaces trimmed and `:` replaced by
/// `_`, and a name taken by then made unique as `populati_1` to `populati_9`, then
/// `populati10` to `populati99`.
pub(crate) fn dbf_field_names(names: &[String]) -> Vec<String> {
    let truncate = |s: &str, n: usize| -> String {
        let mut end = s.len().min(n);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_string()
    };
    let upper = |s: &str| s.to_ascii_uppercase();
    let sources: std::collections::HashSet<String> = names.iter().map(|n| upper(n)).collect();
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_suffix: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut out: Vec<String> = Vec::new();
    for name in names {
        // ogr2ogr: a numbered name, when the name is taken.
        let mut name = name.clone();
        let radix = upper(&name);
        if taken.contains(&radix) {
            let mut n = last_suffix.get(&radix).copied().unwrap_or(1);
            loop {
                n += 1;
                let candidate = format!("{radix}{n}");
                if !taken.contains(&candidate) && !sources.contains(&candidate) {
                    name = format!("{name}{n}");
                    last_suffix.insert(radix, n);
                    break;
                }
            }
        }
        // The driver: truncated, trimmed and normalized, then made unique.
        let radix = truncate(&name, 10).trim_end_matches(|c: char| c.is_ascii_whitespace()).replace(':', "_");
        let mut candidate = radix.clone();
        let mut n = 1;
        while taken.contains(&upper(&candidate)) && n < 10 {
            candidate = format!("{}_{n}", truncate(&radix, 8));
            n += 1;
        }
        while taken.contains(&upper(&candidate)) && n < 100 {
            candidate = format!("{}{n:02}", truncate(&radix, 8));
            n += 1;
        }
        taken.insert(upper(&candidate));
        out.push(candidate);
    }
    out
}

struct DbfField {
    name: String,
    kind: u8,
    width: usize,
    decimals: usize,
}

fn dbf_fields(layer: &Layer, profile: &LayerProfile) -> Vec<DbfField> {
    let names: Vec<String> = layer.schema.fields().iter().map(|f| f.name.clone()).collect();
    let names = dbf_field_names(&names);
    layer
        .schema
        .fields()
        .iter()
        .enumerate()
        .zip(names)
        .map(|((i, f), name)| {
            let p = profile.fields.get(i).cloned().unwrap_or_default();
            let (kind, width, decimals) = match f.field_type {
                FieldType::Integer => {
                    let longest = p.longest_int;
                    (b'N', if longest <= 9 { 9 } else { longest.max(18) }, 0)
                }
                FieldType::Float => (b'N', 24, 15),
                FieldType::Boolean => (b'L', 1, 0),
                FieldType::Date => (b'D', 8, 0),
                _ => {
                    let longest = p.longest_text;
                    let declared = if f.width > 0 { f.width } else { 80 };
                    (b'C', declared.max(longest).clamp(1, 254), 0)
                }
            };
            DbfField { name, kind, width, decimals }
        })
        .collect()
}

fn text(v: &FieldValue) -> String {
    match v {
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.clone(),
        FieldValue::Integer(x) => x.to_string(),
        FieldValue::Float(x) => x.to_string(),
        FieldValue::Boolean(b) => b.to_string(),
        FieldValue::Blob(b) => b.iter().map(|x| format!("{x:02X}")).collect(),
        FieldValue::Null => String::new(),
    }
}

/// A real number in a numeric field: 15 decimals when they fit, fewer or an exponent otherwise.
fn format_real(v: f64, width: usize, decimals: usize) -> String {
    for d in (0..=decimals).rev() {
        let s = format!("{v:.d$}");
        if s.len() <= width {
            return s;
        }
    }
    let s = format!("{v:.e$e}", e = width.saturating_sub(8).min(15));
    s.chars().take(width).collect()
}

/// Encodes the `.dbf` file.
fn encode_dbf(layer: &Layer) -> Result<Vec<u8>> {
    let enc = ShpEncoder::new(layer, &LayerProfile::of(layer))?;
    let mut out = enc.dbf_header(layer.len() as u64);
    for feat in &layer.features {
        enc.dbf_record(feat, &mut out);
    }
    out.push(0x1A);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{Feature, FieldDef};

    #[cfg(unix)]
    #[test]
    fn replacement_aliases_are_identified_by_file_identity() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roads.SHP");
        for ext in ["shp", "shx", "dbf", "cpg", "prj"] {
            let lower = path.with_extension(ext);
            let upper = path.with_extension(ext.to_ascii_uppercase());
            std::fs::write(&lower, "replacement").unwrap();
            if !upper.exists() {
                std::fs::hard_link(&lower, &upper).unwrap();
            }
        }
        remove_stale_components(&path, true).unwrap();
        for ext in ["shp", "shx", "dbf", "cpg", "prj"] {
            assert!(path.with_extension(ext).exists());
            assert!(path.with_extension(ext.to_ascii_uppercase()).exists());
        }
        remove_stale_components(&path, false).unwrap();
        assert!(!path.with_extension("prj").exists());
        assert!(!path.with_extension("PRJ").exists());
        assert!(path.exists());
    }

    /// glibc record storage is built on the calling thread; deleted slots are skipped.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn dbf_record_storage_is_built_on_the_calling_thread() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let mut layer = Layer::new("records");
        layer.add_field(FieldDef::new("name", FieldType::Text));
        layer.add_field(FieldDef::new("day", FieldType::Date));
        for i in 0..128 {
            layer.push(Feature {
                fid: i,
                geometry: None,
                attributes: vec![FieldValue::Text(format!("record-{i}")), FieldValue::Date("2026-11-12".into())],
            });
        }
        let mut bytes = encode_dbf(&layer).unwrap();
        let layout = dbf_layout(&bytes, Some("UTF-8"), None).unwrap();
        bytes[layout.header_len + 5 * layout.record_len] = b'*';
        let caller = std::thread::current().id();
        let worker_allocated = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let records = read_dbf_records(&bytes, &layout, |record| {
            if std::thread::current().id() != caller {
                worker_allocated.store(true, Ordering::Relaxed);
            }
            calls.fetch_add(1, Ordering::Relaxed);
            layout.record(record)
        })
        .unwrap();
        assert!(!worker_allocated.load(Ordering::Relaxed), "DBF record storage was allocated on a pool thread");
        assert_eq!(calls.load(Ordering::Relaxed), 127);
        assert_eq!(records.len(), 128);
        assert!(records[5].is_none());
        assert_eq!(records[6].as_ref().unwrap(), &layer.features[6].attributes);
    }

    #[test]
    fn measure_ranges_exclude_missing_samples() {
        let coordinates = vec![
            Coord { x: 0.0, y: 0.0, z: Some(1.0), m: Some(3.0) },
            Coord { x: 1.0, y: 1.0, z: Some(2.0), m: None },
            Coord { x: 2.0, y: 2.0, z: Some(3.0), m: Some(8.0) },
        ];
        let shape = Geometry::LineString(coordinates);
        let record = encode_shape(&shape, 13, true, false, &mut Bounds::empty());
        // One part, three XY/Z coordinates; M range starts after the Z array.
        let at = 60 + 4 + 24 * 3;
        let value = |i| f64::from_le_bytes(record[i..i + 8].try_into().unwrap());
        assert_eq!((value(at), value(at + 8)), (3.0, 8.0));
        assert_eq!((value(at + 16), value(at + 24), value(at + 32)), (3.0, -1e39, 8.0));
        assert_eq!(parse_shape(&record, OrganizePolygons::default()).unwrap(), shape);
    }

    #[test]
    fn launders_names_like_gdal() {
        // The names ogr2ogr 3.12 writes into a shapefile from these GeoJSON properties.
        let names: Vec<String> = [
            "population_total",
            "population_totals",
            "population_totalz",
            "name",
            "NAME",
            "Name",
            "name2",
            "abcdefghi :x",
            "abc:def",
            "abcdefgh_1",
            "abcdefghij",
            "abcdefghijk",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            dbf_field_names(&names),
            [
                "population",
                "populati_1",
                "populati_2",
                "name",
                "NAME3",
                "Name4",
                "name2",
                "abcdefghi",
                "abc_def",
                "abcdefgh_1",
                "abcdefghij",
                "abcdefgh_2"
            ]
        );
    }

    #[test]
    fn reads_back_z_holes_and_latin1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.shp");
        let path = path.to_str().unwrap();
        let mut l = Layer::new("t");
        l.add_field(FieldDef::new("name", FieldType::Text));
        let ring = |x: f64, s: f64| {
            Ring::new(vec![Coord::xyz(x, 0.0, 1.0), Coord::xyz(x + s, 0.0, 2.0), Coord::xyz(x + s, s, 3.0), Coord::xyz(x, s, 4.0)])
        };
        let g = Geometry::MultiPolygon(vec![(ring(0.0, 10.0), vec![ring(1.0, 2.0)]), (ring(20.0, 5.0), vec![])]);
        l.push(Feature { fid: 0, geometry: Some(g.clone()), attributes: vec![FieldValue::Text("Zürich".into())] });
        write(&l, path).unwrap();
        let back = read(path, &ShapefileOptions::default()).unwrap();
        let Some(Geometry::MultiPolygon(ps)) = &back.features[0].geometry else { panic!("not a multipolygon") };
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].1.len(), 1);
        assert_eq!(ps[0].0.0.iter().map(|c| c.z.unwrap()).sum::<f64>(), 10.0);
        assert_eq!(back.features[0].attributes[0], FieldValue::Text("Zürich".into()));
        // Without a .cpg, text that is not UTF-8 is Latin-1.
        std::fs::remove_file(dir.path().join("t.cpg")).unwrap();
        let dbf = dir.path().join("t.dbf");
        let bytes = std::fs::read(&dbf).unwrap();
        let at = bytes.windows(7).position(|w| w == "Zürich".as_bytes()).unwrap();
        let mut latin1 = bytes[..at].to_vec();
        latin1.extend_from_slice(b"Z\xfcrich ");
        latin1.extend_from_slice(&bytes[at + 7..]);
        std::fs::write(&dbf, latin1).unwrap();
        assert_eq!(read(path, &ShapefileOptions::default()).unwrap().features[0].attributes[0], FieldValue::Text("Zürich".into()));
    }

    /// The x/y of the rings of each polygon, exterior first.
    fn polygon_rings(g: &Geometry) -> Vec<Vec<Vec<(f64, f64)>>> {
        let xy = |r: &Ring| -> Vec<(f64, f64)> { r.0.iter().map(|c| (c.x, c.y)).collect() };
        match g {
            Geometry::Polygon { exterior, interiors } => vec![std::iter::once(exterior).chain(interiors).map(xy).collect()],
            Geometry::MultiPolygon(polygons) => polygons.iter().map(|(e, is)| std::iter::once(e).chain(is).map(xy).collect()).collect(),
            _ => panic!("not polygonal: {g:?}"),
        }
    }

    #[test]
    fn organizes_rings_by_each_of_gdals_methods() {
        let cw = |x0: f64, y0: f64, x1: f64, y1: f64| vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0)];
        let ccw = |x0: f64, y0: f64, x1: f64, y1: f64| vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
        // Records of rings stored as given, and the polygons GDAL 3.12.2 reads from them with
        // OGR_ORGANIZE_POLYGONS set to ONLY_CCW, DEFAULT, CCW_INNER_JUST_AFTER_CW_OUTER and SKIP,
        // each polygon as the indices of its rings.
        type Polygons<'a> = &'a [&'a [usize]];
        type Case<'a> = (&'a str, Vec<Vec<(f64, f64)>>, [Polygons<'a>; 4]);
        let cases: Vec<Case> = vec![
            (
                "a hole wound as its exterior",
                vec![cw(0., 0., 10., 10.), cw(2., 2., 8., 8.)],
                [&[&[0], &[1]], &[&[0, 1]], &[&[0], &[1]], &[&[0], &[1]]],
            ),
            (
                "both counter-clockwise",
                vec![ccw(0., 0., 10., 10.), ccw(2., 2., 8., 8.)],
                [&[&[0], &[1]], &[&[0, 1]], &[&[0], &[1]], &[&[0], &[1]]],
            ),
            (
                "an island in a hole, all clockwise",
                vec![cw(0., 0., 10., 10.), cw(2., 2., 8., 8.), cw(4., 4., 6., 6.)],
                [&[&[0], &[1], &[2]], &[&[0, 1], &[2]], &[&[0], &[1], &[2]], &[&[0], &[1], &[2]]],
            ),
            (
                "two exteriors, the second with a hole, all clockwise",
                vec![cw(0., 0., 4., 4.), cw(6., 0., 16., 10.), cw(8., 2., 14., 8.)],
                [&[&[0], &[1], &[2]], &[&[0], &[1, 2]], &[&[0], &[1], &[2]], &[&[0], &[1], &[2]]],
            ),
            ("properly wound", vec![cw(0., 0., 10., 10.), ccw(2., 2., 8., 8.)], [&[&[0, 1]], &[&[0, 1]], &[&[0, 1]], &[&[0], &[1]]]),
            (
                "a hole after another exterior",
                vec![cw(0., 0., 10., 10.), cw(20., 0., 30., 10.), ccw(2., 2., 8., 8.)],
                [&[&[0, 2], &[1]], &[&[0, 2], &[1]], &[&[0], &[1, 2]], &[&[0], &[1], &[2]]],
            ),
            ("the hole first", vec![ccw(2., 2., 8., 8.), cw(0., 0., 10., 10.)], [&[&[1, 0]], &[&[1, 0]], &[&[1, 0]], &[&[0], &[1]]]),
            (
                "two exteriors, each followed by its hole",
                vec![cw(0., 0., 10., 10.), ccw(2., 2., 8., 8.), cw(20., 0., 30., 10.), ccw(22., 2., 28., 8.)],
                [&[&[0, 1], &[2, 3]], &[&[0, 1], &[2, 3]], &[&[0, 1], &[2, 3]], &[&[0], &[1], &[2], &[3]]],
            ),
        ];
        let methods =
            [OrganizePolygons::OnlyCcw, OrganizePolygons::Containment, OrganizePolygons::CcwInnerJustAfterCwOuter, OrganizePolygons::Skip];
        for (name, rings, expected) in &cases {
            for (method, polygons) in methods.iter().zip(expected) {
                let g = organize(rings.iter().map(|r| closed(r)).collect(), *method).unwrap();
                let want: Vec<Vec<Vec<(f64, f64)>>> = polygons.iter().map(|p| p.iter().map(|&i| rings[i].clone()).collect()).collect();
                assert_eq!(polygon_rings(&g), want, "{name}, {method:?}");
            }
        }
        for (name, method) in
            [("only_ccw", OrganizePolygons::OnlyCcw), ("Default", OrganizePolygons::Containment), ("SKIP", OrganizePolygons::Skip)]
        {
            let mut options = ShapefileOptions::default();
            assert!(options.set("organize_polygons", name).unwrap());
            assert_eq!(options.method(), method);
        }
        assert!(ShapefileOptions::default().set("ORGANIZE_POLYGONS", "SOMETIMES").is_err());
        assert!(ShapefileOptions::default().set("ENCODING", "UTF-8").unwrap());
        assert!(ShapefileOptions::default().set("ENCODING", "NO_SUCH_ENCODING").is_err());
        assert!(ShapefileOptions::default().set("ENCODING", "").is_err());
        assert!(!ShapefileOptions::default().set("NO_SUCH_OPTION", "1").unwrap());
    }

    #[test]
    fn splits_self_touching_rings_for_every_method() {
        // An Esri hole hanging from the bottom edge, and a stored hole: GDAL 3.13.3 splits the
        // ring whatever OGR_ORGANIZE_POLYGONS is, putting its pieces after the other rings.
        let esri = [(0., 0.), (0., 10.), (10., 10.), (10., 0.), (5., 0.), (6., 2.), (4., 2.), (5., 0.)];
        let hole = [(2., 6.), (3., 6.), (3., 7.), (2., 7.)];
        let rest = vec![(0., 10.), (10., 10.), (10., 0.), (5., 0.), (0., 0.)];
        let lp = vec![(6., 2.), (4., 2.), (5., 0.)];
        let polygon = vec![vec![rest.clone(), hole.to_vec(), lp.clone()]];
        for (method, want) in [
            (OrganizePolygons::OnlyCcw, polygon.clone()),
            (OrganizePolygons::Containment, polygon.clone()),
            (OrganizePolygons::CcwInnerJustAfterCwOuter, polygon),
            (OrganizePolygons::Skip, vec![vec![hole.to_vec()], vec![rest], vec![lp]]),
        ] {
            let g = organize(vec![closed(&esri), closed(&hole)], method).unwrap();
            assert_eq!(polygon_rings(&g), want, "{method:?}");
        }
    }

    #[test]
    fn an_unknown_environment_method_does_not_hide_the_next() {
        let env = |name: &str| match name {
            "TERRIO_ORGANIZE_POLYGONS" => Some("garbage".to_string()),
            "OGR_ORGANIZE_POLYGONS" => Some("DEFAULT".to_string()),
            _ => None,
        };
        assert_eq!(method_from_env(env), Some(OrganizePolygons::Containment));
        assert_eq!(method_from_env(|_| None), None);
    }

    fn closed(xy: &[(f64, f64)]) -> Vec<Coord> {
        let mut cs: Vec<Coord> = xy.iter().map(|&(x, y)| Coord::xy(x, y)).collect();
        cs.push(cs[0].clone());
        cs
    }

    #[test]
    fn splits_self_touching_rings_like_gdal() {
        // An Esri ring: clockwise round a 10 × 10 square, then round a hole touching the edge at
        // (5, 0), the way the ISTAT municipalities of Rutigliano and Santa Ninfa are stored. The
        // stored hole, the second part, comes before the split one, and each split ring starts one
        // vertex later than stored, both as in GDAL 3.13.
        let ring = [(0.0, 0.0), (0.0, 10.0), (10.0, 10.0), (10.0, 0.0), (5.0, 0.0), (6.0, 2.0), (4.0, 2.0), (5.0, 0.0)];
        let hole = [(2.0, 6.0), (3.0, 6.0), (3.0, 7.0), (2.0, 7.0)];
        assert_eq!(
            polygon_rings(&organize_rings(vec![closed(&ring), closed(&hole)])),
            [vec![
                vec![(0.0, 10.0), (10.0, 10.0), (10.0, 0.0), (5.0, 0.0), (0.0, 0.0)],
                hole.to_vec(),
                vec![(6.0, 2.0), (4.0, 2.0), (5.0, 0.0)]
            ]]
        );
        // Two holes on one ring, in the order the ring runs through them.
        let two = [(0.0, 0.0), (0.0, 10.0), (5.0, 10.0), (4.0, 8.0), (6.0, 8.0), (5.0, 10.0), (10.0, 10.0), (10.0, 0.0)]
            .into_iter()
            .chain([(5.0, 0.0), (6.0, 2.0), (4.0, 2.0), (5.0, 0.0)])
            .collect::<Vec<_>>();
        assert_eq!(
            polygon_rings(&organize_rings(vec![closed(&two), closed(&hole)])),
            [vec![
                vec![(0.0, 10.0), (5.0, 10.0), (10.0, 10.0), (10.0, 0.0), (5.0, 0.0), (0.0, 0.0)],
                hole.to_vec(),
                vec![(4.0, 8.0), (6.0, 8.0), (5.0, 10.0)],
                vec![(6.0, 2.0), (4.0, 2.0), (5.0, 0.0)]
            ]]
        );
        // The same ring stored from inside the hole, at (6, 2) or (4, 2): split all the same, the
        // square first. Both rings start one vertex after (5, 0), as in GDAL 3.13.1.
        for k in [5, 6] {
            let mut inside = ring.to_vec();
            inside.rotate_left(k);
            assert_eq!(
                polygon_rings(&organize_rings(vec![closed(&inside), closed(&hole)])),
                [vec![
                    vec![(0.0, 0.0), (0.0, 10.0), (10.0, 10.0), (10.0, 0.0), (5.0, 0.0)],
                    hole.to_vec(),
                    vec![(6.0, 2.0), (4.0, 2.0), (5.0, 0.0)]
                ]],
                "starting at {:?}",
                inside[0]
            );
        }
        // Two holes, stored from inside the upper one: the loop split off first comes first, the
        // rest, which holds the start, last.
        let mut upper = two.clone();
        upper.rotate_left(3);
        assert_eq!(
            polygon_rings(&organize_rings(vec![closed(&upper), closed(&hole)])),
            [vec![
                vec![(10.0, 10.0), (10.0, 0.0), (5.0, 0.0), (0.0, 0.0), (0.0, 10.0), (5.0, 10.0)],
                hole.to_vec(),
                vec![(6.0, 2.0), (4.0, 2.0), (5.0, 0.0)],
                vec![(4.0, 8.0), (6.0, 8.0), (5.0, 10.0)]
            ]]
        );
        // GDAL reads a record of a single ring as it is stored.
        assert_eq!(polygon_rings(&organize_rings(vec![closed(&ring)])), [vec![ring.to_vec()]]);
    }

    #[test]
    fn splits_self_touching_measured_ring_with_distinct_closing_m() {
        let zm = |x, y, z, m| Coord { x, y, z: Some(z), m: Some(m) };
        let self_touching = vec![
            zm(0.0, 0.0, 1.0, 0.0),
            zm(0.0, 10.0, 1.0, 1.0),
            zm(10.0, 10.0, 1.0, 2.0),
            zm(10.0, 0.0, 1.0, 3.0),
            zm(5.0, 0.0, 1.0, 4.0),
            zm(6.0, 2.0, 1.0, 5.0),
            zm(4.0, 2.0, 1.0, 6.0),
            zm(5.0, 0.0, 1.0, 7.0),
            zm(0.0, 0.0, 1.0, 8.0),
        ];
        let hole =
            vec![zm(1.0, 5.0, 1.0, 0.0), zm(3.0, 5.0, 1.0, 1.0), zm(3.0, 7.0, 1.0, 2.0), zm(1.0, 7.0, 1.0, 3.0), zm(1.0, 5.0, 1.0, 4.0)];
        let organized = organize_rings(vec![self_touching.clone(), hole.clone()]);
        let Geometry::Polygon { exterior, interiors } = organized else {
            panic!("expected split polygon, got {organized:?}");
        };
        assert_eq!(interiors.len(), 2, "self-touching measured ring must still split its loop");
        assert_eq!(exterior.0.len(), 5);
        // The non-split hole preserves its distinct closing M.
        assert_eq!(interiors[0].0.last().and_then(|c| c.m), Some(4.0));
        // split_parts (Containment/Skip path) also splits the self-touching measured ring.
        let (parts, did_split) = split_parts(vec![self_touching, hole]);
        assert!(did_split);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].last().and_then(|c| c.m), Some(4.0));
    }

    #[test]
    fn assigns_holes_touching_the_exterior() {
        // A stored hole whose first vertex lies on the exterior, at (5, 10): the even-odd test at
        // that vertex may say it is outside.
        let square = [(0.0, 0.0), (0.0, 10.0), (10.0, 10.0), (10.0, 0.0)];
        let hole = [(5.0, 10.0), (4.0, 8.0), (6.0, 8.0)];
        assert_eq!(polygon_rings(&organize_rings(vec![closed(&square), closed(&hole)])), [vec![square.to_vec(), hole.to_vec()]]);
        // The same hole with its first vertex repeated: the first edge has no length.
        let repeated = [(5.0, 10.0), (5.0, 10.0), (4.0, 8.0), (6.0, 8.0)];
        assert_eq!(polygon_rings(&organize_rings(vec![closed(&square), closed(&repeated)])), [vec![square.to_vec(), repeated.to_vec()]]);
    }

    #[test]
    fn keeps_rings_that_are_not_esri_holes() {
        // A figure-eight: the second lobe lies outside the first.
        let eight = [(0.0, 0.0), (0.0, 2.0), (2.0, 2.0), (2.0, 0.0), (4.0, 0.0), (4.0, -2.0), (2.0, -2.0), (2.0, 0.0)];
        // A spike out and back along the same edge.
        let spike = [(0.0, 0.0), (0.0, 4.0), (2.0, 4.0), (3.0, 5.0), (2.0, 4.0), (4.0, 4.0), (4.0, 0.0)];
        // A loop inside, but wound the same way as the ring: not a hole.
        let same = [(0.0, 0.0), (0.0, 10.0), (10.0, 10.0), (10.0, 0.0), (5.0, 0.0), (4.0, 2.0), (6.0, 2.0), (5.0, 0.0)];
        // Consecutive duplicate points.
        let dup = [(0.0, 0.0), (0.0, 4.0), (0.0, 4.0), (4.0, 4.0), (4.0, 0.0)];
        // An island as a second part, so that the record is one GDAL organizes.
        let island = [(20.0, 20.0), (20.0, 21.0), (21.0, 21.0), (21.0, 20.0)];
        for ring in [&eight[..], &spike, &same, &dup] {
            let g = organize_rings(vec![closed(ring), closed(&island)]);
            assert_eq!(polygon_rings(&g), [vec![ring.to_vec()], vec![island.to_vec()]], "{ring:?}");
        }
    }

    #[test]
    fn orients_rings() {
        let square = Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(0.0, 1.0)]);
        let ext = oriented(&square, true);
        assert_eq!(ext.len(), 5);
        assert!(Ring::new(ext).signed_area() < 0.0);
        assert!(Ring::new(oriented(&square, false)).signed_area() > 0.0);
    }

    #[test]
    fn writes_dbf_like_gdal() {
        let mut l = Layer::new("t");
        for (n, t) in
            [("n", FieldType::Integer), ("x", FieldType::Float), ("s", FieldType::Text), ("d", FieldType::Date), ("b", FieldType::Boolean)]
        {
            l.add_field(FieldDef::new(n, t));
        }
        let attrs = vec![
            FieldValue::Integer(-12),
            FieldValue::Float(1.5),
            FieldValue::Text("Zürich".into()),
            FieldValue::Date("2020-01-02".into()),
            FieldValue::Boolean(true),
        ];
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: attrs });
        l.push(Feature { fid: 1, geometry: None, attributes: vec![FieldValue::Null; 5] });
        let dbf = encode_dbf(&l).unwrap();
        let rec = &dbf[32 + 5 * 32 + 1..];
        let rec_len = 1 + 9 + 24 + 80 + 8 + 1;
        let first = String::from_utf8_lossy(&rec[..rec_len]).into_owned();
        assert!(first.starts_with("       -12       1.500000000000000Zürich"), "{first}");
        assert!(first.ends_with("20200102T"));
        let second = &rec[rec_len..2 * rec_len];
        assert_eq!(&second[1..10], b"*********");
        let (shp, shx) = encode_shapes(&l).unwrap();
        assert_eq!(shx.len(), 100 + 16);
        assert_eq!(i32::from_le_bytes(shp[32..36].try_into().unwrap()), 1);
    }

    #[test]
    fn takes_the_epsg_crs_of_an_esri_prj() {
        // GDAL's Shapefile driver replaces an ESRI .prj it identifies by the EPSG CRS, which a
        // GeoPackage then names EPSG:4326 (srs_id 4326), not a custom CRS.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.shp");
        let path = path.to_str().unwrap();
        let mut l = Layer::new("p");
        l.add_field(FieldDef::new("id", FieldType::Integer));
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        write(&l, path).unwrap();
        let esri = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        std::fs::write(dir.path().join("p.prj"), esri).unwrap();
        let back = read(path, &ShapefileOptions::default()).unwrap();
        assert_eq!(back.crs_epsg(), Some(4326));
        assert_eq!(super::super::trusted_epsg(&back), Some(4326));
        // A .prj matching no EPSG CRS is kept as it is.
        let custom = r#"PROJCS["custom",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["False_Easting",123456.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",7.3],PARAMETER["Scale_Factor",0.9991],PARAMETER["Latitude_Of_Origin",0.0],UNIT["Meter",1.0]]"#;
        std::fs::write(dir.path().join("p.prj"), custom).unwrap();
        let back = read(path, &ShapefileOptions::default()).unwrap();
        assert_eq!(back.crs_epsg(), None);
        assert_eq!(back.crs_wkt(), Some(custom));
    }

    #[test]
    fn prj_writes_horizontal_crs_for_unregistered_compound_crs() {
        let horiz = crate::crs::SpatialRef::from_epsg(32611).unwrap().to_wkt().unwrap();
        let vert = crate::crs::SpatialRef::from_epsg(5703).unwrap().to_wkt().unwrap();
        let compound = format!(r#"COMPD_CS["WGS 84 / UTM zone 11N + NAVD88 height",{horiz},{vert}]"#);
        let mut layer = Layer::new("p");
        layer.set_crs_wkt(Some(compound.clone()));
        assert_eq!(super::super::trusted_epsg(&layer), None);
        assert_eq!(super::super::output_wkt(&layer).as_deref(), Some(compound.as_str()));
        assert_eq!(prj_wkt(&layer).as_deref(), Some(horiz.as_str()));
    }

    #[test]
    fn a_prj_that_holds_no_crs_gives_the_layer_none_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.shp");
        let path = path.to_str().unwrap();
        let mut l = Layer::new("p");
        l.add_field(FieldDef::new("id", FieldType::Integer));
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        write(&l, path).unwrap();
        let shp = std::fs::read(path).unwrap();
        let dbf = std::fs::read(dir.path().join("p.dbf")).unwrap();
        // The layer's EPSG code, its WKT and the warnings, through each reader of a `.prj`: a
        // file (`read`), a page of one (`read_range`), a file in memory (`parse`) and a stream.
        let read_with = |prj: &str| {
            std::fs::write(dir.path().join("p.prj"), prj).unwrap();
            let options = ShapefileOptions::default();
            let stream = || Ok(crate::stream::open_layers(path, &Default::default(), 100)?.remove(0).layer().clone());
            let readers: [&dyn Fn() -> Result<Layer>; 4] = [
                &|| read(path, &options),
                &|| read_range(path, 0, None, &options),
                &|| parse(&shp, Some(&dbf), Some(prj), None, "p", &options),
                &stream,
            ];
            let mut readings = Vec::new();
            for reader in readers {
                let _ = crate::warnings::take();
                let layer = reader().unwrap();
                readings.push((layer.crs_epsg(), layer.crs_wkt().map(str::to_string), crate::warnings::take()));
            }
            assert!(readings.windows(2).all(|w| w[0] == w[1]), "{prj:?}: {readings:?}");
            readings.remove(0)
        };
        // Text that is not a CRS definition terrio reads: no CRS, and a warning naming the file
        // and quoting the text, whitespace, control characters (ESC, BEL, the 8-bit CSI) and the
        // invisible format characters (a right-to-left override, zero-width ones) as spaces. A
        // `.prj` naming a file is not read through, and WKT followed by prose is not a definition,
        // although the parser reads its first root.
        let esri = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]"#;
        let malformed = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984"(SPHEROID["WGS_1984",6378137,298.257223563]]]"#;
        let named = dir.path().join("other.prj");
        std::fs::write(&named, esri).unwrap();
        let named = named.to_str().unwrap();
        let named_quoted: String = named.chars().take(80).collect();
        for (prj, quoted) in [
            ("not a coordinate reference system", "not a coordinate reference system"),
            ("http://example.com/crs\n", "http://example.com/crs"),
            ("Projection GEOGRAPHIC\nDatum WGS84\nUnits DD", "Projection GEOGRAPHIC Datum WGS84 Units DD"),
            ("\x1b[31mred\x1b[0m\x07\u{9b}2J", " [31mred [0m  2J"),
            ("one line\u{2028}and another", "one line and another"),
            ("hidden\u{E0041}\u{2061}text", "hidden  text"),
            ("invoice\u{202E}fdp.exe\u{200B}\u{061C}\u{00AD}\u{FEFF}", "invoice fdp.exe    "),
            ("PROJCS[\"x\"]\nnot a coordinate reference system", "PROJCS[\"x\"] not a coordinate reference system"),
            ("ERROR:404", "ERROR:404"),
            (malformed, &malformed[..80]),
            (named, &named_quoted),
        ] {
            let warning = format!("p.prj holds no CRS definition terrio can read ('{quoted}'): the layer is read without a CRS");
            assert_eq!(read_with(prj), (None, None, vec![warning]), "{prj:?}");
        }
        // EPSG identification must not bypass full-form validation.
        for suffix in ["\nnotes", "[", "]"] {
            let text = format!("{esri}{suffix}");
            let (epsg, wkt, warnings) = read_with(&text);
            assert_eq!((epsg, wkt), (None, None), "{text}");
            assert_eq!(warnings.len(), 1, "{text}: {warnings:?}");
        }
        // An empty `.prj` (a byte-order mark alone included): no CRS, silently, as without one.
        for prj in ["", " \r\n", "\u{feff}"] {
            assert_eq!(read_with(prj), (None, None, vec![]), "{prj:?}");
        }
        // A byte-order mark is not part of the definition.
        let (epsg, wkt, warnings) = read_with(&format!("\u{feff}{esri}"));
        assert_eq!((epsg, warnings), (Some(4326), vec![]));
        assert!(wkt.is_some_and(|w| w.starts_with(r#"GEOGCS["WGS 84""#)));
        // Definitions terrio reads without an EPSG code are kept as they are, without a warning: a
        // reference in either case, and WKT followed by another definition, on the next line or
        // after a comma.
        let custom = r#"PROJCS["custom",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",15.5],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
        let vertical = r#"VERTCS["NAVD_1988",VDATUM["North_American_Vertical_Datum_1988"],PARAMETER["Vertical_Shift",0.0],PARAMETER["Direction",1.0],UNIT["Meter",1.0]]"#;
        for prj in [
            custom,
            "+proj=longlat +ellps=GRS80 +no_defs",
            r#"PROJCS["x"]"#,
            "epsg:4326",
            "esri:102100",
            "iau_2015:49900",
            "ogc:crs84",
            &format!("{custom}\n{vertical}"),
            &format!("{custom},{vertical}"),
        ] {
            assert_eq!(read_with(&format!("{prj}\n")), (None, Some(prj.to_string()), vec![]), "{prj:?}");
        }
        // Conventional NUL / DOS EOF padding does not invalidate an otherwise complete WKT.
        for padding in ["\0", "\x1a", "\0\r\n"] {
            assert_eq!(read_with(&format!("{custom}{padding}")), (None, Some(custom.to_string()), vec![]));
        }
        // Engineering definitions retain their WKT without inventing an EPSG identity.
        let engineering = r#"ENGCRS["site grid",EDATUM["site"],CS[Cartesian,2],AXIS["(E)",east],AXIS["(N)",north],LENGTHUNIT["metre",1]]"#;
        for prj in [r#"LOCAL_CS["site grid",UNIT["metre",1]]"#, engineering] {
            assert!(SpatialRef::parse_literal(prj).is_ok(), "{prj:?}");
            assert_eq!(read_with(&format!("{prj}\n")), (None, Some(prj.to_string()), vec![]), "{prj:?}");
        }
        // Unsupported authorities, unknown codes and a keyword with only its name (#1032) retain
        // definition-shaped metadata too.
        for prj in ["IGNF:LAMB93", "ignf:LAMB93", "urn:ogc:def:crs:IGNF::LAMB93", "EPSG:999999", r#"ENGCRS["x"]"#] {
            assert!(SpatialRef::parse_literal(prj).is_err(), "{prj:?}");
            assert_eq!(read_with(&format!("{prj}\n")), (None, Some(prj.to_string()), vec![]), "{prj:?}");
        }
    }

    #[test]
    fn unreadable_prj_sidecars_warn_instead_of_becoming_silent_absences() {
        let _ = crate::warnings::take();
        assert!(decode_prj(vec![0xff], "p.prj").is_none());
        let warning = crate::warnings::take();
        assert_eq!(warning.len(), 1);
        assert!(warning[0].contains("p.prj is not UTF-8 text"));
        assert!(warning[0].contains("invalid utf-8"));
        assert_eq!(decode_prj("Réseau local".as_bytes().to_vec(), "p.prj").as_deref(), Some("Réseau local"));
        assert!(crate::warnings::take().is_empty());
        let directory = tempfile::tempdir().unwrap();
        assert!(read_prj(directory.path()).is_none());
        let warning = crate::warnings::take();
        assert_eq!(warning.len(), 1);
        assert!(warning[0].contains("cannot be read"));
        assert!(warning[0].contains(&directory.path().display().to_string()));
    }

    #[test]
    fn prj_warning_quotes_control_characters_in_the_layer_name() {
        let _ = crate::warnings::take();
        let mut layer = Layer::new("p\x1b\u{202e}");
        apply_prj(&mut layer, Some("not a CRS"));
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("p  .prj holds no CRS"), "{warnings:?}");
        assert!(!warnings[0].contains(['\x1b', '\u{202e}']));
    }

    /// A `.dbf` of one text field holding `cell`, its header declaring `count` records and the
    /// language driver id `ldid`.
    fn dbf(cell: &[u8], count: u32, ldid: u8) -> Vec<u8> {
        let width = cell.len() as u8;
        let mut d = vec![3u8, 125, 1, 1];
        d.extend_from_slice(&count.to_le_bytes());
        d.extend_from_slice(&65u16.to_le_bytes());
        d.extend_from_slice(&(1 + u16::from(width)).to_le_bytes());
        d.extend_from_slice(&[0; 17]);
        d.extend_from_slice(&[ldid, 0, 0]);
        d.extend_from_slice(b"NAME\0\0\0\0\0\0\0C\0\0\0\0");
        d.extend_from_slice(&[width, 0]);
        d.extend_from_slice(&[0; 14]);
        d.push(0x0D);
        d.push(b' ');
        d.extend_from_slice(cell);
        d.push(0x1A);
        d
    }

    /// Decodes the generated single text cell for the encoding regressions.
    fn text(d: &[u8], cpg: Option<&str>) -> String {
        text_with(d, cpg, None)
    }

    fn text_with(d: &[u8], cpg: Option<&str>, encoding_override: Option<&str>) -> String {
        let (_, records, _) = parse_dbf(d, cpg, encoding_override).unwrap();
        match &records[0].as_ref().unwrap()[0] {
            FieldValue::Text(s) => s.clone(),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn the_cpg_then_the_language_driver_decide_the_encoding() {
        // As pyogrio 0.13.0 (GDAL 3.12.4) reads them.
        let cp1252 = b"Z\xfcrich \x80";
        assert_eq!(text(&dbf(cp1252, 1, 0), Some("1252")), "Zürich €");
        assert_eq!(text(&dbf(cp1252, 1, 0), Some("CP1252\r\n")), "Zürich €");
        assert_eq!(text(&dbf(cp1252, 1, 0), Some("LATIN1")), "Zürich \u{80}");
        assert_eq!(text(&dbf("Zürich €".as_bytes(), 1, 0x57), Some("UTF-8")), "Zürich €");
        assert_eq!(text(&dbf(cp1252, 1, 0x03), None), "Zürich €");
        assert_eq!(text(&dbf(cp1252, 1, 0x57), None), "Zürich \u{80}");
        // Nothing names an encoding: GDAL does not recode, and pyogrio reads ISO-8859-1.
        assert_eq!(text(&dbf("Zürich".as_bytes(), 1, 0), None), "ZÃ¼rich");
    }

    #[test]
    fn decodes_the_code_pages_gdal_recodes_from() {
        // .cpg values as GDAL's ConvertCodePage reads them, then language driver ids.
        let privet = "Привет";
        assert_eq!(text(&dbf(b"\xcf\xf0\xe8\xe2\xe5\xf2", 1, 0), Some("1251")), privet);
        assert_eq!(text(&dbf(b"\xcf\xf0\xe8\xe2\xe5\xf2", 1, 0), Some("WINDOWS-1251")), privet);
        assert_eq!(text(&dbf(b"\xf0\xd2\xc9\xd7\xc5\xd4", 1, 0), Some("KOI8-R")), privet);
        assert_eq!(text(&dbf(b"\x8f\xe0\xa8\xa2\xa5\xe2", 1, 0), Some("866")), privet);
        assert_eq!(text(&dbf(b"\xa3\xf3d\xbc", 1, 0), Some("88592")), "Łódź");
        assert_eq!(text(&dbf(b"\xa3\xf3d\xbc", 1, 0), Some("ISO-8859-2")), "Łódź");
        assert_eq!(text(&dbf(b"\xc3\xe5\xe9\xdc", 1, 0), Some("1253")), "Γειά");
        assert_eq!(text(&dbf(b"\xa5and\xa3", 1, 0x01), None), "Ñandú");
        assert_eq!(text(&dbf(b"\xa5and\xa3", 1, 0x02), None), "Ñandú");
        assert_eq!(text(&dbf(b"\x8f\xe0\xa8\xa2\xa5\xe2", 1, 0x26), None), privet);
        assert_eq!(text(&dbf(b"\xcf\xf0\xe8\xe2\xe5\xf2", 1, 0xC9), None), privet);
        assert_eq!(text(&dbf(b"\xcf", 1, 0), Some("ANSI 1251")), "П");
        // Undefined bytes are skipped; a name iconv does not know leaves the text unrecoded.
        assert_eq!(text(&dbf(b"a\x81b", 1, 0), Some("1252")), "ab");
        assert_eq!(text(&dbf(b"\xcf", 1, 0), Some("NO_SUCH_ENCODING")), "\u{cf}");
        // Windows UTF-8 code page 65001 and UTF-8 BOM in .cpg decode as UTF-8.
        let cafe = "café".as_bytes();
        assert_eq!(text(&dbf(cafe, 1, 0), Some("65001")), "café");
        assert_eq!(text(&dbf(cafe, 1, 0), Some("CP65001")), "café");
        assert_eq!(text(&dbf(cafe, 1, 0), Some("ANSI 65001")), "café");
        assert_eq!(text(&dbf(cafe, 1, 0), Some("\u{feff}UTF-8")), "café");
        assert_eq!(text(&dbf(cafe, 1, 0), Some("\u{feff}65001\r\n")), "café");
        // A BOM-only .cpg is empty and falls through to LDID.
        assert_eq!(text(&dbf(b"\x80uro", 1, 0x03), Some("\u{feff}")), "€uro");
    }

    #[test]
    fn explicit_encoding_and_shape_encoding_override_cpg_and_ldid() {
        let utf8 = "café".as_bytes();
        let cp1252 = b"\x80uro";

        // Explicit ENCODING overrides .cpg, LDID, and SHAPE_ENCODING.
        assert_eq!(text_with(&dbf(utf8, 1, 0), None, Some("UTF-8")), "café");
        assert_eq!(text_with(&dbf(utf8, 1, 0x57), None, Some("UTF-8")), "café");
        assert_eq!(text_with(&dbf(cp1252, 1, 0x57), None, Some("CP1252")), "€uro");
        assert_eq!(text_with(&dbf(utf8, 1, 0), Some("1252"), Some("utf-8")), "café");
        assert_eq!(text_with(&dbf(cp1252, 1, 0), Some("UTF-8"), Some("win1252")), "€uro");
        assert_eq!(text_with(&dbf(cp1252, 1, 0), Some("1252"), Some("latin-1")), "\u{80}uro");
        crate::config::with_options(&[("SHAPE_ENCODING", "CP1252")], || {
            assert_eq!(text_with(&dbf(utf8, 1, 0x57), Some("1252"), Some("UTF-8")), "café");
        });

        // Explicit ENCODING rejects empty, unsupported, or glibc-divergent names (such as
        // SHIFT_JIS, whose glibc SJIS table differs from CP932) instead of falling back to Raw.
        for bad in ["", "   ", "NO_SUCH_ENCODING", "1252garbage", "UTF-8-BOGUS", "SHIFT_JIS", "SHIFT-JIS", "SHIFTJIS"] {
            assert!(parse_dbf(&dbf(utf8, 1, 0), None, Some(bad)).is_err(), "expected error for {bad:?}");
        }

        // Canonical glibc/iconv names used for GDAL open-option forwarding.
        assert_eq!(canonical_encoding_name("65001").unwrap(), "UTF-8");
        assert_eq!(canonical_encoding_name("win1252").unwrap(), "CP1252");
        assert_eq!(canonical_encoding_name("1252").unwrap(), "CP1252");
        assert_eq!(canonical_encoding_name("latin-1").unwrap(), "ISO-8859-1");
        assert_eq!(canonical_encoding_name("windows-31j").unwrap(), "CP932");
        assert_eq!(canonical_encoding_name("932").unwrap(), "CP932");
        assert!(canonical_encoding_name("shift_jis").is_err());

        // SHAPE_ENCODING overrides .cpg and LDID (matching GDAL 3.13.3).
        crate::config::with_options(&[("SHAPE_ENCODING", "UTF-8")], || {
            assert_eq!(text(&dbf(utf8, 1, 0), None), "café");
            assert_eq!(text(&dbf(utf8, 1, 0x57), None), "café");
            assert_eq!(text(&dbf(utf8, 1, 0), Some("1252")), "café");
            assert_eq!(text(&dbf(utf8, 1, 0), Some("NO_SUCH_CP")), "café");
        });
        crate::config::with_options(&[("SHAPE_ENCODING", "CP1252")], || {
            assert_eq!(text(&dbf(cp1252, 1, 0x57), None), "€uro");
            assert_eq!(text(&dbf(cp1252, 1, 0), Some("UTF-8")), "€uro");
        });
        // Empty SHAPE_ENCODING disables recoding (Raw / ISO-8859-1), overriding .cpg and LDID.
        let mut shp_layer = Layer::new("enc");
        shp_layer.add_field(FieldDef::new("name", FieldType::Text));
        shp_layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Text("abcd".into())] });
        let (shp_bytes, _) = encode_shapes(&shp_layer).unwrap();
        let no_opts = ShapefileOptions::default();

        crate::config::with_options(&[("SHAPE_ENCODING", "")], || {
            let (parsed, encs) =
                with_declared_encodings(|| parse(&shp_bytes, Some(&dbf(cp1252, 1, 0)), None, Some("1252"), "disabled", &no_opts).unwrap());
            assert_eq!(parsed.features[0].attributes[0], FieldValue::Text("\u{80}uro".into()));
            assert_eq!(encs, vec![("disabled".to_string(), "ISO-8859-1")]);
        });

        // Declared pyogrio encoding names are recorded per layer name, so multi-shapefile opens
        // keep each layer's own encoding.
        let (_, encs) = with_declared_encodings(|| {
            parse(&shp_bytes, Some(&dbf(utf8, 1, 0)), None, None, "raw_layer", &no_opts).unwrap();
            let utf8_opts = ShapefileOptions { encoding: Some("UTF-8".into()), ..Default::default() };
            parse(&shp_bytes, Some(&dbf(utf8, 1, 0)), None, None, "override_layer", &utf8_opts).unwrap();
            parse(&shp_bytes, Some(&dbf(utf8, 1, 0)), None, Some("65001"), "cp65001_layer", &no_opts).unwrap();
            parse(&shp_bytes, Some(&dbf(cp1252, 1, 0)), None, Some("1252"), "cp1252_layer", &no_opts).unwrap();
        });
        assert_eq!(
            encs,
            vec![
                ("raw_layer".to_string(), "ISO-8859-1"),
                ("override_layer".to_string(), "UTF-8"),
                ("cp65001_layer".to_string(), "UTF-8"),
                ("cp1252_layer".to_string(), "UTF-8"),
            ]
        );
    }

    #[test]
    fn non_utf8_cpg_with_valid_ldid_matches_gdal() {
        // Matches GDAL 3.12+: reading .cpg as raw bytes via lossy UTF-8 means an unrecognized
        // non-UTF-8 .cpg stays unrecoded (Raw / ISO-8859-1) rather than falling back to LDID,
        // while a valid leading code page followed by invalid UTF-8 bytes still decodes.
        let dir = tempfile::tempdir().unwrap();
        let mut layer = Layer::new("badcpg");
        layer.add_field(FieldDef::new("name", FieldType::Text));
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Text("abcd".into())] });

        let invalid_path = dir.path().join("invalid_cpg.shp");
        write(&layer, invalid_path.to_str().unwrap()).unwrap();
        std::fs::write(dir.path().join("invalid_cpg.dbf"), dbf(b"\x80uro", 1, 0x03)).unwrap();
        std::fs::write(dir.path().join("invalid_cpg.cpg"), b"\xff\xfe").unwrap();
        let (got, encs) = with_declared_encodings(|| read(invalid_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap());
        assert_eq!(got.features[0].attributes[0], FieldValue::Text("\u{80}uro".into()));
        assert_eq!(encs, vec![("invalid_cpg".to_string(), "ISO-8859-1")]);

        let prefix_path = dir.path().join("prefix_cpg.shp");
        write(&layer, prefix_path.to_str().unwrap()).unwrap();
        std::fs::write(dir.path().join("prefix_cpg.dbf"), dbf(b"\x80uro", 1, 0x57)).unwrap();
        std::fs::write(dir.path().join("prefix_cpg.cpg"), b"1252\xff").unwrap();
        let (got, encs) = with_declared_encodings(|| read(prefix_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap());
        assert_eq!(got.features[0].attributes[0], FieldValue::Text("€uro".into()));
        assert_eq!(encs, vec![("prefix_cpg".to_string(), "UTF-8")]);
    }

    #[test]
    fn encoding_override_applies_across_all_shapefile_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc.shp");
        let path_str = path.to_str().unwrap();
        let mut layer = Layer::new("enc");
        layer.add_field(FieldDef::new("name", FieldType::Text));
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Text("abcd".into())] });
        write(&layer, path_str).unwrap();

        // Replace the .dbf with CP1252 bytes under LDID 0x57 and a conflicting UTF-8 .cpg.
        let dbf_bytes = dbf(b"\x80uro", 1, 0x57);
        std::fs::write(dir.path().join("enc.dbf"), &dbf_bytes).unwrap();
        std::fs::write(dir.path().join("enc.cpg"), "UTF-8").unwrap();

        let mut opts = crate::VectorOpenOptions::default();
        assert!(opts.set("ENCODING", "CP1252").unwrap());

        // Whole read, ranged read, spatially filtered read, and streaming read all decode CP1252.
        let eager = read(path_str, &opts.shapefile).unwrap();
        assert_eq!(eager.features[0].attributes[0], FieldValue::Text("€uro".into()));

        let ranged = read_range(path_str, 0, Some(1), &opts.shapefile).unwrap();
        assert_eq!(ranged.features[0].attributes[0], FieldValue::Text("€uro".into()));

        let filtered = read_filtered(path_str, (0.0, 0.0, 5.0, 5.0), 0, Some(1), &opts.shapefile).unwrap();
        assert_eq!(filtered.features[0].attributes[0], FieldValue::Text("€uro".into()));

        let stream_reader = crate::stream::open_layers(path_str, &opts, 10).unwrap().remove(0);
        let streamed = stream_reader.read_all().unwrap();
        assert_eq!(streamed.features[0].attributes[0], FieldValue::Text("€uro".into()));

        let mut filtered_opts = opts.clone();
        filtered_opts.spatial_filter = Some((0.0, 0.0, 5.0, 5.0));
        let filtered_stream = crate::stream::open_layers(path_str, &filtered_opts, 10).unwrap().remove(0);
        let streamed_filtered = filtered_stream.read_all().unwrap();
        assert_eq!(streamed_filtered.features[0].attributes[0], FieldValue::Text("€uro".into()));

        // ZIP archive in memory honors ENCODING override as well.
        use std::io::Write;
        let mut zip_buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut zip_buf);
            let file_opts = zip::write::SimpleFileOptions::default();
            for ext in ["shp", "shx", "dbf", "cpg"] {
                zip.start_file(format!("enc.{ext}"), file_opts).unwrap();
                zip.write_all(&std::fs::read(dir.path().join(format!("enc.{ext}"))).unwrap()).unwrap();
            }
            zip.finish().unwrap();
        }
        let from_zip = crate::memory::open_vector_bytes(zip_buf.into_inner(), "enc.zip", &opts).unwrap();
        assert_eq!(from_zip.layers[0].features[0].attributes[0], FieldValue::Text("€uro".into()));
    }

    #[test]
    fn decodes_multi_byte_code_pages_as_gdal_recodes_them() {
        // As glibc's iconv recodes them in GDAL: undefined bytes skipped, a cut character ends
        // the text, and glibc's tables where they differ from the WHATWG ones.
        assert_eq!(text(&dbf(b"\x80\x93\xfa\x96\x7b", 1, 0), Some("932")), "日本");
        assert_eq!(text(&dbf(b"\xd6\xd0\xce\xc4", 1, 0), Some("936")), "中文");
        assert_eq!(text(&dbf(b"\xd6\xd0\xce", 1, 0), Some("CP936")), "中");
        assert_eq!(text(&dbf(b"\xaa\xa1x", 1, 0), Some("GBK")), "x");
        assert_eq!(text(&dbf(b"\xc7\xd1\xb1\xb9", 1, 0), Some("949")), "한국");
        assert_eq!(text(&dbf(b"\xa2\xe8\xea\xbf", 1, 0), Some("949")), "");
        assert_eq!(text(&dbf(b"\xa2\xe8xyz", 1, 0), Some("UHC")), "yz");
        assert_eq!(text(&dbf(b"\xa4\xa4\xa4\xe5\x80", 1, 0x78), None), "中文\u{80}");
        assert_eq!(text(&dbf(b"\x88\x62", 1, 0), Some("950")), "b");
        assert_eq!(text(&dbf(b"\xc6\xa1", 1, 0), Some("950")), "\u{f6b1}");
    }

    #[test]
    fn the_record_count_of_the_header_is_not_trusted() {
        // 4,294,967,295 records declared, one held: one is read, and nothing is allocated for
        // the others.
        let (_, records, _) = parse_dbf(&dbf(b"a", u32::MAX, 0), None, None).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records.capacity() < 1024, "{} records allocated", records.capacity());
    }

    #[test]
    fn corrupt_counts_give_no_geometry() {
        let mut rec = 5i32.to_le_bytes().to_vec();
        rec.extend_from_slice(&[0; 32]);
        rec.extend_from_slice(&(-1i32).to_le_bytes());
        rec.extend_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(parse_shape(&rec, OrganizePolygons::default()), None);
    }

    #[test]
    fn a_range_reads_the_features_a_whole_read_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.shp");
        let path = path.to_str().unwrap();
        let mut l = Layer::new("r");
        l.add_field(FieldDef::new("id", FieldType::Integer));
        l.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..50i64 {
            let g = (i % 7 != 3).then(|| Geometry::point(i as f64, -(i as f64)));
            l.push(Feature { fid: i as u64, geometry: g, attributes: vec![FieldValue::Integer(i), FieldValue::Text(format!("f{i}"))] });
        }
        write(&l, path).unwrap();
        let whole = read(path, &ShapefileOptions::default()).unwrap();
        let check = |skip: usize, max: Option<usize>| {
            let part = read_range(path, skip, max, &ShapefileOptions::default()).unwrap();
            let start = skip.min(whole.features.len());
            let end = max.map_or(whole.features.len(), |m| (start + m).min(whole.features.len()));
            let key = |f: &Feature| (f.fid, f.geometry.clone(), f.attributes.clone());
            let got: Vec<_> = part.features.iter().map(key).collect();
            let want: Vec<_> = whole.features[start..end].iter().map(key).collect();
            assert_eq!(got, want, "{skip} {max:?}");
            let fields = |l: &Layer| l.schema.fields().iter().map(|f| (f.name.clone(), f.field_type, f.width)).collect::<Vec<_>>();
            assert_eq!(fields(&part), fields(&whole));
            assert_eq!(part.crs_epsg(), whole.crs_epsg());
        };
        for (skip, max) in [(0, Some(10)), (3, Some(4)), (49, Some(1)), (45, Some(20)), (60, Some(5)), (10, None), (0, None)] {
            check(skip, max);
        }
        // Without the .shx, the record headers are scanned instead.
        std::fs::remove_file(dir.path().join("r.shx")).unwrap();
        for (skip, max) in [(3, Some(4)), (49, Some(1)), (10, None)] {
            check(skip, max);
        }
    }

    struct QixNode {
        bounds: [f64; 4],
        ids: Vec<i32>,
        children: Vec<QixNode>,
    }

    fn encode_qix_node(node: &QixNode, le: bool) -> Vec<u8> {
        let push_i32 = |buf: &mut Vec<u8>, v: i32| {
            buf.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
        };
        let push_f64 = |buf: &mut Vec<u8>, v: f64| {
            buf.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
        };
        let mut child_bytes = Vec::new();
        for child in &node.children {
            child_bytes.extend_from_slice(&encode_qix_node(child, le));
        }
        let mut out = Vec::with_capacity(44 + 4 * node.ids.len() + child_bytes.len());
        push_i32(&mut out, child_bytes.len() as i32);
        for b in node.bounds {
            push_f64(&mut out, b);
        }
        push_i32(&mut out, node.ids.len() as i32);
        for &id in &node.ids {
            push_i32(&mut out, id);
        }
        push_i32(&mut out, node.children.len() as i32);
        out.extend_from_slice(&child_bytes);
        out
    }

    fn encode_qix(root: &QixNode, total_shapes: u32, max_depth: u32, le: bool) -> Vec<u8> {
        let mut out = vec![b'S', b'Q', b'T', if le { 1 } else { 2 }, 1, 0, 0, 0];
        let push_u32 = |buf: &mut Vec<u8>, v: u32| {
            buf.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
        };
        push_u32(&mut out, total_shapes);
        push_u32(&mut out, max_depth);
        out.extend_from_slice(&encode_qix_node(root, le));
        out
    }

    struct CountingCursor {
        inner: std::io::Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl std::io::Read for CountingCursor {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    impl std::io::Seek for CountingCursor {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn qix_search_skips_non_overlapping_subtrees_in_both_byte_orders() {
        // 4 quadrant leaves with 100 shape IDs each (plus nested children in off-target quadrants).
        let big_leaf = |bounds, start: i32| QixNode { bounds, ids: (start..start + 100).collect(), children: Vec::new() };
        let off_branch =
            |bounds, start: i32| QixNode { bounds, ids: (start..start + 20).collect(), children: vec![big_leaf(bounds, start + 20)] };
        let root = QixNode {
            bounds: [0.0, 0.0, 100.0, 100.0],
            ids: vec![5, 2],
            children: vec![
                off_branch([0.0, 0.0, 49.0, 49.0], 10),
                off_branch([51.0, 0.0, 100.0, 49.0], 130),
                QixNode { bounds: [0.0, 51.0, 49.0, 100.0], ids: vec![250, 2, 251], children: vec![] },
                off_branch([51.0, 51.0, 100.0, 100.0], 260),
            ],
        };
        for le in [true, false] {
            let bytes = encode_qix(&root, 400, 3, le);
            let len = bytes.len() as u64;
            let mut reader = CountingCursor { inner: std::io::Cursor::new(bytes), bytes_read: 0 };
            let ids = qix_candidates(&mut reader, len, (10.0, 60.0, 20.0, 70.0), 400, &|_| Ok(())).unwrap().unwrap();
            assert_eq!(ids, vec![2, 5, 250, 251], "le={le}");
            // Non-overlapping subtrees (each ~500+ bytes) must be skipped by seeking, not read.
            assert!(reader.bytes_read < (len as usize) / 4, "le={le}: read {} of {} bytes", reader.bytes_read, len);
            // An empty/NaN normalized rectangle returns empty immediately without reading nodes.
            let empty =
                qix_candidates(&mut reader, len, (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), 400, &|_| Ok(()))
                    .unwrap()
                    .unwrap();
            assert!(empty.is_empty());
        }
    }

    #[test]
    fn qix_search_announces_a_small_subtree_it_enters_once_and_a_large_one_never() {
        // The root's subtree holds more than QIX_FETCH_BYTES, the first child's (400,000 ids)
        // less, with a child of its own inside it.
        let leaf = |bounds, ids: std::ops::Range<i32>| QixNode { bounds, ids: ids.collect(), children: Vec::new() };
        let inner = QixNode {
            bounds: [0.0, 0.0, 49.0, 100.0],
            ids: (0..400_000).collect(),
            children: vec![leaf([0.0, 0.0, 10.0, 10.0], 400_000..400_010)],
        };
        let root = QixNode {
            bounds: [0.0, 0.0, 100.0, 100.0],
            ids: Vec::new(),
            children: vec![inner, leaf([51.0, 0.0, 100.0, 100.0], 400_010..400_020), leaf([51.0, 0.0, 100.0, 100.0], 400_020..1_300_000)],
        };
        let bytes = encode_qix(&root, 1_300_000, 3, true);
        assert!(bytes.len() as u64 > QIX_FETCH_BYTES);
        let search = |rect| {
            let announced = std::cell::RefCell::new(Vec::new());
            let ids = qix_candidates(&mut std::io::Cursor::new(&bytes), bytes.len() as u64, rect, 1_300_000, &|ranges| {
                announced.borrow_mut().extend_from_slice(ranges);
                Ok(())
            })
            .unwrap()
            .unwrap();
            (ids, announced.into_inner())
        };
        // Into the first child: its subtree (16-byte header, the root's 44, then 44 and its ids,
        // and the grandchild's 44 and 10 ids) once, not the grandchild's inside it.
        let (ids, announced) = search((1.0, 1.0, 5.0, 5.0));
        assert_eq!(announced, [(60, 44 + 4 * 400_000 + 44 + 4 * 10)]);
        assert_eq!(ids.len(), 400_010);
        // Into the second: its own, and the first child's is skipped, not announced.
        let (ids, announced) = search((60.0, 1.0, 70.0, 5.0));
        assert_eq!(ids.len(), 10 + 900_000 - 20);
        assert_eq!(announced.len(), 1, "{announced:?}");
    }

    #[test]
    fn qix_malformed_or_stale_falls_back_to_none() {
        let valid_root = QixNode { bounds: [0.0, 0.0, 10.0, 10.0], ids: vec![0, 1, 2], children: Vec::new() };
        let valid = encode_qix(&valid_root, 3, 1, true);
        let run = |bytes: Vec<u8>, shx_count: usize| {
            let len = bytes.len() as u64;
            let mut c = std::io::Cursor::new(bytes);
            qix_candidates(&mut c, len, (0.0, 0.0, 10.0, 10.0), shx_count, &|_| Ok(())).unwrap()
        };

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(run(bad_magic, 3), None);

        // Bad byte order
        let mut bad_order = valid.clone();
        bad_order[3] = 3;
        assert_eq!(run(bad_order, 3), None);

        // Truncated header / truncated node
        assert_eq!(run(valid[..10].to_vec(), 3), None);
        assert_eq!(run(valid[..valid.len() - 4].to_vec(), 3), None);

        // Stale total_shapes mismatch
        assert_eq!(run(valid.clone(), 4), None);

        // Stale empty .qix (total_shapes=0, 60-byte empty root) for a non-empty shapefile
        let empty_root = QixNode { bounds: [0.0, 0.0, 0.0, 0.0], ids: vec![], children: Vec::new() };
        let empty_qix = encode_qix(&empty_root, 0, 0, true);
        assert_eq!(run(empty_qix.clone(), 0), Some(vec![]));
        assert_eq!(run(empty_qix, 5), None);

        // Leaf node with non-zero subtree offset
        let mut bad_leaf_offset = valid.clone();
        bad_leaf_offset[16..20].copy_from_slice(&4i32.to_le_bytes());
        assert_eq!(run(bad_leaf_offset, 3), None);

        // Shape ID out of shx_count range
        let oob_root = QixNode { bounds: [0.0, 0.0, 10.0, 10.0], ids: vec![0, 99], children: Vec::new() };
        assert_eq!(run(encode_qix(&oob_root, 3, 1, true), 3), None);

        // Excessive nesting depth (> 64)
        let mut deep = QixNode { bounds: [0.0, 0.0, 10.0, 10.0], ids: vec![0], children: Vec::new() };
        for _ in 0..70 {
            deep = QixNode { bounds: [0.0, 0.0, 10.0, 10.0], ids: vec![], children: vec![deep] };
        }
        assert_eq!(run(encode_qix(&deep, 1, 70, true), 1), None);
    }

    #[test]
    fn filtered_reads_match_unfiltered_with_and_without_qix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("polys.shp");
        let path_str = path.to_str().unwrap();

        let mut l = Layer::new("polys");
        l.add_field(FieldDef::new("id", FieldType::Integer));
        l.add_field(FieldDef::new("tag", FieldType::Text));
        // 20 polygons on a 5x4 grid, with a null geometry at index 6 and a deleted DBF slot at index 7.
        for i in 0..20usize {
            let x = (i % 5) as f64 * 10.0;
            let y = (i / 5) as f64 * 10.0;
            let geom = (i != 6).then(|| Geometry::Polygon {
                exterior: Ring::new(vec![Coord::xy(x, y), Coord::xy(x + 4.0, y), Coord::xy(x + 4.0, y + 4.0), Coord::xy(x, y + 4.0)]),
                interiors: Vec::new(),
            });
            l.push(Feature {
                fid: i as u64,
                geometry: geom,
                attributes: vec![FieldValue::Integer(i as i64), FieldValue::Text(format!("p{i}"))],
            });
        }
        write(&l, path_str).unwrap();

        // Mark slot 7 deleted in the DBF ('*').
        let dbf_path = dir.path().join("polys.dbf");
        let mut dbf_bytes = std::fs::read(&dbf_path).unwrap();
        let header_len = u16::from_le_bytes([dbf_bytes[8], dbf_bytes[9]]) as usize;
        let record_len = u16::from_le_bytes([dbf_bytes[10], dbf_bytes[11]]) as usize;
        dbf_bytes[header_len + 7 * record_len] = b'*';
        std::fs::write(&dbf_path, dbf_bytes).unwrap();

        let whole = read(path_str, &ShapefileOptions::default()).unwrap();
        let qix_root = QixNode {
            bounds: [0.0, 0.0, 44.0, 34.0],
            ids: vec![6], // null geometry stored at root
            children: vec![
                QixNode { bounds: [0.0, 0.0, 24.0, 14.0], ids: vec![0, 1, 2, 5, 7], children: vec![] },
                QixNode { bounds: [20.0, 0.0, 44.0, 14.0], ids: vec![3, 4, 8, 9], children: vec![] },
                QixNode { bounds: [0.0, 20.0, 24.0, 34.0], ids: vec![10, 11, 12, 15, 16, 17], children: vec![] },
                QixNode { bounds: [20.0, 20.0, 44.0, 34.0], ids: vec![13, 14, 18, 19], children: vec![] },
            ],
        };

        let check_all = |label: &str| {
            let boxes = [
                (9.0, 9.0, 31.0, 21.0),
                (31.0, 21.0, 9.0, 9.0),       // inverted corners
                (100.0, 100.0, 110.0, 110.0), // no hits
                (f64::NAN, 0.0, 50.0, 50.0),  // NaN -> empty
            ];
            for bbox in boxes {
                let rect = crate::drivers::vector::corners_extent(bbox);
                let expected: Vec<_> =
                    whole.features.iter().filter(|f| f.geometry.as_ref().is_some_and(|g| geometry_intersects(g, rect))).cloned().collect();
                for (skip, max) in [(0, None), (0, Some(0)), (1, Some(2)), (2, None), (99, Some(5))] {
                    let start = skip.min(expected.len());
                    let end = max.map_or(expected.len(), |m| (start + m).min(expected.len()));
                    let want = &expected[start..end];
                    let key = |f: &Feature| (f.fid, f.geometry.clone(), f.attributes.clone());
                    let want_keys: Vec<_> = want.iter().map(key).collect();

                    let opts = crate::VectorOpenOptions {
                        spatial_filter: Some(bbox),
                        skip_features: skip,
                        max_features: max,
                        ..Default::default()
                    };
                    let eager = crate::open_vector(path_str, &opts).unwrap().layers.remove(0);
                    assert_eq!(eager.features.iter().map(key).collect::<Vec<_>>(), want_keys, "{label} eager {bbox:?} {skip}/{max:?}");

                    let streamed = crate::stream::open_layers(path_str, &opts, 2).unwrap().remove(0).read_all().unwrap();
                    assert_eq!(streamed.features.iter().map(key).collect::<Vec<_>>(), want_keys, "{label} stream {bbox:?} {skip}/{max:?}");
                }
            }
        };

        // 1. Unindexed scan (no .qix)
        check_all("unindexed");

        // 2. Little-endian .qix
        let qix_path = dir.path().join("polys.qix");
        std::fs::write(&qix_path, encode_qix(&qix_root, 20, 2, true)).unwrap();
        check_all("qix-le");

        // 3. Big-endian .qix
        std::fs::write(&qix_path, encode_qix(&qix_root, 20, 2, false)).unwrap();
        check_all("qix-be");

        // 4. Corrupt .qix falls back to unindexed scan
        std::fs::write(&qix_path, b"not a qix").unwrap();
        check_all("corrupt-qix");

        // 5. Overwriting removes the stale .qix sidecar
        write(&l, path_str).unwrap();
        assert!(!qix_path.exists(), "overwrite must remove stale .qix");
    }

    #[test]
    fn unindexed_scan_falls_back_to_geometry_when_record_bbox_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad_bbox.shp");
        let path_str = path.to_str().unwrap();

        let mut l = Layer::new("bad_bbox");
        l.push(Feature {
            fid: 0,
            geometry: Some(Geometry::Polygon {
                exterior: Ring::new(vec![Coord::xy(5.0, 5.0), Coord::xy(6.0, 5.0), Coord::xy(6.0, 6.0), Coord::xy(5.0, 6.0)]),
                interiors: Vec::new(),
            }),
            attributes: Vec::new(),
        });
        write(&l, path_str).unwrap();

        // Corrupt the stored record bounding box (bytes 112..144) to NaN, then to inverted bounds.
        let mut shp = std::fs::read(&path).unwrap();
        shp[112..120].copy_from_slice(&f64::NAN.to_le_bytes());
        std::fs::write(&path, &shp).unwrap();
        let got = read_filtered(path_str, (4.5, 4.5, 6.5, 6.5), 0, None, &ShapefileOptions::default()).unwrap();
        assert_eq!(got.features.len(), 1);

        shp[112..120].copy_from_slice(&100.0f64.to_le_bytes()); // min_x > max_x
        shp[128..136].copy_from_slice(&0.0f64.to_le_bytes());
        std::fs::write(&path, &shp).unwrap();
        let got = read_filtered(path_str, (4.5, 4.5, 6.5, 6.5), 0, None, &ShapefileOptions::default()).unwrap();
        assert_eq!(got.features.len(), 1);
    }

    /// Regression test against a real `.qix` index generated by GDAL 3.10.3
    /// (`CREATE SPATIAL INDEX` on a 4x4 grid of 16 points at `(i % 4) * 10, (i / 4) * 10`).
    #[test]
    fn qix_search_matches_gdal_generated_index() {
        const GDAL_QIX: &[u8] = &[
            0x53, 0x51, 0x54, 0x01, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0xf0, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x3e, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3e, 0x40, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x80, 0x30, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x30, 0x40, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x2b, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3e,
            0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x30, 0x40, 0x04, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
            0x06, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2b, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x30, 0x40, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x3e, 0x40, 0x04, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00,
            0x00, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2b, 0x40,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2b, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3e, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x3e, 0x40, 0x04, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x0f, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

        for (bbox, expected) in [
            ((0.0, 0.0, 12.0, 12.0), vec![0usize, 1, 4, 5]),
            ((18.0, 18.0, 32.0, 32.0), vec![10, 11, 14, 15]),
            ((100.0, 100.0, 110.0, 110.0), vec![]),
        ] {
            let mut cursor = CountingCursor { inner: std::io::Cursor::new(GDAL_QIX.to_vec()), bytes_read: 0 };
            let got = qix_candidates(&mut cursor, GDAL_QIX.len() as u64, bbox, 16, &|_| Ok(())).unwrap().unwrap();
            assert_eq!(got, expected, "{bbox:?}");
            assert!(cursor.bytes_read < GDAL_QIX.len(), "{bbox:?}: read all {} bytes", cursor.bytes_read);
        }

        // End-to-end read with the real GDAL .qix next to the matching 16-point shapefile.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pts.shp");
        let path_str = path.to_str().unwrap();
        let mut l = Layer::new("pts");
        for i in 0..16usize {
            l.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::point(((i % 4) * 10) as f64, ((i / 4) * 10) as f64)),
                attributes: Vec::new(),
            });
        }
        write(&l, path_str).unwrap();
        std::fs::write(dir.path().join("pts.qix"), GDAL_QIX).unwrap();

        let opts = crate::VectorOpenOptions { spatial_filter: Some((18.0, 18.0, 32.0, 32.0)), ..Default::default() };
        let eager: Vec<u64> = crate::open_vector(path_str, &opts).unwrap().layers[0].features.iter().map(|f| f.fid).collect();
        let streamed: Vec<u64> =
            crate::stream::open_layers(path_str, &opts, 2).unwrap().remove(0).read_all().unwrap().features.iter().map(|f| f.fid).collect();
        assert_eq!(eager, vec![10, 11, 14, 15]);
        assert_eq!(streamed, eager);
    }

    #[test]
    fn qix_inverted_node_bounds_fall_back_to_shp_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inv.shp");
        let path_str = path.to_str().unwrap();
        let mut l = Layer::new("inv");
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(5.0, 5.0)), attributes: Vec::new() });
        write(&l, path_str).unwrap();

        let inverted_root = QixNode { bounds: [10.0, 0.0, 0.0, 10.0], ids: vec![0], children: Vec::new() };
        std::fs::write(dir.path().join("inv.qix"), encode_qix(&inverted_root, 1, 1, true)).unwrap();

        let opts = crate::VectorOpenOptions { spatial_filter: Some((4.0, 4.0, 6.0, 6.0)), ..Default::default() };
        let eager = crate::open_vector(path_str, &opts).unwrap().layers.remove(0);
        let streamed = crate::stream::open_layers(path_str, &opts, 2).unwrap().remove(0).read_all().unwrap();
        assert_eq!(eager.features.len(), 1);
        assert_eq!(eager.features[0].fid, 0);
        assert_eq!(streamed.features.len(), 1);
        assert_eq!(streamed.features[0].fid, 0);
    }

    #[test]
    fn qix_invalid_shx_offset_falls_back_to_shp_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad_shx.shp");
        let path_str = path.to_str().unwrap();
        let mut l = Layer::new("bad_shx");
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(5.0, 5.0)), attributes: Vec::new() });
        l.push(Feature { fid: 1, geometry: Some(Geometry::point(5.5, 5.5)), attributes: Vec::new() });
        write(&l, path_str).unwrap();

        let root = QixNode { bounds: [0.0, 0.0, 10.0, 10.0], ids: vec![0, 1], children: Vec::new() };
        std::fs::write(dir.path().join("bad_shx.qix"), encode_qix(&root, 2, 1, true)).unwrap();

        // Corrupt the second .shx entry (offset = 0) while leaving the first valid.
        let shx_path = dir.path().join("bad_shx.shx");
        let mut shx = std::fs::read(&shx_path).unwrap();
        shx[108..112].copy_from_slice(&0u32.to_be_bytes());
        std::fs::write(&shx_path, shx).unwrap();

        let opts = crate::VectorOpenOptions { spatial_filter: Some((4.0, 4.0, 6.0, 6.0)), ..Default::default() };
        let eager: Vec<u64> = crate::open_vector(path_str, &opts).unwrap().layers[0].features.iter().map(|f| f.fid).collect();
        let streamed: Vec<u64> =
            crate::stream::open_layers(path_str, &opts, 1).unwrap().remove(0).read_all().unwrap().features.iter().map(|f| f.fid).collect();
        assert_eq!(eager, vec![0, 1]);
        assert_eq!(streamed, vec![0, 1]);
    }

    #[test]
    fn in_memory_shapefile_read_matches_local_spatial_filter_and_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mem.shp");
        let path_str = path.to_str().unwrap();
        let mut l = Layer::new("mem");
        l.add_field(FieldDef::new("id", FieldType::Integer));
        for i in 0..10i64 {
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 0.0)), attributes: vec![FieldValue::Integer(i)] });
        }
        write(&l, path_str).unwrap();

        let opts = crate::VectorOpenOptions {
            spatial_filter: Some((2.5, -1.0, 7.5, 1.0)),
            skip_features: 1,
            max_features: Some(2),
            ..Default::default()
        };
        let local = crate::open_vector(path_str, &opts).unwrap().layers.remove(0);

        // Zip archive opened via memory::open
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let zo = zip::write::SimpleFileOptions::default();
            for ext in ["shp", "shx", "dbf", "cpg"] {
                let p = dir.path().join(format!("mem.{ext}"));
                if p.exists() {
                    zw.start_file(format!("mem.{ext}"), zo).unwrap();
                    std::io::Write::write_all(&mut zw, &std::fs::read(&p).unwrap()).unwrap();
                }
            }
            zw.finish().unwrap();
        }
        let archived = crate::memory::open_vector_bytes(buf.into_inner(), "mem.zip", &opts).unwrap();
        let key = |f: &Feature| (f.fid, f.geometry.clone(), f.attributes.clone());
        assert_eq!(archived.layers[0].features.iter().map(key).collect::<Vec<_>>(), local.features.iter().map(key).collect::<Vec<_>>());
        assert_eq!(local.features.iter().map(|f| f.fid).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[test]
    fn qix_candidates_rejects_oversized_node_without_unbounded_allocation() {
        // 56-byte truncated `.qix` claiming 1 billion shapes under a spoofed 4 GB file length.
        let count = 1_000_000_000u32;
        let mut qix = Vec::with_capacity(56);
        qix.extend_from_slice(b"SQT");
        qix.push(1); // little-endian
        qix.extend_from_slice(&[1, 0, 0, 0]); // version 1
        qix.extend_from_slice(&count.to_le_bytes());
        qix.extend_from_slice(&1u32.to_le_bytes()); // depth
        qix.extend_from_slice(&0i32.to_le_bytes()); // offset
        for v in [0.0f64, 0.0, 10.0, 10.0] {
            qix.extend_from_slice(&v.to_le_bytes());
        }
        qix.extend_from_slice(&(count as i32).to_le_bytes()); // num_shapes
        let mut cursor = std::io::Cursor::new(qix);
        let no_fetch = |_: &[(u64, u64)]| Ok(());
        let spoofed_len = 16 + 44 + u64::from(count) * 4;
        let res = qix_candidates(&mut cursor, spoofed_len, (1.0, 1.0, 2.0, 2.0), count as usize, &no_fetch).unwrap();
        assert_eq!(res, None);
    }

    type MultiPatchPart<'a> = (i32, &'a [(f64, f64, f64)]);

    fn encode_multipatch_record(parts: &[MultiPatchPart<'_>], m_values: Option<&[f64]>) -> Vec<u8> {
        let mut starts = Vec::with_capacity(parts.len());
        let mut part_types = Vec::with_capacity(parts.len());
        let mut pts = Vec::new();
        let mut zs = Vec::new();
        for &(part_type, coords) in parts {
            starts.push(pts.len() as i32);
            part_types.push(part_type);
            for &(x, y, z) in coords {
                pts.push((x, y));
                zs.push(z);
            }
        }
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for &(x, y) in &pts {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        if pts.is_empty() {
            (min_x, min_y, max_x, max_y) = (0.0, 0.0, 0.0, 0.0);
        }
        let (min_z, max_z) = zs.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &z| (lo.min(z), hi.max(z)));
        let (min_z, max_z) = if zs.is_empty() { (0.0, 0.0) } else { (min_z, max_z) };

        let mut rec = Vec::new();
        rec.extend_from_slice(&MULTIPATCH.to_le_bytes());
        for v in [min_x, min_y, max_x, max_y] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        rec.extend_from_slice(&(parts.len() as i32).to_le_bytes());
        rec.extend_from_slice(&(pts.len() as i32).to_le_bytes());
        for s in starts {
            rec.extend_from_slice(&s.to_le_bytes());
        }
        for t in part_types {
            rec.extend_from_slice(&t.to_le_bytes());
        }
        for (x, y) in pts {
            rec.extend_from_slice(&x.to_le_bytes());
            rec.extend_from_slice(&y.to_le_bytes());
        }
        rec.extend_from_slice(&min_z.to_le_bytes());
        rec.extend_from_slice(&max_z.to_le_bytes());
        for z in zs {
            rec.extend_from_slice(&z.to_le_bytes());
        }
        if let Some(ms) = m_values {
            let (min_m, max_m) =
                ms.iter().copied().filter(|m| *m > -1e38).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), m| (lo.min(m), hi.max(m)));
            let (min_m, max_m) = if min_m.is_finite() { (min_m, max_m) } else { (0.0, 0.0) };
            rec.extend_from_slice(&min_m.to_le_bytes());
            rec.extend_from_slice(&max_m.to_le_bytes());
            for &m in ms {
                rec.extend_from_slice(&m.to_le_bytes());
            }
        }
        rec
    }

    fn write_multipatch_shapefile(dir: &Path, name: &str, records: &[Vec<u8>]) -> PathBuf {
        let mut shp_records = Vec::new();
        let mut shx_entries = Vec::new();
        let mut offset_words = 50u32;
        for (idx, content) in records.iter().enumerate() {
            let content_words = (content.len() / 2) as u32;
            shp_records.extend_from_slice(&((idx + 1) as u32).to_be_bytes());
            shp_records.extend_from_slice(&content_words.to_be_bytes());
            shp_records.extend_from_slice(content);
            shx_entries.extend_from_slice(&offset_words.to_be_bytes());
            shx_entries.extend_from_slice(&content_words.to_be_bytes());
            offset_words += 4 + content_words;
        }
        let header = |words: u32| {
            let mut h = Vec::with_capacity(100);
            h.extend_from_slice(&9994u32.to_be_bytes());
            h.extend_from_slice(&[0u8; 20]);
            h.extend_from_slice(&words.to_be_bytes());
            h.extend_from_slice(&1000u32.to_le_bytes());
            h.extend_from_slice(&MULTIPATCH.to_le_bytes());
            for v in [0.0f64, 0.0, 20.0, 20.0, 0.0, 10.0, 0.0, 0.0] {
                h.extend_from_slice(&v.to_le_bytes());
            }
            h
        };
        let shp_path = dir.join(format!("{name}.shp"));
        std::fs::write(&shp_path, [header(50 + (shp_records.len() / 2) as u32), shp_records].concat()).unwrap();
        std::fs::write(dir.join(format!("{name}.shx")), [header(50 + (shx_entries.len() / 2) as u32), shx_entries].concat()).unwrap();

        // Minimal DBF with a single 4-digit integer field `id`.
        let mut dbf = Vec::new();
        dbf.extend_from_slice(&[3, 126, 1, 1]);
        dbf.extend_from_slice(&(records.len() as u32).to_le_bytes());
        dbf.extend_from_slice(&65u16.to_le_bytes());
        dbf.extend_from_slice(&5u16.to_le_bytes());
        dbf.extend_from_slice(&[0u8; 20]);
        let mut field_name = [0u8; 11];
        field_name[..2].copy_from_slice(b"id");
        dbf.extend_from_slice(&field_name);
        dbf.push(b'N');
        dbf.extend_from_slice(&[0u8; 4]);
        dbf.extend_from_slice(&[4, 0]);
        dbf.extend_from_slice(&[0u8; 14]);
        dbf.push(0x0d);
        for i in 1..=records.len() {
            dbf.push(b' ');
            dbf.extend_from_slice(format!("{i:>4}").as_bytes());
        }
        dbf.push(0x1a);
        std::fs::write(dir.join(format!("{name}.dbf")), dbf).unwrap();
        shp_path
    }

    #[test]
    fn multipatch_decodes_all_part_types_and_measures() {
        let outer = [(0.0, 0.0, 1.0), (0.0, 4.0, 1.0), (4.0, 4.0, 1.0), (4.0, 0.0, 1.0), (0.0, 0.0, 1.0)];
        let hole = [(1.0, 1.0, 1.0), (3.0, 1.0, 1.0), (3.0, 3.0, 1.0), (1.0, 3.0, 1.0), (1.0, 1.0, 1.0)];
        let outer2 = [(6.0, 0.0, 2.0), (6.0, 4.0, 2.0), (10.0, 4.0, 2.0), (10.0, 0.0, 2.0), (6.0, 0.0, 2.0)];
        let strip = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (0.0, 1.0, 3.0), (1.0, 1.0, 4.0), (2.0, 0.0, 5.0)];
        let fan = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (1.0, 1.0, 3.0), (0.0, 1.0, 4.0)];
        let wall = [(0.0, 0.0, 0.0), (4.0, 0.0, 0.0), (4.0, 0.0, 4.0), (0.0, 0.0, 4.0), (0.0, 0.0, 0.0)];
        let window = [(1.0, 0.0, 1.0), (3.0, 0.0, 1.0), (3.0, 0.0, 3.0), (1.0, 0.0, 3.0), (1.0, 0.0, 1.0)];

        let xyz = |pts: &[(f64, f64, f64)]| Ring::new(pts.iter().map(|&(x, y, z)| Coord::xyz(x, y, z)).collect());

        // OuterRing + InnerRing (including 3D vertical wall with window)
        let rec = encode_multipatch_record(&[(PART_OUTER_RING, &outer), (PART_INNER_RING, &hole)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![xyz(&hole[..4])])]))
        );

        let rec = encode_multipatch_record(&[(PART_OUTER_RING, &wall), (PART_INNER_RING, &window)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&wall[..4]), vec![xyz(&window[..4])])]))
        );

        // Standalone InnerRing starts a polygon
        let rec = encode_multipatch_record(&[(PART_INNER_RING, &hole)], None);
        assert_eq!(parse_shape(&rec, OrganizePolygons::default()), Some(Geometry::MultiPolygon(vec![(xyz(&hole[..4]), vec![])])));

        // TriangleStrip (5 points -> 3 triangles: [0,1,2], [1,2,3], [2,3,4])
        let rec = encode_multipatch_record(&[(PART_TRIANGLE_STRIP, &strip)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![
                (xyz(&[strip[0], strip[1], strip[2]]), vec![]),
                (xyz(&[strip[1], strip[2], strip[3]]), vec![]),
                (xyz(&[strip[2], strip[3], strip[4]]), vec![]),
            ]))
        );

        // TriangleFan (4 points -> 2 triangles: [0,1,2], [0,2,3])
        let rec = encode_multipatch_record(&[(PART_TRIANGLE_FAN, &fan)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&[fan[0], fan[1], fan[2]]), vec![]), (xyz(&[fan[0], fan[2], fan[3]]), vec![]),]))
        );

        // FirstRing + Ring (two separate polygon groups)
        let rec = encode_multipatch_record(&[(PART_FIRST_RING, &outer), (PART_RING, &hole), (PART_FIRST_RING, &outer2)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![xyz(&hole[..4])]), (xyz(&outer2[..4]), vec![])]))
        );

        // Standalone Ring followed by Ring
        let rec = encode_multipatch_record(&[(PART_RING, &outer), (PART_RING, &hole)], None);
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![xyz(&hole[..4])])]))
        );

        // Mixed parts: OuterRing + InnerRing + TriangleStrip + InnerRing (strip closes previous ring polygon)
        let rec = encode_multipatch_record(
            &[(PART_OUTER_RING, &outer), (PART_INNER_RING, &hole), (PART_TRIANGLE_STRIP, &strip[..4]), (PART_INNER_RING, &outer2)],
            None,
        );
        assert_eq!(
            parse_shape(&rec, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![
                (xyz(&outer[..4]), vec![xyz(&hole[..4])]),
                (xyz(&[strip[0], strip[1], strip[2]]), vec![]),
                (xyz(&[strip[1], strip[2], strip[3]]), vec![]),
                (xyz(&outer2[..4]), vec![]),
            ]))
        );

        // Optional M values: valid M preserved, nodata M (<= -1e38) stripped to None
        let rec_m = encode_multipatch_record(&[(PART_OUTER_RING, &outer)], Some(&[10.0, 20.0, 30.0, 40.0, 10.0]));
        let want_m = Ring::new(vec![
            Coord { x: 0.0, y: 0.0, z: Some(1.0), m: Some(10.0) },
            Coord { x: 0.0, y: 4.0, z: Some(1.0), m: Some(20.0) },
            Coord { x: 4.0, y: 4.0, z: Some(1.0), m: Some(30.0) },
            Coord { x: 4.0, y: 0.0, z: Some(1.0), m: Some(40.0) },
        ]);
        assert_eq!(parse_shape(&rec_m, OrganizePolygons::default()), Some(Geometry::MultiPolygon(vec![(want_m, vec![])])));

        let rec_nodata_m = encode_multipatch_record(&[(PART_OUTER_RING, &outer)], Some(&[-1e39; 5]));
        assert_eq!(parse_shape(&rec_nodata_m, OrganizePolygons::default()), Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![])])));
    }

    #[test]
    fn multipatch_readers_spatial_filter_and_archive_agree() {
        let dir = tempfile::tempdir().unwrap();
        let near_ring = [(0.0, 0.0, 1.0), (0.0, 1.0, 1.0), (1.0, 1.0, 1.0), (1.0, 0.0, 1.0), (0.0, 0.0, 1.0)];
        let mid_strip = [(5.0, 5.0, 2.0), (6.0, 5.0, 3.0), (5.0, 6.0, 4.0), (6.0, 6.0, 5.0)];
        let far_fan = [(15.0, 15.0, 1.0), (16.0, 15.0, 2.0), (16.0, 16.0, 3.0), (15.0, 16.0, 4.0)];
        let records = vec![
            encode_multipatch_record(&[(PART_OUTER_RING, &near_ring)], None),
            encode_multipatch_record(&[(PART_TRIANGLE_STRIP, &mid_strip)], None),
            encode_multipatch_record(&[(PART_TRIANGLE_FAN, &far_fan)], None),
        ];
        let shp_path = write_multipatch_shapefile(dir.path(), "patches", &records);
        let path_str = shp_path.to_str().unwrap();

        // Check fast head bbox check on MultiPatch records directly.
        assert!(shape_head_may_intersect(&records[0], (-1.0, -1.0, 0.5, 0.5)));
        assert!(!shape_head_may_intersect(&records[0], (4.0, 4.0, 7.0, 7.0)));
        assert!(shape_head_may_intersect(&records[1], (4.0, 4.0, 7.0, 7.0)));
        assert!(!shape_head_may_intersect(&records[2], (4.0, 4.0, 7.0, 7.0)));
        assert!(!shape_head_may_intersect(&records[0][..20], (0.0, 0.0, 1.0, 1.0)));

        // Whole read: geometry type, bounds, features
        let mut whole = read(path_str, &ShapefileOptions::default()).unwrap();
        assert_eq!(whole.geom_type, Some(GeometryType::MultiPolygon));
        assert_eq!(crate::vector::geometry_type_name(&whole), "MultiPolygon Z");
        assert_eq!(whole.features.len(), 3);
        let bbox = whole.bbox().expect("bounds present");
        assert_eq!((bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y), (0.0, 0.0, 16.0, 16.0));

        // Ranged read matches whole read slice
        let ranged = read_range(path_str, 1, Some(1), &ShapefileOptions::default()).unwrap();
        assert_eq!(ranged.geom_type, Some(GeometryType::MultiPolygon));
        assert_eq!(ranged.features.len(), 1);
        assert_eq!(ranged.features[0].geometry, whole.features[1].geometry);

        // Filtered read (unindexed scan) and streamed read agree
        let filter_opts = crate::VectorOpenOptions { spatial_filter: Some((4.5, 4.5, 6.5, 6.5)), ..Default::default() };
        let filtered = crate::open_vector(path_str, &filter_opts).unwrap().layers.remove(0);
        let streamed = crate::stream::open_layers(path_str, &filter_opts, 2).unwrap().remove(0).read_all().unwrap();
        assert_eq!(filtered.features.len(), 1);
        assert_eq!(filtered.features[0].fid, 1);
        assert_eq!(filtered.features[0].geometry, whole.features[1].geometry);
        assert_eq!(streamed.features.len(), 1);
        assert_eq!(streamed.features[0].geometry, whole.features[1].geometry);

        // Filtered read with .qix spatial index agrees
        let root = QixNode {
            bounds: [0.0, 0.0, 16.0, 16.0],
            ids: vec![],
            children: vec![
                QixNode { bounds: [0.0, 0.0, 1.0, 1.0], ids: vec![0], children: vec![] },
                QixNode { bounds: [5.0, 5.0, 6.0, 6.0], ids: vec![1], children: vec![] },
                QixNode { bounds: [15.0, 15.0, 16.0, 16.0], ids: vec![2], children: vec![] },
            ],
        };
        std::fs::write(dir.path().join("patches.qix"), encode_qix(&root, 3, 2, true)).unwrap();
        let indexed = crate::open_vector(path_str, &filter_opts).unwrap().layers.remove(0);
        assert_eq!(indexed.features.len(), 1);
        assert_eq!(indexed.features[0].fid, 1);
        assert_eq!(indexed.features[0].geometry, whole.features[1].geometry);

        // Empty MultiPatch shapefile still declares MultiPolygon rather than None.
        let empty_path = write_multipatch_shapefile(dir.path(), "empty_patches", &[]);
        let empty_layer = read(empty_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap();
        assert_eq!(empty_layer.geom_type, Some(GeometryType::MultiPolygon));
        assert_eq!(crate::vector::geometry_type_name(&empty_layer), "MultiPolygon");
    }

    #[test]
    fn multipatch_malformed_records_return_none_without_panicking() {
        // Negative num_parts / num_points
        let mut rec = MULTIPATCH.to_le_bytes().to_vec();
        rec.extend_from_slice(&[0u8; 32]);
        rec.extend_from_slice(&(-1i32).to_le_bytes());
        rec.extend_from_slice(&4i32.to_le_bytes());
        assert_eq!(parse_shape(&rec, OrganizePolygons::default()), None);

        // Integer overflow / huge counts in tiny record
        let mut rec = MULTIPATCH.to_le_bytes().to_vec();
        rec.extend_from_slice(&[0u8; 32]);
        rec.extend_from_slice(&i32::MAX.to_le_bytes());
        rec.extend_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(parse_shape(&rec, OrganizePolygons::default()), None);

        // Zero parts / zero points
        let rec = encode_multipatch_record(&[], None);
        assert_eq!(parse_shape(&rec, OrganizePolygons::default()), None);

        // Truncated Z array (missing Z section and partial Z section)
        let valid =
            encode_multipatch_record(&[(PART_OUTER_RING, &[(0.0, 0.0, 1.0), (0.0, 1.0, 1.0), (1.0, 1.0, 1.0), (0.0, 0.0, 1.0)])], None);
        assert_eq!(parse_shape(&valid[..valid.len() - 48], OrganizePolygons::default()), None);
        assert_eq!(parse_shape(&valid[..valid.len() - 8], OrganizePolygons::default()), None);

        // Out-of-bounds part offset (part 0 starts past num_points)
        let mut bad_offset = valid.clone();
        bad_offset[44..48].copy_from_slice(&99i32.to_le_bytes());
        assert_eq!(parse_shape(&bad_offset, OrganizePolygons::default()), None);

        // Decreasing part offsets
        let two = encode_multipatch_record(
            &[
                (PART_OUTER_RING, &[(0.0, 0.0, 1.0), (1.0, 0.0, 1.0), (0.0, 1.0, 1.0)]),
                (PART_OUTER_RING, &[(2.0, 0.0, 1.0), (3.0, 0.0, 1.0), (2.0, 1.0, 1.0)]),
            ],
            None,
        );
        let mut dec = two.clone();
        dec[44..48].copy_from_slice(&3i32.to_le_bytes());
        dec[48..52].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(parse_shape(&dec, OrganizePolygons::default()), None);

        // Degenerate strip/fan (< 3 points) and unknown part types
        let short_strip = encode_multipatch_record(&[(PART_TRIANGLE_STRIP, &[(0.0, 0.0, 1.0), (1.0, 0.0, 2.0)])], None);
        assert_eq!(parse_shape(&short_strip, OrganizePolygons::default()), None);

        let short_fan = encode_multipatch_record(&[(PART_TRIANGLE_FAN, &[(0.0, 0.0, 1.0), (1.0, 0.0, 2.0)])], None);
        assert_eq!(parse_shape(&short_fan, OrganizePolygons::default()), None);

        let unknown = encode_multipatch_record(&[(99, &[(0.0, 0.0, 1.0), (1.0, 0.0, 1.0), (0.0, 1.0, 1.0)])], None);
        assert_eq!(parse_shape(&unknown, OrganizePolygons::default()), None);

        let unknown_7 = encode_multipatch_record(&[(7, &[(0.0, 0.0, 1.0), (1.0, 0.0, 1.0), (0.0, 1.0, 1.0)])], None);
        assert_eq!(parse_shape(&unknown_7, OrganizePolygons::default()), None);
    }

    #[test]
    fn multipatch_degenerate_triangles_preserve_three_vertices() {
        // A degenerate triangle [A, B, A] has no closing vertex to strip; it must retain all 3 vertices.
        let degen = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (0.0, 0.0, 1.0)];
        let want = Ring::new(degen.iter().map(|&(x, y, z)| Coord::xyz(x, y, z)).collect());

        let strip_rec = encode_multipatch_record(&[(PART_TRIANGLE_STRIP, &degen)], None);
        assert_eq!(parse_shape(&strip_rec, OrganizePolygons::default()), Some(Geometry::MultiPolygon(vec![(want.clone(), vec![])])));

        let fan_rec = encode_multipatch_record(&[(PART_TRIANGLE_FAN, &degen)], None);
        assert_eq!(parse_shape(&fan_rec, OrganizePolygons::default()), Some(Geometry::MultiPolygon(vec![(want, vec![])])));
    }

    #[test]
    fn multipatch_skips_unknown_part_types_in_mixed_records() {
        let outer = [(0.0, 0.0, 1.0), (0.0, 4.0, 1.0), (4.0, 4.0, 1.0), (4.0, 0.0, 1.0), (0.0, 0.0, 1.0)];
        let hole = [(1.0, 1.0, 1.0), (3.0, 1.0, 1.0), (3.0, 3.0, 1.0), (1.0, 3.0, 1.0), (1.0, 1.0, 1.0)];
        let tri = [(0.0, 0.0, 1.0), (1.0, 0.0, 2.0), (0.0, 1.0, 3.0)];
        let xyz = |pts: &[(f64, f64, f64)]| Ring::new(pts.iter().map(|&(x, y, z)| Coord::xyz(x, y, z)).collect());

        // Known part + unknown part: unknown part is skipped and known part is preserved.
        let known_then_unknown = encode_multipatch_record(&[(PART_OUTER_RING, &outer), (7, &tri)], None);
        assert_eq!(
            parse_shape(&known_then_unknown, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![])]))
        );

        let unknown_then_known = encode_multipatch_record(&[(7, &tri), (PART_OUTER_RING, &outer)], None);
        assert_eq!(
            parse_shape(&unknown_then_known, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![])]))
        );

        // Unknown part closes the open ring polygon so a following InnerRing starts a new polygon.
        let outer_unknown_inner = encode_multipatch_record(&[(PART_OUTER_RING, &outer), (7, &tri), (PART_INNER_RING, &hole)], None);
        assert_eq!(
            parse_shape(&outer_unknown_inner, OrganizePolygons::default()),
            Some(Geometry::MultiPolygon(vec![(xyz(&outer[..4]), vec![]), (xyz(&hole[..4]), vec![])]))
        );
    }

    #[test]
    fn measured_m_only_and_zm_geometries_roundtrip_with_header_m_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let xym = |x, y, m| Coord { x, y, z: None, m: Some(m) };
        let xyzm = |x, y, z, m| Coord { x, y, z: Some(z), m: Some(m) };

        // 1. PointM (shape type 21)
        let mut pt_layer = Layer::new("point_m");
        pt_layer.add_feature(Some(Geometry::Point(xym(1.0, 2.0, 10.5))), &[]).unwrap();
        pt_layer.add_feature(Some(Geometry::Point(xym(3.0, 4.0, 25.25))), &[]).unwrap();
        let pt_path = dir.path().join("point_m.shp");
        write(&pt_layer, pt_path.to_str().unwrap()).unwrap();
        let shp_bytes = std::fs::read(&pt_path).unwrap();
        assert_eq!(i32::from_le_bytes(shp_bytes[32..36].try_into().unwrap()), 21);
        assert_eq!(f64::from_le_bytes(shp_bytes[84..92].try_into().unwrap()), 10.5);
        assert_eq!(f64::from_le_bytes(shp_bytes[92..100].try_into().unwrap()), 25.25);
        let back = read(pt_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap();
        assert_eq!(back.features[0].geometry, Some(Geometry::Point(xym(1.0, 2.0, 10.5))));
        assert_eq!(back.features[1].geometry, Some(Geometry::Point(xym(3.0, 4.0, 25.25))));

        // 2. PolyLineM (shape type 23)
        let mut line_layer = Layer::new("line_m");
        let line = Geometry::LineString(vec![xym(0.0, 0.0, 5.0), xym(1.0, 2.0, 15.0), xym(3.0, 4.0, 30.0)]);
        line_layer.add_feature(Some(line.clone()), &[]).unwrap();
        let line_path = dir.path().join("line_m.shp");
        write(&line_layer, line_path.to_str().unwrap()).unwrap();
        let shp_bytes = std::fs::read(&line_path).unwrap();
        assert_eq!(i32::from_le_bytes(shp_bytes[32..36].try_into().unwrap()), 23);
        assert_eq!(f64::from_le_bytes(shp_bytes[84..92].try_into().unwrap()), 5.0);
        assert_eq!(f64::from_le_bytes(shp_bytes[92..100].try_into().unwrap()), 30.0);
        let back = read(line_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap();
        assert_eq!(back.features[0].geometry, Some(line));

        // 3. PolygonM (shape type 25)
        let mut poly_layer = Layer::new("poly_m");
        let ring = Ring::new(vec![xym(0.0, 0.0, 1.0), xym(0.0, 2.0, 2.0), xym(2.0, 2.0, 3.0), xym(2.0, 0.0, 4.0), xym(0.0, 0.0, 1.0)]);
        poly_layer.add_feature(Some(Geometry::Polygon { exterior: ring, interiors: vec![] }), &[]).unwrap();
        let poly_path = dir.path().join("poly_m.shp");
        write(&poly_layer, poly_path.to_str().unwrap()).unwrap();
        let shp_bytes = std::fs::read(&poly_path).unwrap();
        assert_eq!(i32::from_le_bytes(shp_bytes[32..36].try_into().unwrap()), 25);
        assert_eq!(f64::from_le_bytes(shp_bytes[84..92].try_into().unwrap()), 1.0);
        assert_eq!(f64::from_le_bytes(shp_bytes[92..100].try_into().unwrap()), 4.0);
        let back = read(poly_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap();
        assert!(crate::vector::geometry_dims(back.features[0].geometry.as_ref().unwrap()) == (false, true));

        // 4. PolyLineZM (shape type 13) records both Z and M bounds in header
        let mut zm_layer = Layer::new("line_zm");
        let zm = Geometry::LineString(vec![xyzm(0.0, 0.0, 100.0, 2.5), xyzm(1.0, 1.0, 250.0, 9.5)]);
        zm_layer.add_feature(Some(zm.clone()), &[]).unwrap();
        let zm_path = dir.path().join("line_zm.shp");
        write(&zm_layer, zm_path.to_str().unwrap()).unwrap();
        let shp_bytes = std::fs::read(&zm_path).unwrap();
        assert_eq!(i32::from_le_bytes(shp_bytes[32..36].try_into().unwrap()), 13);
        assert_eq!(f64::from_le_bytes(shp_bytes[68..76].try_into().unwrap()), 100.0);
        assert_eq!(f64::from_le_bytes(shp_bytes[76..84].try_into().unwrap()), 250.0);
        assert_eq!(f64::from_le_bytes(shp_bytes[84..92].try_into().unwrap()), 2.5);
        assert_eq!(f64::from_le_bytes(shp_bytes[92..100].try_into().unwrap()), 9.5);
        let back = read(zm_path.to_str().unwrap(), &ShapefileOptions::default()).unwrap();
        assert_eq!(back.features[0].geometry, Some(zm));
    }
}
