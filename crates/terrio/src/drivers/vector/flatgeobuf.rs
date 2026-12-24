// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/flatgeobuf/ogrflatgeobuflayer.cpp
// No code is translated from these sources.

//! FlatGeobuf, read and written with the flatbuffers schema of the `flatgeobuf` crate.
//!
//! A file is decoded a piece at a time into a layer held in memory. Writing sorts the features
//! along a Hilbert curve and writes the packed R-tree spatial index, as GDAL does;
//! [`FlatGeobufOptions`] turn the index off and set the header's title and description.

#[cfg(feature = "parquet")]
pub(crate) mod columns;
pub(crate) mod cursor;

use super::profile::LayerProfile;
use crate::crs::SpatialRef;
use crate::vector::cursor::{DecodeBudget, GeometryRead};
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring};
use crate::{Error, Result};
use flatbuffers::{FlatBufferBuilder, ForwardsUOffset, Vector, WIPOffset};
pub(crate) use flatgeobuf::packed_r_tree::{NodeItem, PackedRTree, calc_extent, hilbert_sort};
use flatgeobuf::{
    Column, ColumnArgs, ColumnType, Crs, CrsArgs, Feature as FgbFeature, FeatureArgs, Geometry as FgbGeometry, GeometryArgs,
    GeometryType as FgbType, Header, HeaderArgs,
};

mod output;
pub use super::flatgeobuf_options::FlatGeobufOptions;
pub(crate) use output::DeclaredEncoder;

const MAGIC: [u8; 8] = [b'f', b'g', b'b', 3, b'f', b'g', b'b', 0];
const NODE_SIZE: u16 = 16;

/// Reads a FlatGeobuf file, a piece at a time: memory never holds the whole file. A pipe cannot be
/// sought, some mounts give a size of 0 for a file with content, and a file too short for a header
/// is to be refused by its first bytes: those are read whole first.
pub fn read(path: &str) -> Result<Layer> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() < 12 {
        return parse(&std::fs::read(path)?);
    }
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    Ok(read_filtered(&mut file, len, None, &|_| Ok(()))?.1)
}

thread_local! {
    /// The `(has_z, has_m)` of the headers parsed on this thread inside [`with_declared_dims`];
    /// `None` outside it.
    static DECLARED: std::cell::RefCell<Option<Vec<(bool, bool)>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f`, an open of vector datasets, and returns with its result the Z and M flags of each
/// FlatGeobuf header that `f` parsed on this thread, in reading order. A layer read from a
/// FlatGeobuf has no declared Z or M of its own, so they are returned beside it, as
/// [`super::geojson::with_declared_geometry_types`] returns GeoJSON layer types: from the read
/// that opens the file, without opening it again.
pub(crate) fn with_declared_dims<T>(f: impl FnOnce() -> T) -> (T, Vec<(bool, bool)>) {
    /// Restores the enclosing call's record, also when `f` panics.
    struct Scope(Option<Vec<(bool, bool)>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            let outer = self.0.take();
            DECLARED.with(|d| *d.borrow_mut() = outer);
        }
    }
    let scope = Scope(DECLARED.with(|d| d.replace(Some(Vec::new()))));
    let out = f();
    let declared = DECLARED.with(|d| d.borrow_mut().take()).unwrap_or_default();
    drop(scope);
    (out, declared)
}

/// Records a parsed header's Z and M flags (see [`with_declared_dims`]).
fn declare(has_z: bool, has_m: bool) {
    DECLARED.with(|d| {
        if let Some(dims) = d.borrow_mut().as_mut() {
            dims.push((has_z, has_m));
        }
    });
}

fn bad(what: &str) -> Error {
    Error::InvalidData(format!("FlatGeobuf: {what}"))
}

fn verifier(buf_len: usize) -> flatbuffers::VerifierOptions {
    flatbuffers::VerifierOptions {
        max_tables: buf_len.max(1024),
        max_apparent_size: buf_len.saturating_mul(8).max(1 << 20),
        ..Default::default()
    }
}

/// What decoding features needs of a file's header.
#[derive(Debug, Clone)]
pub(crate) struct FgbHeader {
    geometry_type: FgbType,
    has_z: bool,
    has_m: bool,
    columns: Vec<ColumnType>,
    /// The number of features (0 when the writer did not know it).
    pub(crate) features_count: u64,
    /// The node size of the packed R-tree spatial index, 0 without one.
    index_node_size: u16,
    /// The extent `[min_x, min_y, max_x, max_y]`, when the header has it.
    pub(crate) extent: Option<[f64; 4]>,
    /// The size of the spatial index following the header, in bytes.
    pub index_size: u64,
}

/// The length of the header (magic bytes and size-prefixed header) from the first 12 bytes of
/// a file.
pub(crate) fn header_len(start: &[u8]) -> Result<usize> {
    if start.len() < 12 || start[..3] != MAGIC[..3] || start[4..7] != MAGIC[4..7] {
        return Err(bad("not a FlatGeobuf file"));
    }
    usize::try_from(u32::from_le_bytes([start[8], start[9], start[10], start[11]]))
        .ok()
        .and_then(|n| n.checked_add(12))
        .ok_or_else(|| bad("header too large for this platform"))
}

/// Reads a file's header (`buf` holds at least its first [`header_len`] bytes): the layer
/// without its features, and what decoding them needs.
pub(crate) fn parse_header(buf: &[u8]) -> Result<(Layer, FgbHeader)> {
    let header_end = header_len(buf)?;
    let header_buf = buf.get(8..header_end).ok_or_else(|| bad("truncated header"))?;
    let header = flatgeobuf::size_prefixed_root_as_header_with_opts(&verifier(header_buf.len()), header_buf)
        .map_err(|e| bad(&format!("header: {e}")))?;

    let mut layer = Layer::new(header.name().unwrap_or_default());
    layer.geom_type = from_fgb_type(header.geometry_type());
    if let Some(crs) = header.crs() {
        let org = crs.org().unwrap_or("EPSG");
        let declared_epsg = crs.code() > 0 && org.eq_ignore_ascii_case("EPSG");
        if declared_epsg {
            // Keep the declared authority even when this build does not know the code.
            // Invalid redundant WKT must not remove that fallback.
            layer.set_crs_epsg(Some(crs.code() as u32));
        }
        let source = format!("FlatGeobuf layer '{}'", layer.name);
        if let Some(wkt) = crs.wkt().and_then(|w| super::stored_crs::definition(w, (!declared_epsg).then_some(source.as_str()))) {
            layer.set_crs_wkt(Some(wkt.to_string()));
            // A declared EPSG code is kept: identifying the WKT (which indexes the whole EPSG
            // table) only fills in a missing one.
            if layer.crs_epsg().is_none() {
                layer.set_crs_epsg(SpatialRef::from_wkt(wkt).epsg);
            }
        }
    }
    let columns: Vec<Column> = header.columns().map(|c| c.iter().collect()).unwrap_or_default();
    let mut fields = Vec::with_capacity(columns.len());
    for c in &columns {
        let ft = field_type(c.type_());
        let mut def = FieldDef::new(c.name(), ft);
        let width = usize::try_from(c.width()).unwrap_or(0);
        def.width = match c.type_() {
            ColumnType::Long | ColumnType::ULong | ColumnType::UInt => {
                // GDAL's Integer64 fields: a width of at least 10 keeps them 64-bit.
                if width >= 10 { width } else { crate::ops::vector_schema::INTEGER64_WIDTH }
            }
            _ if ft == FieldType::Integer => {
                // Narrower declared integer types stay 32-bit even with a display width >= 10.
                if width >= 10 { 0 } else { width }
            }
            _ => width,
        };
        if c.precision() > 0 {
            def = def.precision(c.precision() as usize);
        }
        fields.push(def);
    }
    for field in super::unique_field_defs(fields) {
        layer.add_field(field);
    }
    let count = header.features_count();
    // More features than any file can hold: the index's size would overflow.
    if count > u64::MAX >> 8 {
        return Err(bad("implausible feature count"));
    }
    let meta = FgbHeader {
        geometry_type: header.geometry_type(),
        has_z: header.has_z(),
        has_m: header.has_m(),
        columns: columns.iter().map(|c| c.type_()).collect(),
        features_count: count,
        index_node_size: header.index_node_size(),
        extent: header.envelope().filter(|e| e.len() >= 4).map(|e| [e.get(0), e.get(1), e.get(2), e.get(3)]),
        index_size: index_size(count, header.index_node_size()),
    };
    declare(meta.has_z, meta.has_m);
    Ok((layer, meta))
}

/// Decodes a feature: `fbuf` is its size-prefixed flatbuffer.
pub(crate) fn decode_feature(fbuf: &[u8], h: &FgbHeader, fid: u64) -> Result<Feature> {
    decode(fbuf, h, fid, Decode::Display, None)
}

/// Decodes a feature [`FgbEncoder::encode`] encoded, keeping the closing coordinate of each ring
/// as it is stored, so that encoding it again gives the same bytes.
pub(crate) fn decode_feature_exact(fbuf: &[u8], h: &FgbHeader, fid: u64) -> Result<Feature> {
    decode(fbuf, h, fid, Decode::Exact, None)
}

fn decode_for_cursor(fbuf: &[u8], h: &FgbHeader, ordinal: u64, geometry: GeometryRead, budget: &mut DecodeBudget) -> Result<Feature> {
    decode(fbuf, h, ordinal, Decode::Cursor(geometry), Some(budget))
}

#[derive(Clone, Copy)]
enum Decode {
    Display,
    Exact,
    Cursor(GeometryRead),
}

fn decode(fbuf: &[u8], h: &FgbHeader, fid: u64, mode: Decode, mut budget: Option<&mut DecodeBudget>) -> Result<Feature> {
    let strict = matches!(mode, Decode::Cursor(_));
    let mut options = verifier(fbuf.len());
    if strict {
        // Repeated offsets can make a small buffer appear to hold a large geometry tree.
        options.max_apparent_size = fbuf.len().saturating_mul(8);
    }
    let f = flatgeobuf::size_prefixed_root_as_feature_with_opts(&options, fbuf).map_err(|e| bad(&format!("feature {fid}: {e}")))?;
    if strict && f.columns().is_some_and(|c| !c.is_empty()) {
        return Err(Error::Unsupported("FlatGeobuf per-feature column declarations are not supported by the feature cursor".into()));
    }
    let properties = f.properties();
    if let Some(budget) = &mut budget {
        budget.claim_vec::<FieldValue>(h.columns.len())?;
        if let Some(props) = properties {
            // The property vector contains its string and blob bytes inline. Include their
            // encoded lengths and the property indexes before copying any decoded value.
            budget.claim(props.len())?;
        }
    }
    let omit = matches!(mode, Decode::Cursor(GeometryRead::Omit));
    let geometry = if let Some(g) = f.geometry().filter(|_| !omit) {
        let mut parts = fbuf.len().max(1024);
        validate_geometry(&g, h, &mut parts)?;
        if let Some(budget) = &mut budget {
            cursor::check_geometry(&g, h, h.geometry_type, budget)?;
        }
        to_geometry(&g, h.geometry_type, h.has_z, h.has_m, mode)
    } else {
        None
    };
    let mut attributes = vec![FieldValue::Null; h.columns.len()];
    if let Some(props) = properties {
        read_properties(props.bytes(), &h.columns, &mut attributes, strict).map_err(|e| bad(&format!("feature {fid}: {e}")))?;
    }
    Ok(Feature { fid, geometry, attributes })
}

/// Checks coordinate pairs, declared dimensions and part ends before any coordinate slicing.
/// Nested parts obey the same bounds; undeclared and extra ordinate values are ignored.
fn validate_geometry(g: &FgbGeometry, h: &FgbHeader, budget: &mut usize) -> Result<()> {
    if *budget == 0 {
        return Err(bad("geometry parts exceed buffer size budget"));
    }
    *budget -= 1;
    let n = g.xy().map_or(0, |xy| xy.len());
    if !n.is_multiple_of(2) {
        return Err(bad("odd XY coordinate count"));
    }
    // Only the dimensions the header declares are read. Undeclared vectors and extra values
    // are ignored, as in GDAL; declared dimensions still need enough values for every XY pair.
    for (declared, values) in [(h.has_z, g.z()), (h.has_m, g.m())] {
        match values {
            _ if !declared => {}
            Some(values) if values.len() < n / 2 => return Err(bad("short coordinate dimension")),
            None if n != 0 => return Err(bad("missing coordinate dimension")),
            _ => {}
        }
    }
    if let Some(ends) = g.ends() {
        let mut previous = 0;
        for end in ends {
            let end = end as usize;
            if end < previous || end > n / 2 {
                return Err(bad("geometry part ends decrease or exceed the coordinate count"));
            }
            previous = end;
        }
    }
    if let Some(parts) = g.parts() {
        for p in parts {
            validate_geometry(&p, h, budget)?;
        }
    }
    Ok(())
}

/// The size in bytes of the packed R-tree of `count` features, 0 without one. Computed in 64
/// bits, so that it does not overflow in 32-bit WebAssembly.
fn index_size(count: u64, node_size: u16) -> u64 {
    level_bounds(count, node_size).first().map_or(0, |l| l.1 * NODE_ITEM_LEN)
}

/// The size of an index node item: a bounding box and an offset.
const NODE_ITEM_LEN: u64 = 40;

/// The node ranges `[start, end)` of each level of a packed R-tree, the leaves first, as the
/// FlatGeobuf specification lays them out (the root first in the file).
fn level_bounds(count: u64, node_size: u16) -> Vec<(u64, u64)> {
    if count == 0 || node_size < 2 {
        return Vec::new();
    }
    let ns = node_size as u64;
    let mut n = count;
    let mut level_counts = vec![n];
    // At least two levels, as the reference implementation lays out one feature.
    loop {
        n = n.div_ceil(ns);
        level_counts.push(n);
        if n == 1 {
            break;
        }
    }
    let total: u64 = level_counts.iter().sum();
    // Levels from the root down start at the file's first node; the leaves are last.
    let mut out = Vec::with_capacity(level_counts.len());
    let mut end = total;
    for c in &level_counts {
        out.push((end - c, end));
        end -= c;
    }
    out
}

/// A complete size-prefixed feature and its next offset, or EOF at a record boundary.
fn next_feature(data: &[u8], pos: usize) -> Result<Option<(&[u8], usize)>> {
    if pos == data.len() {
        return Ok(None);
    }
    let prefix = data.get(pos..).and_then(|tail| tail.get(..4)).ok_or_else(|| bad("truncated feature size"))?;
    let len = u32::from_le_bytes(prefix.try_into().unwrap()) as usize;
    let end = pos.checked_add(4).and_then(|p| p.checked_add(len)).ok_or_else(|| bad("feature size overflow"))?;
    let feature = data.get(pos..end).ok_or_else(|| bad("truncated feature"))?;
    Ok(Some((feature, end)))
}

/// Parses a FlatGeobuf file held in memory.
pub fn parse(buf: &[u8]) -> Result<Layer> {
    let (mut layer, h) = parse_header(buf)?;
    let index_size = usize::try_from(h.index_size).map_err(|_| bad("an index too large for this platform"))?;
    let mut pos = header_len(buf)?.checked_add(index_size).filter(|&p| p <= buf.len()).ok_or_else(|| bad("truncated index"))?;
    let mut fid = 0u64;
    while let Some((fbuf, next)) = next_feature(buf, pos)? {
        pos = next;
        layer.push(decode_feature(fbuf, &h, fid)?);
        fid += 1;
    }
    check_count(fid, h.features_count)?;
    Ok(layer)
}

pub(crate) fn check_count(actual: u64, declared: u64) -> Result<()> {
    if declared != 0 && actual != declared {
        return Err(bad("feature count differs from header"));
    }
    Ok(())
}

/// What a FlatGeobuf header says about the file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FlatGeobufInfo {
    /// The layer name.
    pub name: String,
    /// The number of features (0 when the writer did not know it).
    pub feature_count: u64,
    /// The extent `[min_x, min_y, max_x, max_y]`, when the header has it.
    pub extent: Option<[f64; 4]>,
    /// The node size of the packed R-tree spatial index, 0 without one.
    pub index_node_size: u16,
    /// The size of the header (magic bytes included).
    pub header_size: u64,
    /// The size of the spatial index.
    pub index_size: u64,
    /// Whether the header declares Z coordinates for every geometry.
    pub has_z: bool,
    /// Whether the header declares M coordinates for every geometry.
    pub has_m: bool,
}

/// Reads a FlatGeobuf file's header, and the features whose bounding box intersects `bbox`
/// `(min_x, min_y, max_x, max_y)`, found with the packed R-tree spatial index: only the index
/// nodes on the way and those features are read. Without a filter, all features are read. Without an index
/// (`index_size` is then 0), every feature is read and those whose bounding box does not intersect
/// `bbox` are dropped. Callers filter the matches by their geometries. Feature ids are the
/// features' positions in the file, as in GDAL.
///
/// `prefetch` is told the byte ranges `(offset, length)` about to be read: the index nodes of a
/// level, then the features (see [`crate::sparse`]). Offsets are 64-bit throughout, so that
/// files larger than 4 GB are read in 32-bit WebAssembly too.
pub fn read_filtered<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    file_len: u64,
    bbox: Option<(f64, f64, f64, f64)>,
    prefetch: crate::sparse::Prefetch<'_>,
) -> Result<(FlatGeobufInfo, Layer)> {
    read_impl(r, file_len, bbox, false, prefetch, None)
}

/// Reads a FlatGeobuf file's header, and the layer it describes, without features.
pub fn read_header<R: std::io::Read + std::io::Seek>(r: &mut R, file_len: u64) -> Result<(FlatGeobufInfo, Layer)> {
    read_impl(r, file_len, None, true, &|_| Ok(()), None)
}

/// Parsed header state reused by an open indexed catalog.
pub(crate) struct PreparedIndex {
    pub info: FlatGeobufInfo,
    pub layer: Layer,
    pub metadata: Option<String>,
    header: FgbHeader,
    file_len: u64,
}
impl PreparedIndex {
    pub(crate) fn open<R: std::io::Read + std::io::Seek>(reader: &mut R, file_len: u64) -> Result<Self> {
        use std::io::SeekFrom;
        if file_len < 12 {
            return Err(bad("truncated header"));
        }
        reader.seek(SeekFrom::Start(0))?;
        let mut start = [0u8; 12];
        reader.read_exact(&mut start)?;
        let size = header_len(&start)?;
        if size as u64 > file_len {
            return Err(bad("truncated header"));
        }
        reader.seek(SeekFrom::Start(0))?;
        let mut bytes = vec![0u8; size];
        reader.read_exact(&mut bytes)?;
        let (layer, header) = parse_header(&bytes)?;
        let data_start = (size as u64).checked_add(header.index_size).filter(|v| *v <= file_len).ok_or_else(|| bad("truncated index"))?;
        let metadata = flatgeobuf::size_prefixed_root_as_header_with_opts(&verifier(bytes.len() - 8), &bytes[8..])
            .ok()
            .and_then(|h| h.metadata().map(str::to_string));
        let info = FlatGeobufInfo {
            name: layer.name.clone(),
            feature_count: header.features_count,
            extent: header.extent,
            index_node_size: header.index_node_size,
            header_size: size as u64,
            index_size: data_start - size as u64,
            has_z: header.has_z,
            has_m: header.has_m,
        };
        Ok(Self { info, layer, metadata, header, file_len })
    }
    pub(crate) fn query<R: std::io::Read + std::io::Seek>(&self, reader: &mut R, bbox: Option<(f64, f64, f64, f64)>) -> Result<Layer> {
        read_impl(reader, self.file_len, bbox, false, &|_| Ok(()), Some(self)).map(|(_, layer)| layer)
    }
    pub(crate) fn first<R: std::io::Read + std::io::Seek>(&self, reader: &mut R) -> Result<Layer> {
        use std::io::SeekFrom;
        let start = self.info.header_size + self.info.index_size;
        let mut layer = self.layer.clone();
        if start == self.file_len {
            return Ok(layer);
        }
        reader.seek(SeekFrom::Start(start))?;
        let mut prefix = [0u8; 4];
        reader.read_exact(&mut prefix)?;
        let size = u32::from_le_bytes(prefix) as u64 + 4;
        if start.checked_add(size).is_none_or(|end| end > self.file_len) {
            return Err(bad("truncated feature"));
        }
        let mut bytes = vec![0u8; usize::try_from(size).map_err(|_| bad("feature too large"))?];
        bytes[..4].copy_from_slice(&prefix);
        reader.read_exact(&mut bytes[4..])?;
        layer.push(decode_feature(&bytes, &self.header, 0)?);
        Ok(layer)
    }
}

/// Whether the remote file at `path` is a FlatGeobuf file: its URL's file name (a query string
/// aside) ends in `.fgb`, or names no driver (an object key or a signed URL without an extension)
/// and the file shows FlatGeobuf's magic number in its first bytes, which GDAL identifies it by
/// too. Those bytes are the ones the read after this one requests first, from the process-wide
/// cache. A feature service's request is not looked at: its service driver reads it. The request
/// for the bytes is made under the asset read policy (a URL it refuses is not requested, and is
/// left to the readers that report the refusal) and fails to `false` for the same reason.
#[cfg(remote)]
pub(crate) fn is_remote(path: &str) -> bool {
    use crate::formats::{RasterDriver, VectorDriver};
    let location = crate::vfs::Location::parse(path);
    let Some(remote) = location.remote() else { return false };
    let name = location.file_name();
    match VectorDriver::for_extension(&name) {
        Some(driver) => driver == VectorDriver::FlatGeobuf,
        None => {
            RasterDriver::for_extension(&name).is_none()
                && !crate::stream::feature_service(path)
                && crate::http::head(&remote, crate::http::FIRST_READ).is_ok_and(|head| crate::formats::sniff(&head) == Some("FLATGEOBUF"))
        }
    }
}

/// A remote FlatGeobuf file (a URL whose file name ends in `.fgb`, or names no driver and shows
/// FlatGeobuf's magic number: see [`is_remote`]) with a spatial index, read with
/// a bbox by range requests: its header, the index nodes on the way a level at a time, then the
/// features found, each step's ranges fetched together through the block cache. Its layer is named
/// after the file. `None` for other paths, for a file without an index, and for a bbox that
/// contains the header's extent (every feature is inside it: see [`covers_extent`]), which
/// [`crate::stream::remote_flatgeobuf`] reads without its index, as `open_vector` decodes it from
/// the stream too. A file without an index and a bbox takes a download without it.
#[cfg(remote)]
pub(crate) fn read_remote(path: &str, bbox: (f64, f64, f64, f64)) -> Result<Option<Layer>> {
    use crate::formats::VectorDriver;
    let location = crate::vfs::Location::parse(path);
    let Some(remote) = location.remote() else { return Ok(None) };
    let name = location.file_name();
    if !is_remote(path) {
        return Ok(None);
    }
    crate::formats::check_driver_allowed("FlatGeobuf", path, crate::formats::Kind::Vector)?;
    let mut file = crate::http::RangeReader::open(&remote)?;
    let len = file.len();
    // A file without an index goes to the general route, which parses its header again, so this
    // parse's Z and M are declared only for an indexed file read here.
    let (prepared, dims) = with_declared_dims(|| PreparedIndex::open(&mut file, len));
    let prepared = prepared?;
    if prepared.info.index_size == 0 || covers_extent(prepared.info.extent, bbox) {
        return Ok(None);
    }
    dims.into_iter().for_each(|(z, m)| declare(z, m));
    let prefetcher = file.clone();
    let prefetch = |ranges: &[(u64, u64)]| -> Result<()> { Ok(prefetcher.prefetch(ranges)?) };
    let (_, layer) = read_impl(&mut file, len, Some(bbox), false, &prefetch, Some(&prepared))?;
    Ok(Some(crate::dataset::fix_layer(layer, &name, VectorDriver::FlatGeobuf)))
}

/// The most feature bytes [`remote_index_selects`] lets a read through the index hold in memory.
#[cfg(remote)]
const INDEX_READ_BYTES: u64 = 16 * 1024 * 1024;

#[cfg(all(remote, test))]
thread_local! {
    /// A lower limit for a test of the thread.
    pub(crate) static INDEX_READ_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Whether reading the features of the remote FlatGeobuf file at `path` that intersect `bbox`
/// through its spatial index ([`read_remote`]) is the right route for a conversion: the file has an
/// index, and the bounded index probe reads at most 4 MiB of index nodes (and at most
/// `MAX_PROBE_RUNS` disjoint runs) while finding at most 16 MiB of features (their sizes in the
/// file). Anything else is better streamed from a copy of the file, as an unfiltered conversion is.
/// A filter whose extent share times the file's data size exceeds twice the 16 MiB limit (32 MiB)
/// is not searched: the search would read a large part of the index for nothing. The search's
/// requests are served from the cache to the read that follows. A read that fails is not an answer:
/// `false`.
#[cfg(remote)]
pub(crate) fn remote_index_selects(path: &str, bbox: (f64, f64, f64, f64)) -> bool {
    #[cfg(test)]
    let limit = INDEX_READ_LIMIT.get().unwrap_or(INDEX_READ_BYTES);
    #[cfg(not(test))]
    let limit = INDEX_READ_BYTES;
    // Refused as the copy it replaces is, before a request: left to that read to report.
    if crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector)).is_err()
        || crate::formats::check_driver_allowed("FlatGeobuf", path, crate::formats::Kind::Vector).is_err()
    {
        return false;
    }
    let Ok(_scope) = crate::stac::AssetReadPolicy::enter_nested(path) else { return false };
    let Some(remote) = crate::vfs::Location::parse(path).remote() else { return false };
    let Ok(mut file) = crate::http::RangeReader::open(&remote) else { return false };
    let len = file.len();
    let Ok(prepared) = PreparedIndex::open(&mut file, len) else { return false };
    let info = &prepared.info;
    if info.index_size == 0 {
        return false;
    }
    let data = len.saturating_sub(info.header_size.saturating_add(info.index_size));
    if extent_share(info.extent, bbox) * data as f64 > 2.0 * limit as f64 {
        return false;
    }
    let prefetcher = file.clone();
    let prefetch = |ranges: &[(u64, u64)]| -> Result<()> { Ok(prefetcher.prefetch(ranges)?) };
    index_fits_within(&mut file, &prepared, len, data, super::corners_extent(bbox), limit, &prefetch).unwrap_or(false)
}

/// Bounded index-probe constants: read at most `PROBE_RUN_ITEMS` (160 KiB) per chunk, prefetch at
/// most `PROBE_PREFETCH_BATCH` chunks at a time, and stop traversing once either accumulated
/// feature bytes exceed `limit` or probed index bytes / disjoint runs exceed the traversal budget.
#[cfg(remote)]
const PROBE_RUN_ITEMS: u64 = 4096;
#[cfg(remote)]
const PROBE_PREFETCH_BATCH: usize = 8;
#[cfg(remote)]
const MAX_PROBE_RUNS: usize = 65_536;

fn merge_runs(runs: &mut Vec<(u64, u64)>) {
    runs.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (a, b) in runs.drain(..) {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    *runs = merged;
}

/// Returns whether the features whose bounding box intersects `(x0, y0, x1, y1)` total at most
/// `limit` bytes in the data section, while keeping probe memory and I/O bounded. Unlike
/// [`index_matches`], node runs are read in bounded chunks, disjoint runs are capped, and leaf
/// traversal stops as soon as the running feature-byte sum exceeds `limit` without retaining match
/// entries.
#[cfg(remote)]
fn index_fits_within<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    prepared: &PreparedIndex,
    file_len: u64,
    data_len: u64,
    (x0, y0, x1, y1): (f64, f64, f64, f64),
    limit: u64,
    prefetch: crate::sparse::Prefetch<'_>,
) -> Result<bool> {
    let (count, node_size) = (prepared.header.features_count, prepared.header.index_node_size);
    let index_start = prepared.info.header_size;
    let levels = level_bounds(count, node_size);
    let (_, leaf_end) = levels[0];
    let ns = node_size as u64;
    let max_probe_index_bytes = limit.clamp(256 * 1024, 4 * 1024 * 1024);
    let mut probed_index_bytes: u64 = 0;
    let mut feature_bytes: u64 = 0;
    let root = *levels.last().unwrap_or(&(0, 1));
    let mut current: Vec<(u64, u64)> = vec![root];
    for level in (0..levels.len()).rev() {
        if current.is_empty() {
            break;
        }
        let is_leaf = level == 0;
        let mut next: Vec<(u64, u64)> = Vec::new();
        // Split each run into bounded chunks and prefetch a small batch at a time.
        let mut run_idx = 0;
        let mut run_pos = current[0].0;
        let mut batch: Vec<(u64, u64, u64, u64)> = Vec::with_capacity(PROBE_PREFETCH_BATCH);
        let mut batch_ranges: Vec<(u64, u64)> = Vec::with_capacity(PROBE_PREFETCH_BATCH);
        while run_idx < current.len() {
            batch.clear();
            batch_ranges.clear();
            while run_idx < current.len() && batch.len() < PROBE_PREFETCH_BATCH {
                let (_, run_end) = current[run_idx];
                let chunk_end = (run_pos + PROBE_RUN_ITEMS).min(run_end);
                let read_end = if is_leaf { (chunk_end + 1).min(leaf_end) } else { chunk_end };
                let off = index_start + run_pos * NODE_ITEM_LEN;
                let len = (read_end - run_pos) * NODE_ITEM_LEN;
                if probed_index_bytes.saturating_add(len) > max_probe_index_bytes {
                    if batch.is_empty() {
                        return Ok(false);
                    }
                    break;
                }
                probed_index_bytes = probed_index_bytes.saturating_add(len);
                batch.push((run_pos, chunk_end, off, len));
                batch_ranges.push((off, len));
                if chunk_end < run_end {
                    run_pos = chunk_end;
                } else {
                    run_idx += 1;
                    if run_idx < current.len() {
                        run_pos = current[run_idx].0;
                    }
                }
            }
            prefetch(&batch_ranges)?;
            for &(a, b, off, len) in &batch {
                let bytes = read_exact_at(r, file_len, off, len)?;
                let item = |k: usize| -> (f64, f64, f64, f64, u64) {
                    let c = &bytes[k * 40..k * 40 + 40];
                    let f = |i: usize| f64::from_le_bytes(c[i * 8..i * 8 + 8].try_into().unwrap_or_default());
                    (f(0), f(1), f(2), f(3), u64::from_le_bytes(c[32..40].try_into().unwrap_or_default()))
                };
                for k in 0..(b - a) as usize {
                    let (nx0, ny0, nx1, ny1, offset) = item(k);
                    if nx0 > x1 || ny0 > y1 || nx1 < x0 || ny1 < y0 {
                        continue;
                    }
                    if is_leaf {
                        let end = ((k + 1) * 40 < bytes.len()).then(|| item(k + 1).4);
                        feature_bytes = feature_bytes.saturating_add(end.unwrap_or(data_len).saturating_sub(offset));
                        if feature_bytes > limit {
                            return Ok(false);
                        }
                    } else {
                        let child_level = levels[level - 1];
                        if offset < child_level.0 || offset >= child_level.1 {
                            return Err(bad("an index node points outside its level"));
                        }
                        let c_end = (offset + ns).min(child_level.1);
                        match next.last_mut() {
                            Some(last) if offset >= last.0 && offset <= last.1 => last.1 = last.1.max(c_end),
                            _ => next.push((offset, c_end)),
                        }
                        if next.len() > MAX_PROBE_RUNS {
                            merge_runs(&mut next);
                            if next.len() > MAX_PROBE_RUNS {
                                return Ok(false);
                            }
                        }
                    }
                }
            }
            if run_idx < current.len() && batch.len() < PROBE_PREFETCH_BATCH {
                // Stopped filling the batch because the next chunk exceeded `max_probe_index_bytes`.
                return Ok(false);
            }
        }
        if !is_leaf {
            merge_runs(&mut next);
            current = next;
            if current.is_empty() {
                break;
            }
        }
    }
    Ok(feature_bytes <= limit)
}

/// Whether `bbox` contains the whole extent a header gives, so that every feature's bounding box
/// intersects it and the file's index has nothing to select (GDAL skips the index then too). False
/// without an extent, with one that is not finite, and for a `bbox` with NaN corners.
fn covers_extent(extent: Option<[f64; 4]>, bbox: (f64, f64, f64, f64)) -> bool {
    let (x0, y0, x1, y1) = super::corners_extent(bbox);
    extent.is_some_and(|[ex0, ey0, ex1, ey1]| {
        [ex0, ey0, ex1, ey1].iter().all(|v| v.is_finite()) && ex0 <= ex1 && ey0 <= ey1 && x0 <= ex0 && y0 <= ey0 && x1 >= ex1 && y1 >= ey1
    })
}

/// Whether `bbox` contains the extent in the header of the remote FlatGeobuf file at `path`: a
/// read of its features in order (see [`crate::stream::remote_flatgeobuf`]) answers it, with no
/// index. The header is the first bytes of the file, from the cache for the read that follows.
/// Refused as the read is, before a request; a read that fails is not an answer: `false`.
#[cfg(remote)]
pub(crate) fn remote_covers(path: &str, bbox: (f64, f64, f64, f64)) -> bool {
    if crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector)).is_err()
        || crate::formats::check_driver_allowed("FlatGeobuf", path, crate::formats::Kind::Vector).is_err()
    {
        return false;
    }
    let Ok(_scope) = crate::stac::AssetReadPolicy::enter_nested(path) else { return false };
    let Some(remote) = crate::vfs::Location::parse(path).remote() else { return false };
    let Ok(mut file) = crate::http::RangeReader::open(&remote) else { return false };
    let len = file.len();
    // The header parsed here only decides the route: the read that follows declares the layer's Z and M.
    with_declared_dims(|| PreparedIndex::open(&mut file, len))
        .0
        .is_ok_and(|prepared| prepared.info.index_size > 0 && covers_extent(prepared.info.extent, bbox))
}

/// The share of a file's extent `bbox` covers, per axis (an axis the extent has no width on counts
/// whole when `bbox` reaches it): 1 without an extent.
#[cfg(remote)]
fn extent_share(extent: Option<[f64; 4]>, bbox: (f64, f64, f64, f64)) -> f64 {
    let (x0, y0, x1, y1) = super::corners_extent(bbox);
    let Some([ex0, ey0, ex1, ey1]) = extent else { return 1.0 };
    let axis = |lo: f64, hi: f64, elo: f64, ehi: f64| {
        if ehi > elo { (hi.min(ehi) - lo.max(elo)).max(0.0) / (ehi - elo) } else { f64::from(lo <= ehi && hi >= elo) }
    };
    axis(x0, x1, ex0, ex1) * axis(y0, y1, ey0, ey1)
}

/// A range of `len` bytes at `offset`, checked against the file's size before anything is
/// allocated.
fn read_exact_at<R: std::io::Read + std::io::Seek>(r: &mut R, file_len: u64, offset: u64, len: u64) -> Result<Vec<u8>> {
    use std::io::SeekFrom;
    // Lengths and offsets come from the file.
    if offset.checked_add(len).is_none_or(|end| end > file_len) {
        return Err(bad("truncated file"));
    }
    r.seek(SeekFrom::Start(offset))?;
    let mut b = vec![0u8; usize::try_from(len).map_err(|_| bad("a read too large for this platform"))?];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// The features whose bounding box intersects `(min_x, min_y, max_x, max_y)` (corners in order),
/// found with the packed R-tree index, by file offset: (fid, offset in the data section, end offset
/// or None for the file's end). Only the index nodes on the way are read, a level at a time.
fn index_matches<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    prepared: &PreparedIndex,
    file_len: u64,
    (x0, y0, x1, y1): (f64, f64, f64, f64),
    prefetch: crate::sparse::Prefetch<'_>,
) -> Result<Vec<(u64, u64, Option<u64>)>> {
    let (count, node_size) = (prepared.header.features_count, prepared.header.index_node_size);
    let index_start = prepared.info.header_size;
    let mut wanted: Vec<(u64, u64, Option<u64>)> = Vec::new();
    let levels = level_bounds(count, node_size);
    let (leaf_start, leaf_end) = levels[0];
    let ns = node_size as u64;
    // Nodes to visit at the current level: (first node, end), read a level at a time.
    let root = *levels.last().unwrap_or(&(0, 1));
    let mut current: Vec<(u64, u64)> = vec![root];
    for level in (0..levels.len()).rev() {
        let is_leaf = level == 0;
        // Leaves are read with the next item, whose offset ends the last feature found.
        let ranges: Vec<(u64, u64)> = current
            .iter()
            .map(|&(a, b)| {
                let b = if is_leaf { (b + 1).min(leaf_end) } else { b };
                (index_start + a * NODE_ITEM_LEN, (b - a) * NODE_ITEM_LEN)
            })
            .collect();
        prefetch(&ranges)?;
        let mut next = Vec::new();
        for (&(a, b), &(off, len)) in current.iter().zip(&ranges) {
            let bytes = read_exact_at(r, file_len, off, len)?;
            let item = |k: usize| -> (f64, f64, f64, f64, u64) {
                let c = &bytes[k * 40..k * 40 + 40];
                let f = |i: usize| f64::from_le_bytes(c[i * 8..i * 8 + 8].try_into().unwrap_or_default());
                (f(0), f(1), f(2), f(3), u64::from_le_bytes(c[32..40].try_into().unwrap_or_default()))
            };
            for k in 0..(b - a) as usize {
                let (nx0, ny0, nx1, ny1, offset) = item(k);
                if nx0 > x1 || ny0 > y1 || nx1 < x0 || ny1 < y0 {
                    continue;
                }
                if is_leaf {
                    let fid = a + k as u64 - leaf_start;
                    let end = ((k + 1) * 40 < bytes.len()).then(|| item(k + 1).4);
                    wanted.push((fid, offset, end));
                } else {
                    // `offset` is the index of the child node's first item.
                    let child_level = levels[level - 1];
                    if offset < child_level.0 || offset >= child_level.1 {
                        return Err(bad("an index node points outside its level"));
                    }
                    next.push((offset, (offset + ns).min(child_level.1)));
                }
            }
        }
        // Merge adjacent nodes into runs, to read them together.
        merge_runs(&mut next);
        current = next;
        if current.is_empty() {
            break;
        }
    }
    wanted.sort_unstable_by_key(|w| w.1);
    Ok(wanted)
}

fn read_impl<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    file_len: u64,
    bbox: Option<(f64, f64, f64, f64)>,
    header_only: bool,
    prefetch: crate::sparse::Prefetch<'_>,
    prepared: Option<&PreparedIndex>,
) -> Result<(FlatGeobufInfo, Layer)> {
    use std::io::{Read, SeekFrom};
    let bbox = bbox.map(super::corners_extent);
    let owned;
    let prepared = if let Some(prepared) = prepared {
        prepared
    } else {
        owned = PreparedIndex::open(r, file_len)?;
        &owned
    };
    let mut layer = prepared.layer.clone();
    let header = &prepared.header;
    let info = prepared.info.clone();
    let count = header.features_count;
    let data_start = info.header_size + header.index_size;
    let isize = header.index_size;
    if header_only {
        return Ok((info, layer));
    }

    // The features to read: (fid, offset in the data section, end offset or None for the file's
    // end).
    let wanted = match bbox {
        Some(bbox) if isize > 0 && !covers_extent(header.extent, bbox) => index_matches(r, prepared, file_len, bbox, prefetch)?,
        _ => {
            // Every feature, in order, read through a buffer rather than the data section whole,
            // and decoded in parallel a chunk of about 8 MiB at a time. Without an index, or with a
            // bbox that contains the file's extent, a bbox keeps the features whose bounding box
            // intersects it, as the index would find them.
            prefetch(&[(data_start, file_len - data_start)])?;
            r.seek(SeekFrom::Start(data_start))?;
            let mut data = std::io::BufReader::with_capacity(1 << 20, &mut *r);
            let (mut pos, mut fid) = (data_start, 0u64);
            let (mut chunk, mut starts) = (Vec::new(), Vec::new());
            while pos < file_len {
                chunk.clear();
                starts.clear();
                while pos < file_len && chunk.len() < 8 << 20 {
                    let mut prefix = [0u8; 4];
                    if file_len - pos < 4 {
                        return Err(bad("truncated feature size"));
                    }
                    data.read_exact(&mut prefix)?;
                    // The length is checked against the file's size before anything is allocated.
                    let len = u64::from(u32::from_le_bytes(prefix));
                    if len > file_len - pos - 4 {
                        return Err(bad("truncated feature"));
                    }
                    starts.push(chunk.len());
                    chunk.extend_from_slice(&prefix);
                    let at = chunk.len();
                    let end = usize::try_from(len).ok().and_then(|n| at.checked_add(n));
                    chunk.resize(end.ok_or_else(|| bad("a feature too large for this platform"))?, 0);
                    data.read_exact(&mut chunk[at..])?;
                    pos += 4 + len;
                }
                let first = fid;
                let decoded = crate::par::map_range(starts.len(), |k| {
                    let end = starts.get(k + 1).copied().unwrap_or(chunk.len());
                    let feature = decode_feature(&chunk[starts[k]..end], header, first + k as u64)?;
                    Ok::<_, Error>(bbox.is_none_or(|rect| intersects(&feature, rect)).then_some(feature))
                });
                fid += starts.len() as u64;
                for feature in decoded {
                    layer.features.extend(feature?);
                }
            }
            check_count(fid, count)?;
            return Ok((info, layer));
        }
    };
    let ranges: Vec<(u64, u64)> = wanted
        .iter()
        .map(|&(_, off, end)| {
            let at = data_start.saturating_add(off);
            (at, end.map_or(file_len.saturating_sub(at), |e| e.saturating_sub(off)))
        })
        .collect();
    prefetch(&ranges)?;
    let mut read_at = |offset: u64, len: u64| read_exact_at(r, file_len, offset, len);
    // Features next to each other in the file, as a bbox's features mostly are, are read together
    // in runs of at most `RUN_BYTES`, then decoded in parallel. A feature is the bytes its size
    // prefix gives; one that does not fit in its run (or a range too long for one) is read alone.
    const RUN_BYTES: u64 = 8 << 20;
    let mut i = 0;
    while i < wanted.len() {
        let start = ranges[i].0;
        let (mut end, mut j) = (start, i);
        while j < wanted.len() && ranges[j].0 == end && ranges[j].1 <= RUN_BYTES - (end - start) {
            end = end.saturating_add(ranges[j].1);
            j += 1;
        }
        let j = j.max(i + 1);
        let run = if end > start { read_at(start, end - start)? } else { Vec::new() };
        let mut features = Vec::with_capacity(j - i);
        for &(off, _) in &ranges[i..j] {
            let at = (off - start) as usize;
            let in_run = run
                .get(at..)
                .and_then(|b| b.get(..4))
                .and_then(|p| (u32::from_le_bytes([p[0], p[1], p[2], p[3]]) as usize).checked_add(4 + at))
                .and_then(|feature_end| run.get(at..feature_end));
            features.push(match in_run {
                Some(bytes) => std::borrow::Cow::Borrowed(bytes),
                None => {
                    let size = read_at(off, 4)?;
                    let len = u32::from_le_bytes([size[0], size[1], size[2], size[3]]) as u64;
                    std::borrow::Cow::Owned(read_at(off, 4 + len)?)
                }
            });
        }
        let decoded = crate::par::map_range(features.len(), |k| decode_feature(&features[k], header, wanted[i + k].0));
        for feature in decoded {
            layer.push(feature?);
        }
        i = j;
    }
    Ok((info, layer))
}

/// Whether a feature's bounding box intersects `(min_x, min_y, max_x, max_y)`; a feature without
/// a geometry does not.
pub(crate) fn intersects(feature: &Feature, (x0, y0, x1, y1): (f64, f64, f64, f64)) -> bool {
    feature.geometry.as_ref().and_then(|g| g.bbox()).is_some_and(|b| b.max_x >= x0 && b.min_x <= x1 && b.max_y >= y0 && b.min_y <= y1)
}

fn from_fgb_type(t: FgbType) -> Option<GeometryType> {
    Some(match t {
        FgbType::Point => GeometryType::Point,
        FgbType::LineString => GeometryType::LineString,
        FgbType::Polygon => GeometryType::Polygon,
        FgbType::MultiPoint => GeometryType::MultiPoint,
        FgbType::MultiLineString => GeometryType::MultiLineString,
        FgbType::MultiPolygon => GeometryType::MultiPolygon,
        FgbType::GeometryCollection => GeometryType::GeometryCollection,
        _ => return None,
    })
}

fn field_type(t: ColumnType) -> FieldType {
    match t {
        ColumnType::Bool => FieldType::Boolean,
        ColumnType::Float | ColumnType::Double => FieldType::Float,
        ColumnType::String => FieldType::Text,
        ColumnType::Json => FieldType::Json,
        ColumnType::DateTime => FieldType::DateTime,
        ColumnType::Binary => FieldType::Blob,
        _ => FieldType::Integer,
    }
}

fn read_properties(mut b: &[u8], columns: &[ColumnType], out: &mut [FieldValue], strict: bool) -> std::result::Result<(), String> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> std::result::Result<&'a [u8], String> {
        if b.len() < n {
            return Err("truncated properties".into());
        }
        let (head, tail) = b.split_at(n);
        *b = tail;
        Ok(head)
    }
    fn arr<const N: usize>(b: &mut &[u8]) -> std::result::Result<[u8; N], String> {
        Ok(take(b, N)?.try_into().unwrap_or([0; N]))
    }
    let text = |bytes: &[u8]| -> std::result::Result<String, String> {
        if strict {
            std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| "invalid UTF-8 property".into())
        } else {
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
    };
    while !b.is_empty() {
        let i = u16::from_le_bytes(arr(&mut b)?) as usize;
        if strict && out.get(i).is_some_and(|v| !v.is_null()) {
            return Err(format!("column {i} occurs more than once"));
        }
        let col = columns.get(i).ok_or_else(|| format!("column {i} out of range"))?;
        let v = match *col {
            ColumnType::Byte => FieldValue::Integer(i8::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::UByte => FieldValue::Integer(u8::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::Bool => {
                let v = u8::from_le_bytes(arr(&mut b)?);
                if strict && v > 1 {
                    return Err(format!("invalid Boolean value {v} in column {i}"));
                }
                FieldValue::Boolean(v != 0)
            }
            ColumnType::Short => FieldValue::Integer(i16::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::UShort => FieldValue::Integer(u16::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::Int => FieldValue::Integer(i32::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::UInt => FieldValue::Integer(u32::from_le_bytes(arr(&mut b)?) as i64),
            ColumnType::Long => FieldValue::Integer(i64::from_le_bytes(arr(&mut b)?)),
            ColumnType::ULong => {
                let v = u64::from_le_bytes(arr(&mut b)?);
                let v = if strict { i64::try_from(v).map_err(|_| format!("UInt64 in column {i} exceeds i64::MAX"))? } else { v as i64 };
                FieldValue::Integer(v)
            }
            ColumnType::Float => {
                let v = f32::from_le_bytes(arr(&mut b)?);
                if strict && v.is_nan() {
                    return Err(format!("Float32 NaN payload in column {i} cannot be preserved"));
                }
                FieldValue::Float(f64::from(v))
            }
            ColumnType::Double => FieldValue::Float(f64::from_le_bytes(arr(&mut b)?)),
            t => {
                let n = u32::from_le_bytes(arr(&mut b)?) as usize;
                let bytes = take(&mut b, n)?;
                match t {
                    ColumnType::Binary => FieldValue::Blob(bytes.to_vec()),
                    ColumnType::DateTime => FieldValue::DateTime(text(bytes)?),
                    _ => FieldValue::Text(text(bytes)?),
                }
            }
        };
        if let Some(slot) = out.get_mut(i) {
            *slot = v;
        }
    }
    Ok(())
}

fn coords(g: &FgbGeometry, has_z: bool, has_m: bool) -> Vec<Coord> {
    let Some(xy) = g.xy() else { return Vec::new() };
    let z = if has_z { g.z() } else { None };
    let m = if has_m { g.m() } else { None };
    (0..xy.len() / 2).map(|i| Coord { x: xy.get(2 * i), y: xy.get(2 * i + 1), z: z.map(|z| z.get(i)), m: m.map(|m| m.get(i)) }).collect()
}

/// Splits coordinates at the `ends` offsets (one part when there are none).
fn split(cs: Vec<Coord>, ends: Option<Vector<u32>>) -> Vec<Vec<Coord>> {
    match ends {
        Some(ends) if ends.len() > 1 => {
            let mut parts = Vec::with_capacity(ends.len());
            let mut start = 0;
            for e in ends.iter() {
                let e = (e as usize).min(cs.len());
                parts.push(cs[start..e].to_vec());
                start = e;
            }
            parts
        }
        _ => vec![cs],
    }
}

/// A ring without its closing coordinate (with it, as stored, when `exact`).
fn ring(cs: Vec<Coord>, exact: bool) -> Ring {
    if exact { Ring::new(cs) } else { crate::vector::open_ring(cs) }
}

fn polygon_rings(g: &FgbGeometry, has_z: bool, has_m: bool, exact: bool) -> Option<(Ring, Vec<Ring>)> {
    let mut rings = split(coords(g, has_z, has_m), g.ends()).into_iter().map(|cs| ring(cs, exact));
    let exterior = rings.next()?;
    Some((exterior, rings.collect()))
}

fn to_geometry(g: &FgbGeometry, header_type: FgbType, has_z: bool, has_m: bool, mode: Decode) -> Option<Geometry> {
    let exact = !matches!(mode, Decode::Display);
    let strict = matches!(mode, Decode::Cursor(_));
    let t = if header_type == FgbType::Unknown { g.type_() } else { header_type };
    Some(match t {
        FgbType::Point => Geometry::Point(coords(g, has_z, has_m).into_iter().next()?),
        FgbType::MultiPoint => Geometry::MultiPoint(coords(g, has_z, has_m)),
        FgbType::LineString => Geometry::LineString(coords(g, has_z, has_m)),
        FgbType::MultiLineString => {
            let coords = coords(g, has_z, has_m);
            let lines = if strict && coords.is_empty() && g.ends().is_none_or(|ends| ends.is_empty()) {
                Vec::new()
            } else {
                split(coords, g.ends())
            };
            Geometry::MultiLineString(lines)
        }
        FgbType::Polygon => {
            let (exterior, interiors) = polygon_rings(g, has_z, has_m, exact)?;
            Geometry::Polygon { exterior, interiors }
        }
        FgbType::MultiPolygon => match g.parts() {
            Some(parts) => Geometry::MultiPolygon(collect_parts(
                parts.len(),
                parts.iter().filter_map(|p| polygon_rings(&p, has_z, has_m, exact)),
                strict,
            )),
            None if strict && g.xy().is_none_or(|xy| xy.is_empty()) && g.ends().is_none_or(|e| e.is_empty()) => {
                Geometry::MultiPolygon(Vec::new())
            }
            // A multipolygon of one polygon may be stored without parts.
            None => Geometry::MultiPolygon(polygon_rings(g, has_z, has_m, exact).into_iter().collect()),
        },
        FgbType::GeometryCollection => Geometry::GeometryCollection(
            g.parts()
                .map(|ps| collect_parts(ps.len(), ps.iter().filter_map(|p| to_geometry(&p, p.type_(), has_z, has_m, mode)), strict))
                .unwrap_or_default(),
        ),
        _ => return None,
    })
}

fn collect_parts<T>(len: usize, parts: impl Iterator<Item = T>, strict: bool) -> Vec<T> {
    if strict {
        let mut out = Vec::with_capacity(len);
        out.extend(parts);
        out
    } else {
        parts.collect()
    }
}

/// Writes a layer as FlatGeobuf, with a spatial index when every feature has a geometry, unless
/// `options` leave it out.
pub fn write(layer: &Layer, path: &str, options: &FlatGeobufOptions) -> Result<()> {
    std::fs::write(path, to_bytes(layer, options)?)?;
    Ok(())
}

/// Encodes a layer as a FlatGeobuf file, with the layer creation options of `options`.
pub fn to_bytes(layer: &Layer, options: &FlatGeobufOptions) -> Result<Vec<u8>> {
    encode_layer(layer, None, options)
}

/// Encodes layer metadata in the FlatGeobuf header (GTI indexes).
pub(crate) fn to_bytes_with_metadata(layer: &Layer, metadata: Option<&str>) -> Result<Vec<u8>> {
    encode_layer(layer, metadata, &FlatGeobufOptions::default())
}

fn encode_layer(layer: &Layer, metadata: Option<&str>, options: &FlatGeobufOptions) -> Result<Vec<u8>> {
    let profile = LayerProfile::of(layer);
    let enc = FgbEncoder::new(layer, &profile);
    let encoded = enc.encode(&layer.features, 0);
    let (features, mut nodes): (Vec<Vec<u8>>, Vec<NodeItem>) = encoded.into_iter().unzip();
    let index = options.spatial_index && !profile.geometry.missing_bbox && !features.is_empty();
    let extent = calc_extent(&nodes);
    let mut out = Vec::with_capacity(features.iter().map(Vec::len).sum::<usize>() + 4096);
    out.extend_from_slice(&enc.header_with_metadata(layer, features.len() as u64, &extent, index, metadata, options));
    if index {
        let (tree, order) = sorted_index(&mut nodes, &extent, |i| features[i].len() as u64)?;
        tree.stream_write(&mut out)?;
        for i in order {
            out.extend_from_slice(&features[i as usize]);
        }
    } else {
        for f in &features {
            out.extend_from_slice(f);
        }
    }
    Ok(out)
}

/// Serialized size of the output tree, using saturating arithmetic for admission.
///
/// Equals [`index_size`] with [`NODE_SIZE`], which the reader derives from [`level_bounds`].
/// This copy avoids that function's allocation, since admission calls it for every feature.
/// `output_index_bytes_matches_the_reader_layout` keeps the two in agreement.
pub(crate) fn output_index_bytes(mut count: u64) -> u64 {
    if count == 0 {
        return 0;
    }
    let mut nodes = count;
    loop {
        count = count.div_ceil(u64::from(NODE_SIZE));
        nodes = nodes.saturating_add(count);
        if count == 1 {
            return nodes.saturating_mul(NODE_ITEM_LEN);
        }
    }
}

/// Sorts index nodes (whose `offset` holds the feature number) along the Hilbert curve and
/// builds the packed R-tree over them, with the byte offsets of the features in that order
/// (`len` gives the size of feature `i`). Returns the tree and the feature numbers in order; the
/// nodes are left holding the byte offsets.
pub(crate) fn sorted_index(nodes: &mut [NodeItem], extent: &NodeItem, len: impl Fn(usize) -> u64) -> Result<(PackedRTree, Vec<u64>)> {
    hilbert_sort(nodes, extent);
    let order: Vec<u64> = nodes.iter().map(|n| n.offset).collect();
    let mut offset = 0u64;
    for n in nodes.iter_mut() {
        let size = len(n.offset as usize);
        n.offset = offset;
        offset += size;
    }
    let tree = PackedRTree::build(nodes, extent, NODE_SIZE).map_err(|e| Error::InvalidData(format!("FlatGeobuf index: {e}")))?;
    Ok((tree, order))
}

/// Encodes the features of a layer, chunk by chunk, with the types its profile decides.
pub(crate) struct FgbEncoder {
    geom_type: FgbType,
    has_z: bool,
    has_m: bool,
    col_types: Vec<ColumnType>,
}

impl FgbEncoder {
    /// An encoder for the features of `layer` (its fields; its features are not read), whose
    /// features `profile` describes. FlatGeobuf carries a single layer-wide `has_z` / `has_m`
    /// flag in its header, so in an inferred mixed-dimension layer coordinates without Z or M are
    /// zero-filled (`0.0`) when any feature carries that dimension (unlike the declared-schema
    /// writer, which enforces per-coordinate dimension presence).
    pub(crate) fn new(layer: &Layer, profile: &LayerProfile) -> Self {
        let fields = layer.schema.fields();
        Self {
            geom_type: layer_type(layer, profile),
            has_z: profile.geometry.has_z,
            has_m: profile.geometry.has_m,
            col_types: fields.iter().enumerate().map(|(i, f)| column_type(profile, i, f)).collect(),
        }
    }

    /// Whether `other` encodes features as this encoder does (same geometry type, Z, M and column
    /// types).
    pub(crate) fn same_encoding(&self, other: &FgbEncoder) -> bool {
        (self.geom_type, self.has_z, self.has_m, &self.col_types) == (other.geom_type, other.has_z, other.has_m, &other.col_types)
    }

    /// What [`decode_feature`] needs to decode the features this encoder encodes.
    pub(crate) fn decoder(&self) -> FgbHeader {
        FgbHeader {
            geometry_type: self.geom_type,
            has_z: self.has_z,
            has_m: self.has_m,
            columns: self.col_types.clone(),
            features_count: 0,
            index_node_size: 0,
            extent: None,
            index_size: 0,
        }
    }

    /// Each feature as a size-prefixed flatbuffer, with its index node (bounds, and the
    /// feature's number from `first` in `offset`), encoded in parallel.
    pub(crate) fn encode(&self, features: &[Feature], first: u64) -> Vec<(Vec<u8>, NodeItem)> {
        let (geom_type, has_z, has_m, col_types) = (self.geom_type, self.has_z, self.has_m, &self.col_types);
        let coord_bytes = 16 + usize::from(has_z) * 8 + usize::from(has_m) * 8;
        crate::par::map_range(features.len(), |i| {
            let f = &features[i];
            // Sized for the coordinates, so that the buffer is not regrown as it fills.
            let coords = f.geometry.as_ref().map_or(0, crate::vector::coord_count);
            let mut fbb = FlatBufferBuilder::with_capacity(1024 + coords * coord_bytes + f.attributes.len() * 16);
            let mut node = NodeItem::create(first + i as u64);
            if let Some(b) = f.geometry.as_ref().and_then(|g| g.bbox()) {
                node.min_x = b.min_x;
                node.min_y = b.min_y;
                node.max_x = b.max_x;
                node.max_y = b.max_y;
            }
            let geometry = f.geometry.as_ref().map(|g| build_geometry(&mut fbb, g, geom_type == FgbType::Unknown, (has_z, has_m)));
            let mut props = Vec::new();
            for (ci, (v, t)) in f.attributes.iter().zip(col_types).enumerate() {
                write_property(&mut props, ci as u16, v, *t);
            }
            let properties = (!props.is_empty()).then(|| fbb.create_vector(&props));
            let feature = FgbFeature::create(&mut fbb, &FeatureArgs { geometry, properties, columns: None });
            fbb.finish_size_prefixed(feature, None);
            (fbb.finished_data().to_vec(), node)
        })
    }

    /// The magic bytes and header of a file of `count` features within `extent`, with the title
    /// and description of `options`.
    pub(crate) fn header(&self, layer: &Layer, count: u64, extent: &NodeItem, index: bool, options: &FlatGeobufOptions) -> Vec<u8> {
        self.header_with_metadata(layer, count, extent, index, None, options)
    }

    fn header_with_metadata(
        &self,
        layer: &Layer,
        count: u64,
        extent: &NodeItem,
        index: bool,
        metadata: Option<&str>,
        options: &FlatGeobufOptions,
    ) -> Vec<u8> {
        let fields = layer.schema.fields();
        let mut fbb = FlatBufferBuilder::new();
        let name = fbb.create_string(&layer.name);
        let columns: Vec<WIPOffset<Column>> = fields
            .iter()
            .zip(&self.col_types)
            .map(|(f, t)| {
                let name = fbb.create_string(&f.name);
                let width = if f.field_type == FieldType::Text { f.width as i32 } else { 0 };
                Column::create(&mut fbb, &ColumnArgs { name: Some(name), type_: *t, width, nullable: true, ..Default::default() })
            })
            .collect();
        let columns: Option<WIPOffset<Vector<ForwardsUOffset<Column>>>> = (!columns.is_empty()).then(|| fbb.create_vector(&columns));
        let srs = SpatialRef::from_layer(layer);
        let code = super::trusted_epsg(layer);
        let crs = (!srs.is_unknown()).then(|| {
            let wkt = super::output_wkt(layer).map(|w| fbb.create_string(&w));
            let org = code.map(|_| fbb.create_string("EPSG"));
            Crs::create(&mut fbb, &CrsArgs { org, code: code.unwrap_or(0) as i32, wkt, ..Default::default() })
        });
        let envelope = extent.min_x.is_finite().then(|| fbb.create_vector(&[extent.min_x, extent.min_y, extent.max_x, extent.max_y]));
        let metadata = metadata.map(|text| fbb.create_string(text));
        let title = options.title.as_deref().map(|text| fbb.create_string(text));
        let description = options.description.as_deref().map(|text| fbb.create_string(text));
        let header = Header::create(
            &mut fbb,
            &HeaderArgs {
                name: Some(name),
                title,
                description,
                envelope,
                geometry_type: self.geom_type,
                has_z: self.has_z,
                has_m: self.has_m,
                columns,
                features_count: count,
                index_node_size: if index { NODE_SIZE } else { 0 },
                crs,
                metadata,
                ..Default::default()
            },
        );
        fbb.finish_size_prefixed(header, None);
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(fbb.finished_data());
        out
    }
}

/// The geometry type to declare: the type every feature has, as GDAL declares it, and `Unknown`
/// (each geometry carrying its own type) otherwise. Without geometries, the declared type.
fn layer_type(layer: &Layer, profile: &LayerProfile) -> FgbType {
    let t = match profile.uniform_type() {
        Some(t) => Some(t),
        None if profile.no_geometry() => layer.geom_type,
        None => None,
    };
    geometry_type(t)
}

fn geometry_type(kind: Option<GeometryType>) -> FgbType {
    match kind.map(GeometryType::to_linear) {
        Some(GeometryType::Point) => FgbType::Point,
        Some(GeometryType::LineString) => FgbType::LineString,
        Some(GeometryType::Polygon) => FgbType::Polygon,
        Some(GeometryType::MultiPoint) => FgbType::MultiPoint,
        Some(GeometryType::MultiLineString) => FgbType::MultiLineString,
        Some(GeometryType::MultiPolygon) => FgbType::MultiPolygon,
        Some(GeometryType::GeometryCollection) => FgbType::GeometryCollection,
        _ => FgbType::Unknown,
    }
}

fn column_type(profile: &LayerProfile, i: usize, f: &FieldDef) -> ColumnType {
    match f.field_type {
        FieldType::Integer => {
            // Integer fields at least 10 wide are 64-bit (GDAL's Integer64), whatever their values.
            if f.width < 10 && profile.fields.get(i).is_none_or(|p| p.no_int_beyond_int32) { ColumnType::Int } else { ColumnType::Long }
        }
        FieldType::Float => ColumnType::Double,
        FieldType::Boolean => ColumnType::Bool,
        FieldType::Blob => ColumnType::Binary,
        FieldType::Date | FieldType::DateTime => ColumnType::DateTime,
        FieldType::Json => ColumnType::Json,
        FieldType::Text => ColumnType::String,
    }
}

fn write_property(out: &mut Vec<u8>, i: u16, v: &FieldValue, t: ColumnType) {
    let mut put = |bytes: &[u8]| {
        out.extend_from_slice(&i.to_le_bytes());
        out.extend_from_slice(bytes);
    };
    let text = |s: &str| [&(s.len() as u32).to_le_bytes()[..], s.as_bytes()].concat();
    match (t, v) {
        (_, FieldValue::Null) => {}
        (ColumnType::Int, v) => put(&(v.as_i64().unwrap_or_default() as i32).to_le_bytes()),
        (ColumnType::Long, v) => put(&v.as_i64().unwrap_or_default().to_le_bytes()),
        (ColumnType::Double, v) => {
            if let Some(x) = v.as_f64() {
                put(&x.to_le_bytes());
            }
        }
        (ColumnType::Bool, v) => put(&[v.as_bool().unwrap_or_default() as u8]),
        (ColumnType::Binary, FieldValue::Blob(b)) => put(&[&(b.len() as u32).to_le_bytes()[..], b].concat()),
        (_, FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s)) => put(&text(s)),
        (_, FieldValue::Integer(x)) => put(&text(&x.to_string())),
        (_, FieldValue::Float(x)) => put(&text(&x.to_string())),
        (_, FieldValue::Boolean(x)) => put(&text(&x.to_string())),
        (_, FieldValue::Blob(_)) => {}
    }
}

fn fgb_type(g: &Geometry) -> FgbType {
    geometry_type(Some(g.geom_type()))
}

/// Builds a geometry table. `typed` stores the type in the geometry (layers of mixed types and
/// collection parts).
fn build_geometry<'a>(fbb: &mut FlatBufferBuilder<'a>, g: &Geometry, typed: bool, dims: (bool, bool)) -> WIPOffset<FgbGeometry<'a>> {
    if g.is_curved() {
        return build_geometry(fbb, &g.to_linear(), typed, dims);
    }
    let mut coords = GeometryBuffer::default();
    let mut parts = Vec::new();
    match g {
        Geometry::Point(c) => coords.push(std::slice::from_ref(c), false, dims),
        Geometry::LineString(cs) | Geometry::MultiPoint(cs) => coords.push(cs, false, dims),
        Geometry::MultiLineString(ls) => {
            for line in ls {
                coords.push(line, false, dims);
                coords.end();
            }
        }
        Geometry::Polygon { exterior, interiors } => coords.push_polygon(exterior, interiors, dims),
        Geometry::MultiPolygon(ps) => {
            for (exterior, interiors) in ps {
                let mut polygon = GeometryBuffer::default();
                polygon.push_polygon(exterior, interiors, dims);
                parts.push(polygon.build(fbb, FgbType::Unknown, &[]));
            }
        }
        Geometry::GeometryCollection(gs) => {
            for part in gs {
                parts.push(build_geometry(fbb, part, true, dims));
            }
        }
        Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => unreachable!("linearized above"),
    }
    coords.build(fbb, if typed { fgb_type(g) } else { FgbType::Unknown }, &parts)
}

#[derive(Default)]
struct GeometryBuffer {
    xy: Vec<f64>,
    z: Vec<f64>,
    m: Vec<f64>,
    ends: Vec<u32>,
}

impl GeometryBuffer {
    fn push(&mut self, coords: &[Coord], close: bool, (has_z, has_m): (bool, bool)) {
        let closing = (close && needs_closing(coords)).then(|| &coords[0]);
        for c in coords.iter().chain(closing) {
            self.xy.extend_from_slice(&[c.x, c.y]);
            if has_z {
                self.z.push(c.z.unwrap_or(0.0));
            }
            if has_m {
                self.m.push(c.m.unwrap_or(0.0));
            }
        }
    }

    fn end(&mut self) {
        self.ends.push((self.xy.len() / 2) as u32);
    }

    fn push_polygon(&mut self, exterior: &Ring, interiors: &[Ring], dims: (bool, bool)) {
        for ring in std::iter::once(exterior).chain(interiors) {
            self.push(&ring.0, true, dims);
            self.end();
        }
    }

    fn build<'a>(
        &self,
        fbb: &mut FlatBufferBuilder<'a>,
        type_: FgbType,
        parts: &[WIPOffset<FgbGeometry<'a>>],
    ) -> WIPOffset<FgbGeometry<'a>> {
        let args = GeometryArgs {
            ends: (self.ends.len() > 1).then(|| fbb.create_vector(&self.ends)),
            xy: (!self.xy.is_empty()).then(|| fbb.create_vector(&self.xy)),
            z: (!self.z.is_empty()).then(|| fbb.create_vector(&self.z)),
            m: (!self.m.is_empty()).then(|| fbb.create_vector(&self.m)),
            parts: (!parts.is_empty()).then(|| fbb.create_vector(parts)),
            type_,
            ..Default::default()
        };
        FgbGeometry::create(fbb, &args)
    }
}

fn needs_closing(coords: &[Coord]) -> bool {
    crate::vector::ring_needs_closing(coords)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_index_bytes_matches_the_reader_layout() {
        let counts = (0..=600).chain([4095, 4096, 4097, 65_535, 65_536, 65_537, 1_000_003]);
        for count in counts {
            assert_eq!(output_index_bytes(count), index_size(count, NODE_SIZE), "{count} features");
        }
    }

    #[test]
    fn stored_crs_keeps_declared_authority_and_definition_forms() {
        for code in [4326, 999999] {
            for text in [None, Some("not a CRS"), Some("PROJCS[\"x\"]")] {
                let mut builder = FlatBufferBuilder::new();
                let org = Some(builder.create_string("EPSG"));
                let wkt = text.map(|text| builder.create_string(text));
                let crs = Some(Crs::create(&mut builder, &CrsArgs { org, code, wkt, ..Default::default() }));
                let header = Header::create(&mut builder, &HeaderArgs { crs, index_node_size: 0, ..Default::default() });
                builder.finish_size_prefixed(header, None);
                let mut bytes = MAGIC.to_vec();
                bytes.extend_from_slice(builder.finished_data());
                crate::warnings::take();
                let (layer, _) = parse_header(&bytes).unwrap();
                assert_eq!(layer.crs_epsg(), Some(code as u32));
                assert_eq!(layer.crs_wkt(), text.filter(|text| *text != "not a CRS"));
                assert!(crate::warnings::take().is_empty());
            }
        }
    }

    #[test]
    fn a_local_file_reads_as_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        // Too short for a header, whatever the size says: the bytes are read, and refused as bytes.
        let short = dir.path().join("short.fgb");
        for bytes in [&[][..], &[5; 5], &MAGIC, &[5; 12]] {
            std::fs::write(&short, bytes).unwrap();
            assert_eq!(read(short.to_str().unwrap()).unwrap_err().to_string(), parse(bytes).unwrap_err().to_string());
        }
        // 70,000 features take more than one of the pieces a file is decoded in.
        for count in [0, 1, 3, 70_000] {
            let mut layer = Layer::new("points");
            layer.geom_type = Some(GeometryType::Point);
            layer.add_field(FieldDef::new("text", FieldType::Text));
            for i in 0..count {
                let geometry = (i % 7 != 1).then(|| Geometry::Point(Coord::xy(f64::from(i), f64::from(i % 90))));
                let text = if i % 5 == 2 { FieldValue::Null } else { FieldValue::Text("x".repeat(100)) };
                layer.push(Feature { fid: 0, geometry, attributes: vec![text] });
            }
            for index in [true, false] {
                let bytes = to_bytes(&layer, &FlatGeobufOptions { spatial_index: index, ..Default::default() }).unwrap();
                let path = dir.path().join("points.fgb");
                let path = path.to_str().unwrap();
                std::fs::write(path, &bytes).unwrap();
                let expected = format!("{:?}", parse(&bytes).unwrap());
                assert!(format!("{:?}", read(path).unwrap()) == expected, "{count} features, index {index}");
                #[cfg(unix)]
                {
                    let pipe = dir.path().join("pipe.fgb");
                    let _ = std::fs::remove_file(&pipe);
                    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
                    let writer = std::thread::spawn({
                        let pipe = pipe.clone();
                        move || std::fs::write(pipe, bytes).unwrap()
                    });
                    assert!(format!("{:?}", read(pipe.to_str().unwrap()).unwrap()) == expected, "a pipe of {count} features");
                    writer.join().unwrap();
                }
            }
        }
    }

    /// Tests decoder admission directly, without the convenience API's optional GDAL fallback.
    fn accepts(bytes: &[u8]) -> bool {
        parse(bytes).is_ok()
    }

    /// A point file with independently declared dimensions and optional ordinate vectors.
    fn dimension_fixture(has_z: bool, has_m: bool, z: Option<&[f64]>, m: Option<&[f64]>) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let h = Header::create(
            &mut b,
            &HeaderArgs { features_count: 1, index_node_size: 0, has_z, has_m, geometry_type: FgbType::Point, ..Default::default() },
        );
        b.finish_size_prefixed(h, None);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(b.finished_data());
        let mut b = FlatBufferBuilder::new();
        let xy = b.create_vector(&[1.0, 2.0]);
        let z = z.map(|z| b.create_vector(z));
        let m = m.map(|m| b.create_vector(m));
        let g = FgbGeometry::create(&mut b, &GeometryArgs { xy: Some(xy), z, m, ..Default::default() });
        let f = FgbFeature::create(&mut b, &FeatureArgs { geometry: Some(g), ..Default::default() });
        b.finish_size_prefixed(f, None);
        bytes.extend_from_slice(b.finished_data());
        bytes
    }

    /// GDAL 3.13.3 ignores undeclared/extra ordinates and refuses missing/short declared ones.
    #[test]
    fn undeclared_z_is_ignored_and_declared_z_required() {
        // The reference TypeScript writer stores z without setting `has_z`; GDAL reads it as 2D.
        for z in [Some(&[5.0][..]), Some(&[][..])] {
            let bytes = dimension_fixture(false, false, z, Some(&[]));
            assert!(accepts(&bytes));
            assert_eq!(parse(&bytes).unwrap().features[0].geometry.as_ref().unwrap().all_coords()[0].z, None);
        }
        assert_eq!(
            parse(&dimension_fixture(true, false, Some(&[5.0]), None)).unwrap().features[0].geometry.as_ref().unwrap().all_coords()[0].z,
            Some(5.0)
        );
        assert!(!accepts(&dimension_fixture(true, false, None, None)));
        assert!(!accepts(&dimension_fixture(true, false, Some(&[]), None)));
        assert!(!accepts(&dimension_fixture(false, true, None, None)));
        assert!(!accepts(&dimension_fixture(false, true, None, Some(&[]))));
        let extra = parse(&dimension_fixture(true, false, Some(&[5.0, 6.0]), None)).unwrap();
        assert_eq!(extra.features[0].geometry.as_ref().unwrap().all_coords()[0].z, Some(5.0));
    }

    /// A point file with the declared dimensions and no features, so no geometry shows them.
    fn empty_dimension_fixture(has_z: bool, has_m: bool) -> Vec<u8> {
        empty_typed_dimension_fixture(FgbType::Point, has_z, has_m)
    }

    /// An empty layer of `geometry_type` with no CRS, declaring Z and M as given.
    fn empty_typed_dimension_fixture(geometry_type: FgbType, has_z: bool, has_m: bool) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let h = Header::create(
            &mut b,
            &HeaderArgs { features_count: 0, index_node_size: 0, has_z, has_m, geometry_type, ..Default::default() },
        );
        b.finish_size_prefixed(h, None);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(b.finished_data());
        bytes
    }

    /// The geometry type `export_schema_bytes` reports for the one geometry field of a file.
    fn exported_geometry_type(bytes: &[u8]) -> String {
        let schema = crate::ops::vector_schema::export_schema_bytes(bytes.to_vec(), "fixture.fgb", None).unwrap();
        schema.layers[0].geometry_fields[0].geometry_type.clone()
    }

    #[test]
    fn declared_dimensions_show_without_features() {
        assert_eq!(exported_geometry_type(&empty_dimension_fixture(true, false)), "PointZ");
        assert_eq!(exported_geometry_type(&empty_dimension_fixture(false, false)), "Point");
    }

    #[test]
    fn declared_z_gives_a_geometry_field_for_an_unknown_type_without_crs() {
        // No geometry type, no features and no CRS: only the declared Z says there is a geometry.
        let bytes = empty_typed_dimension_fixture(FgbType::Unknown, true, false);
        assert_eq!(exported_geometry_type(&bytes), "GeometryZ");
        let undeclared = empty_typed_dimension_fixture(FgbType::Unknown, false, false);
        let schema = crate::ops::vector_schema::export_schema_bytes(undeclared, "fixture.fgb", None).unwrap();
        assert!(schema.layers[0].geometry_fields.is_empty());
    }

    #[test]
    fn declared_dimensions_show_without_features_from_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.fgb");
        std::fs::write(&path, empty_dimension_fixture(true, true)).unwrap();
        let schema = crate::ops::vector_schema::export_schema_path(path.to_str().unwrap(), &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZM");
    }

    #[test]
    fn declared_header_replaces_the_feature_scan_for_non_empty_layers() {
        // A header that declares no Z wins over Z on a feature, as GDAL reads the header flag.
        let bytes = dimension_fixture(false, false, Some(&[3.0]), None);
        assert_eq!(exported_geometry_type(&bytes), "Point");
    }

    #[cfg(remote)]
    #[test]
    fn remote_zip_named_flatgeobuf_member_reports_declared_z_without_features() {
        // A remote zip's named member takes the remote FlatGeobuf route: its declared Z shows with no features.
        let archive = zip_bytes("empty.fgb", &empty_dimension_fixture(true, false));
        let (base, requests) = crate::http::test_server(archive);
        let schema = crate::ops::vector_schema::export_schema_path(&format!("{base}/a.zip!empty.fgb"), &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZ");
        assert!(!requests.lock().unwrap().is_empty());
    }

    #[cfg(remote)]
    #[test]
    fn disallowed_remote_zip_named_flatgeobuf_member_is_refused_before_download() {
        let archive = zip_bytes("empty.fgb", &empty_dimension_fixture(true, false));
        let (base, requests) = crate::http::test_server(archive);
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
        let result = crate::ops::vector_schema::export_schema_path(&format!("{base}/a.zip!empty.fgb"), &[]);
        crate::config::pop_scope();
        let err = result.unwrap_err().to_string();
        assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "the disallowed archive was requested");
    }

    /// A zip archive holding one member `name` with `bytes`, as its file contents.
    fn zip_bytes(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[cfg(remote)]
    #[test]
    fn disallowed_wfs_service_url_is_refused_before_any_request() {
        // A `.fgb` URL naming a WFS service is that service's to read, as `open_vector` judges it: with
        // the WFS driver not allowed, it is refused before any request.
        let (base, requests) = crate::http::test_server(empty_dimension_fixture(true, false));
        let url = format!("{base}/x.fgb?service=WFS");
        let (opened, exported) = crate::config::with_options(&[("TERRIO_ALLOWED_DRIVERS", "FlatGeobuf")], || {
            (crate::open_vector(&url, &Default::default()).map(|_| ()), crate::ops::vector_schema::export_schema_path(&url, &[]))
        });
        assert_eq!(exported.unwrap_err().to_string(), opened.unwrap_err().to_string());
        assert!(requests.lock().unwrap().is_empty(), "the WFS service was requested");
    }

    #[cfg(remote)]
    #[test]
    fn feature_service_query_url_reads_as_open_vector_reads_it() {
        // A `.fgb` URL with a feature-service query sign is read for the answer it gets, as `open_vector`
        // reads it, not downloaded as FlatGeobuf.
        let page = br#"{"geometryType":"esriGeometryPoint","fields":[],"features":[{"attributes":{},"geometry":{"x":1,"y":2}}]}"#;
        for query in ["?f=json", "?resultRecordCount=5"] {
            let (base, _) = crate::http::test_server(page.to_vec());
            let url = format!("{base}/x.fgb{query}");
            let opened = crate::open_vector(&url, &Default::default()).unwrap();
            let schema = crate::ops::vector_schema::export_schema_path(&url, &[]).unwrap();
            let names: Vec<_> = schema.layers.iter().map(|l| l.name.clone()).collect();
            assert_eq!(names, opened.layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>(), "{query}");
        }
    }

    #[test]
    fn covers_extent_needs_a_finite_extent_inside_the_bbox() {
        let extent = Some([0.0, 0.0, 10.0, 20.0]);
        assert!(covers_extent(extent, (0.0, 0.0, 10.0, 20.0)), "an equal bbox");
        assert!(covers_extent(extent, (-5.0, -5.0, 50.0, 50.0)));
        assert!(covers_extent(extent, (50.0, 50.0, -5.0, -5.0)), "corners in any order");
        assert!(!covers_extent(extent, (0.1, 0.0, 10.0, 20.0)));
        assert!(!covers_extent(extent, (0.0, 0.0, 10.0, 19.9)));
        assert!(!covers_extent(None, (-5.0, -5.0, 50.0, 50.0)), "no extent in the header");
        assert!(!covers_extent(Some([f64::NAN; 4]), (-5.0, -5.0, 50.0, 50.0)));
        assert!(!covers_extent(Some([0.0, 0.0, f64::INFINITY, 1.0]), (-1.0, -1.0, f64::INFINITY, 2.0)));
        assert!(!covers_extent(Some([10.0, 0.0, 0.0, 1.0]), (-1.0, -1.0, 11.0, 2.0)), "an inverted extent");
        assert!(!covers_extent(extent, (f64::NAN, -5.0, 50.0, 50.0)));
    }

    #[cfg(remote)]
    #[test]
    fn extent_share_is_the_covered_part_of_the_extent() {
        let extent = Some([0.0, 0.0, 10.0, 20.0]);
        assert_eq!(extent_share(extent, (2.0, 0.0, 7.0, 20.0)), 0.5);
        assert_eq!(extent_share(extent, (-5.0, -5.0, 50.0, 50.0)), 1.0);
        assert_eq!(extent_share(extent, (11.0, 0.0, 12.0, 20.0)), 0.0);
        assert_eq!(extent_share(extent, (7.0, 20.0, 2.0, 0.0)), 0.5, "corners in any order");
        assert_eq!(extent_share(None, (0.0, 0.0, 1.0, 1.0)), 1.0);
        // A file of points on one line has no width there.
        assert_eq!(extent_share(Some([5.0, 0.0, 5.0, 10.0]), (4.0, 0.0, 6.0, 5.0)), 0.5);
        assert_eq!(extent_share(Some([5.0, 0.0, 5.0, 10.0]), (6.0, 0.0, 7.0, 5.0)), 0.0);
    }

    #[cfg(remote)]
    #[test]
    fn bounded_index_probe_stops_early_on_dense_cluster_with_outlier() {
        use std::io::{Cursor, Read, Seek, SeekFrom};
        struct CountingCursor {
            inner: Cursor<Vec<u8>>,
            bytes_read: u64,
        }
        impl Read for CountingCursor {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.bytes_read += n as u64;
                Ok(n)
            }
        }
        impl Seek for CountingCursor {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }
        let mut layer = Layer::new("cluster");
        // 10,000 points clustered at (0, 0) plus one distant outlier so extent_share is tiny.
        for i in 0..10_000u64 {
            layer.push(Feature { fid: i, geometry: Some(Geometry::point(0.0, 0.0)), attributes: vec![] });
        }
        layer.push(Feature { fid: 10_000, geometry: Some(Geometry::point(1_000_000.0, 1_000_000.0)), attributes: vec![] });
        let bytes = to_bytes(&layer, &Default::default()).unwrap();
        let file_len = bytes.len() as u64;
        let mut cursor = Cursor::new(bytes.clone());
        let prepared = PreparedIndex::open(&mut cursor, file_len).unwrap();
        let data_len = file_len.saturating_sub(prepared.info.header_size.saturating_add(prepared.info.index_size));
        assert!(extent_share(prepared.info.extent, (-1.0, -1.0, 1.0, 1.0)) < 1e-6);

        let no_prefetch = |_: &[(u64, u64)]| -> Result<()> { Ok(()) };
        let mut small = CountingCursor { inner: Cursor::new(bytes.clone()), bytes_read: 0 };
        let fits_small = index_fits_within(&mut small, &prepared, file_len, data_len, (-1.0, -1.0, 1.0, 1.0), 1024, &no_prefetch).unwrap();
        assert!(!fits_small, "10,000 features must exceed a 1 KiB limit");
        // Early exit stops after the first bounded leaf chunk instead of reading the entire ~400 KiB leaf level.
        assert!(
            small.bytes_read < prepared.info.index_size,
            "probe read {} bytes of {}-byte index instead of stopping early",
            small.bytes_read,
            prepared.info.index_size
        );

        let mut generous = CountingCursor { inner: Cursor::new(bytes), bytes_read: 0 };
        let fits_large =
            index_fits_within(&mut generous, &prepared, file_len, data_len, (-1.0, -1.0, 1.0, 1.0), INDEX_READ_BYTES, &no_prefetch)
                .unwrap();
        assert!(fits_large, "10,000 points fit well under 16 MiB");
    }

    #[cfg(remote)]
    #[test]
    fn remote_flatgeobuf_reports_declared_z_without_features() {
        // The file is downloaded once; its header declares Z, and no feature can show it.
        let bytes = empty_dimension_fixture(true, false);
        let (base, opened) = crate::http::test_server(bytes.clone());
        crate::open_vector(&format!("{base}/empty.fgb"), &Default::default()).unwrap();
        let (base, exported) = crate::http::test_server(bytes);
        let schema = crate::ops::vector_schema::export_schema_path(&format!("{base}/empty.fgb"), &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZ");
        // Requests as opening the file makes them: the schema route does not download it again.
        assert!(!opened.lock().unwrap().is_empty());
        assert_eq!(exported.lock().unwrap().len(), opened.lock().unwrap().len());
    }

    /// A zip archive at a temporary path, holding one member `name` with `bytes`.
    fn zip_with_member(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.zip");
        std::fs::write(&path, zip_bytes(name, bytes)).unwrap();
        (dir, path)
    }

    #[cfg(feature = "gdal")]
    #[test]
    fn gdal_prefixed_zip_member_keeps_the_general_route() {
        // A `gdal:` path is GDAL's to read, as `open_vector` reads it, not extracted under its prefix.
        let (_dir, path) = zip_with_member("empty.fgb", &empty_dimension_fixture(true, false));
        let member = format!("gdal:{}!empty.fgb", path.to_str().unwrap());
        let opened = crate::open_vector(&member, &Default::default()).unwrap();
        let schema = crate::ops::vector_schema::export_schema_path(&member, &[]).unwrap();
        let names: Vec<_> = schema.layers.iter().map(|l| l.name.clone()).collect();
        assert_eq!(names, opened.layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn declared_z_survives_a_zip_archive() {
        // The archive's member is read, not the archive: its declared Z shows with no features.
        let member = empty_typed_dimension_fixture(FgbType::Unknown, true, false);
        let (_dir, path) = zip_with_member("empty.fgb", &member);
        let schema = crate::ops::vector_schema::export_schema_path(path.to_str().unwrap(), &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "GeometryZ");
        // The layer is named as opening the archive names it.
        let opened = crate::open_vector(path.to_str().unwrap(), &Default::default()).unwrap();
        let names: Vec<_> = schema.layers.iter().map(|l| l.name.clone()).collect();
        assert_eq!(names, opened.layers.iter().map(|l| l.name.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn local_zip_member_is_refused_by_its_data_and_reads_as_geometry_z() {
        // Guard for the local archive route: a disallowed member is refused by the data it holds, and an
        // allowed one reads with its declared Z. The route change itself has no observable difference here.
        let member = empty_typed_dimension_fixture(FgbType::Unknown, true, false);
        let (_dir, path) = zip_with_member("empty.fgb", &member);
        let path = path.to_str().unwrap();
        let refused = crate::config::with_options(&[("TERRIO_ALLOWED_DRIVERS", "GTiff")], || {
            crate::ops::vector_schema::export_schema_path(path, &[])
        });
        let err = refused.unwrap_err().to_string();
        assert!(err.contains("holds FLATGEOBUF data"), "{err}");
        let schema = crate::ops::vector_schema::export_schema_path(path, &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "GeometryZ");
    }

    #[cfg(remote)]
    #[test]
    fn remote_flatgeobuf_under_a_remote_policy_reports_declared_z() {
        // A permitted remote FlatGeobuf reads under a remote document's policy on both routes: the
        // downloaded copy is not an asset of that document, so the schema route must not judge it as one.
        let (base, _) = crate::http::test_server(empty_typed_dimension_fixture(FgbType::Unknown, true, false));
        let url = format!("{base}/empty.fgb");
        let _scope = crate::stac::AssetReadPolicy::for_tests("https://example.invalid/item.json", false).enter().unwrap();
        crate::open_vector(&url, &Default::default()).unwrap();
        let schema = crate::ops::vector_schema::export_schema_path(&url, &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "GeometryZ");
    }

    // Without the GDAL backend: a build with it may route the open through GDAL.
    #[cfg(all(remote, not(feature = "gdal")))]
    #[test]
    fn remote_flatgeobuf_without_extension_reports_declared_z() {
        // A remote FlatGeobuf named for no driver is recognised by its first bytes: it opens, and
        // its schema is exported, as when its name ends in `.fgb`.
        let bytes = empty_dimension_fixture(true, false);
        let (base, named) = crate::http::test_server(bytes.clone());
        crate::open_vector(&format!("{base}/empty.fgb"), &Default::default()).unwrap();
        let (base, unnamed) = crate::http::test_server(bytes);
        let url = format!("{base}/layer?format=fgb");
        crate::open_vector(&url, &Default::default()).unwrap();
        let schema = crate::ops::vector_schema::export_schema_path(&url, &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZ");
        assert!(!named.lock().unwrap().is_empty() && !unnamed.lock().unwrap().is_empty());
    }

    #[cfg(remote)]
    #[test]
    fn export_schema_path_honours_the_asset_read_policy() {
        // Under a remote STAC document, a cross-origin FlatGeobuf read with ambient credentials is
        // refused by open_vector; the schema route must refuse it the same way, before any download.
        let (base, requests) = crate::http::test_server(empty_typed_dimension_fixture(FgbType::Unknown, true, false));
        let url = format!("{base}/empty.fgb");
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "Authorization: Bearer test-token"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                let _scope = crate::stac::AssetReadPolicy::for_tests("https://example.invalid/item.json", false).enter().unwrap();
                let opened = crate::open_vector(&url, &Default::default()).unwrap_err().to_string();
                let exported = crate::ops::vector_schema::export_schema_path(&url, &[]).unwrap_err().to_string();
                assert_eq!(exported, opened);
            },
        );
        assert!(requests.lock().unwrap().is_empty(), "the refused file was requested");
    }

    #[cfg(remote)]
    #[test]
    fn feature_service_urls_are_not_sniffed_as_flatgeobuf() {
        // A feature service's request is left to its service driver whatever its file name: no
        // request is made to look at its first bytes.
        let (base, requests) = crate::http::test_server(empty_dimension_fixture(true, false));
        for url in [
            format!("{base}/FeatureServer/0/query?f=json"),
            format!("{base}/wfs?service=WFS&request=GetFeature&typeName=x"),
            format!("OAPIF:{base}/collections/x"),
        ] {
            assert!(read_remote(&url, (0.0, 0.0, 1.0, 1.0)).unwrap().is_none(), "{url}");
        }
        assert!(requests.lock().unwrap().is_empty(), "{:?}", requests.lock().unwrap());
    }

    #[cfg(remote)]
    #[test]
    fn unnamed_remote_flatgeobuf_honours_the_asset_read_policy_before_its_first_bytes() {
        // Under a remote STAC document, a cross-origin file read with ambient credentials is refused
        // before any request, whether its name says FlatGeobuf or not.
        let (base, requests) = crate::http::test_server(empty_dimension_fixture(true, false));
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "Authorization: Bearer test-token"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                let _scope = crate::stac::AssetReadPolicy::for_tests("https://example.invalid/item.json", false).enter().unwrap();
                for url in [format!("{base}/empty"), format!("{base}/empty?sig=a")] {
                    assert!(!crate::stream::remote_flatgeobuf(&url, &Default::default()), "{url}");
                    let opened = crate::open_vector(&url, &Default::default()).unwrap_err().to_string();
                    assert!(opened.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{opened}");
                }
            },
        );
        assert!(requests.lock().unwrap().is_empty(), "the refused file was requested: {:?}", requests.lock().unwrap());
    }

    #[cfg(remote)]
    #[test]
    fn disallowed_remote_flatgeobuf_is_refused_before_download() {
        // Refused by the allow-list before any request: the file is not downloaded.
        let (base, requests) = crate::http::test_server(empty_dimension_fixture(true, false));
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
        let result = crate::ops::vector_schema::export_schema_path(&format!("{base}/empty.fgb"), &[]);
        crate::config::pop_scope();
        let err = result.unwrap_err().to_string();
        assert!(err.to_lowercase().contains("flatgeobuf driver is not allowed"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "the disallowed file was requested");
    }

    #[cfg(remote)]
    #[test]
    fn allowed_remote_flatgeobuf_keeps_declared_z() {
        // Guard: with FlatGeobuf allowed, the remote declared Z still shows with no features.
        let (base, requests) = crate::http::test_server(empty_dimension_fixture(true, false));
        crate::config::push_scope(std::collections::HashMap::from([(
            "TERRIO_ALLOWED_DRIVERS".to_string(),
            Some("FlatGeobuf".to_string()),
        )]));
        let result = crate::ops::vector_schema::export_schema_path(&format!("{base}/empty.fgb"), &[]);
        crate::config::pop_scope();
        let schema = result.unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZ");
        assert!(!requests.lock().unwrap().is_empty());
    }

    #[cfg(remote)]
    #[test]
    fn remote_flatgeobuf_with_query_reports_declared_z() {
        // A signed URL keeps its extension before the query: the file is still read as FlatGeobuf.
        let bytes = empty_dimension_fixture(true, false);
        let (base, opened) = crate::http::test_server(bytes.clone());
        crate::open_vector(&format!("{base}/empty.fgb?sig=abc"), &Default::default()).unwrap();
        let (base, exported) = crate::http::test_server(bytes);
        let schema = crate::ops::vector_schema::export_schema_path(&format!("{base}/empty.fgb?sig=abc"), &[]).unwrap();
        assert_eq!(schema.layers[0].geometry_fields[0].geometry_type, "PointZ");
        assert!(!opened.lock().unwrap().is_empty());
        assert_eq!(exported.lock().unwrap().len(), opened.lock().unwrap().len());
    }

    #[test]
    fn declared_dims_come_from_the_read_that_opens_the_dataset() {
        // The header the open parses gives the declared pair: a local file, an archive's member and
        // bytes in memory, each read once.
        let bytes = empty_dimension_fixture(true, true);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("empty.fgb");
        std::fs::write(&file, &bytes).unwrap();
        let (_zip_dir, archive) = zip_with_member("empty.fgb", &bytes);
        for path in [file.to_str().unwrap().to_string(), format!("{}!empty.fgb", archive.to_str().unwrap())] {
            let (ds, declared) = crate::dataset::open_vector_declared(&path, &Default::default()).unwrap();
            assert_eq!(ds.layers.len(), 1, "{path}");
            assert_eq!(declared, [Some((true, true))], "{path}");
        }
        let (ds, declared) = with_declared_dims(|| crate::memory::open_vector_bytes(bytes, "empty.fgb", &Default::default()));
        assert_eq!(ds.unwrap().layers.len(), 1);
        assert_eq!(declared, [(true, true)]);
        // Another driver declares nothing: its layers keep the feature scan.
        let geojson = dir.path().join("p.geojson");
        std::fs::write(&geojson, br#"{"type":"FeatureCollection","features":[]}"#).unwrap();
        let (_, declared) = crate::dataset::open_vector_declared(geojson.to_str().unwrap(), &Default::default()).unwrap();
        assert!(declared.is_empty());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a FlatGeobuf open parsed 2 headers")]
    fn a_second_header_parse_in_one_open_is_reported_in_debug_builds() {
        // The declared pair is kept only when the open parsed one header; a second parse would drop it
        // to the feature scan, so a debug build reports it rather than falling back without a word.
        let bytes = empty_dimension_fixture(true, false);
        let _ = crate::dataset::with_declared_dims(|| {
            let (layer, _) = parse_header(&bytes)?;
            parse_header(&bytes)?;
            Ok(crate::VectorDataset::new(vec![layer], crate::formats::VectorDriver::FlatGeobuf))
        });
    }

    #[test]
    fn declared_dimensions_show_for_gdal_magic_bytes() {
        // GDAL writes the magic's version byte as 1 (terrio's MAGIC has 0): the bytes route reads its header too.
        let mut bytes = empty_dimension_fixture(true, false);
        bytes[7] = 1;
        assert_eq!(exported_geometry_type(&bytes), "PointZ");
    }

    #[test]
    fn header_reports_declared_dimensions() {
        for (has_z, has_m) in [(false, false), (true, false), (false, true), (true, true)] {
            let bytes = empty_dimension_fixture(has_z, has_m);
            let (info, _) = read_header(&mut std::io::Cursor::new(&bytes), bytes.len() as u64).unwrap();
            assert_eq!((info.has_z, info.has_m), (has_z, has_m));
        }
    }

    #[test]
    fn short_z_vectors_are_rejected_before_coordinate_reads() {
        let mut b = FlatBufferBuilder::new();
        let xy = b.create_vector(&[1.0, 2.0, 3.0, 4.0]);
        let z = b.create_vector(&[5.0]);
        let g = FgbGeometry::create(&mut b, &GeometryArgs { xy: Some(xy), z: Some(z), ..Default::default() });
        let f = FgbFeature::create(&mut b, &FeatureArgs { geometry: Some(g), ..Default::default() });
        b.finish_size_prefixed(f, None);
        let mut bytes = dimension_fixture(true, false, None, None);
        let header_end = header_len(&bytes).unwrap();
        bytes.truncate(header_end);
        bytes.extend_from_slice(b.finished_data());
        assert!(!accepts(&bytes));
    }

    #[test]
    fn geometry_validation_rejects_invalid_part_ends() {
        let (_, header) = parse_header(&dimension_fixture(false, false, None, None)).unwrap();
        for (ends, valid) in [(&[4_u32, 2][..], false), (&[2, 5][..], false), (&[2, 4][..], true)] {
            let mut b = FlatBufferBuilder::new();
            let xy = b.create_vector(&[0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 0.0]);
            let ends = b.create_vector(ends);
            let g = FgbGeometry::create(&mut b, &GeometryArgs { xy: Some(xy), ends: Some(ends), ..Default::default() });
            let f = FgbFeature::create(&mut b, &FeatureArgs { geometry: Some(g), ..Default::default() });
            b.finish_size_prefixed(f, None);
            let feature = flatgeobuf::size_prefixed_root_as_feature(b.finished_data()).unwrap();
            assert_eq!(validate_geometry(&feature.geometry().unwrap(), &header, &mut 1024).is_ok(), valid);
        }
    }

    #[test]
    fn indexed_headers_reject_counts_above_the_arithmetic_bound() {
        // parse_header checks this limit before index_size/level_bounds, including in release.
        for count in [u64::MAX, 1 << 58, (u64::MAX >> 8) + 1] {
            for index_node_size in [2, 16, u16::MAX] {
                let mut b = FlatBufferBuilder::new();
                let h = Header::create(&mut b, &HeaderArgs { features_count: count, index_node_size, ..Default::default() });
                b.finish_size_prefixed(h, None);
                let mut bytes = MAGIC.to_vec();
                bytes.extend_from_slice(b.finished_data());
                let error = parse_header(&bytes).unwrap_err();
                assert!(error.to_string().contains("implausible feature count"), "{error}");
                assert!(!accepts(&bytes));
            }
        }
    }

    #[test]
    fn largest_admitted_index_count_fits_u64() {
        let count = u64::MAX >> 8;
        for node_size in [2, 16, u16::MAX] {
            // Independent wider-arithmetic oracle for the level sum and byte count.
            let mut n = u128::from(count);
            let mut total = n;
            loop {
                n = n.div_ceil(u128::from(node_size));
                total += n;
                if n == 1 {
                    break;
                }
            }
            let expected = u64::try_from(total * 40).unwrap();
            assert_eq!(index_size(count, node_size), expected);
        }
    }

    /// A grid of 100 x 100 points, each with a 300-byte text, with a spatial index or without.
    fn grid(index: bool) -> Vec<u8> {
        let mut l = Layer::new("grid").with_epsg(4326);
        l.add_field(FieldDef::new("payload", FieldType::Text));
        for i in 0..10_000u64 {
            let geometry = (index || i != 9_999).then(|| Geometry::point((i % 100) as f64, (i / 100) as f64));
            l.push(Feature { fid: i, geometry, attributes: vec![FieldValue::Text(format!("{i:0>300}"))] });
        }
        to_bytes(&l, &Default::default()).unwrap()
    }

    #[test]
    fn indexed_bbox_reads_read_the_features_found_in_runs() {
        /// A reader that counts its reads and the bytes they return.
        struct Counting<R>(R, std::rc::Rc<std::cell::Cell<(usize, usize)>>);
        impl<R: std::io::Read> std::io::Read for Counting<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                let (calls, bytes) = self.1.get();
                self.1.set((calls + 1, bytes + n));
                Ok(n)
            }
        }
        impl<R: std::io::Seek> std::io::Seek for Counting<R> {
            fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
                self.0.seek(pos)
            }
        }
        let bytes = grid(true);
        let rect = (20.5, 30.5, 45.5, 50.5);
        let counts = std::rc::Rc::new(std::cell::Cell::new((0, 0)));
        let mut r = Counting(std::io::Cursor::new(&bytes), counts.clone());
        let (_, layer) = read_filtered(&mut r, bytes.len() as u64, Some(rect), &|_| Ok(())).unwrap();
        let whole: Vec<u64> = parse(&bytes).unwrap().features.iter().filter(|f| intersects(f, rect)).map(|f| f.fid).collect();
        assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), whole);
        assert_eq!(whole.len(), 25 * 20);
        let (calls, read) = counts.get();
        // Two header reads, a read per run of index nodes and per run of features: before, two
        // reads per feature.
        assert!(calls < whole.len() / 4, "{calls} reads for {} features", whole.len());
        let needed: usize = whole.len() * 340;
        assert!(read < 2 * needed, "read {read} bytes for {} features", whole.len());
    }

    #[test]
    fn a_bbox_containing_the_extent_scans_without_the_index_and_finds_the_same_features() {
        let bytes = grid(true);
        let len = bytes.len() as u64;
        let extent = PreparedIndex::open(&mut std::io::Cursor::new(&bytes), len).unwrap().info.extent;
        assert_eq!(extent, Some([0.0, 0.0, 99.0, 99.0]));
        let whole = parse(&bytes).unwrap();
        for rect in [(0.0, 0.0, 99.0, 99.0), (-5.0, 200.0, 500.0, -5.0), (0.5, 0.0, 99.0, 99.0)] {
            let reads = std::cell::Cell::new(0);
            // A scan reads the data section only, whole: the index is not asked for.
            let prefetch = |ranges: &[(u64, u64)]| -> Result<()> {
                reads.set(reads.get() + ranges.len());
                Ok(())
            };
            let (_, layer) = read_filtered(&mut std::io::Cursor::new(&bytes), len, Some(rect), &prefetch).unwrap();
            let want: Vec<u64> =
                whole.features.iter().filter(|f| intersects(f, super::super::corners_extent(rect))).map(|f| f.fid).collect();
            assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), want, "{rect:?}");
            let covering = covers_extent(extent, rect);
            assert_eq!(covering, rect != (0.5, 0.0, 99.0, 99.0));
            assert_eq!(reads.get() == 1, covering, "{rect:?}: {} prefetches", reads.get());
        }
    }

    /// The bytes a test server's requests asked for, and how many requests it saw.
    #[cfg(remote)]
    fn fetched(seen: &std::sync::Mutex<Vec<Option<String>>>, size: usize) -> (usize, usize) {
        let seen = seen.lock().unwrap();
        let bytes = seen
            .iter()
            .map(|r| match r.as_deref().and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')) {
                Some((a, b)) => b.parse::<usize>().unwrap().min(size - 1) + 1 - a.parse::<usize>().unwrap(),
                None => size,
            })
            .sum();
        (bytes, seen.len())
    }

    #[cfg(remote)]
    #[test]
    fn remote_indexed_bbox_reads_fetch_the_index_nodes_and_features_found() {
        // The stream re-reads the blocks the open cached: other tests' stores must not evict them.
        let _serial = crate::http::cache_test_guard();
        let rect = (20.5, 30.5, 25.5, 33.5);
        let options = crate::VectorOpenOptions { spatial_filter: Some(rect), ..Default::default() };
        for index in [true, false] {
            let bytes = grid(index);
            let size = bytes.len();
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("grid.fgb");
            std::fs::write(&local, &bytes).unwrap();
            let expected = crate::open_vector(local.to_str().unwrap(), &options).unwrap();
            let (base, seen) = crate::http::test_server(bytes);
            let (remote, declared) = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
                crate::dataset::open_vector_declared(&format!("{base}/grid.fgb"), &options).unwrap()
            });
            let (l, r) = (&expected.layers[0], &remote.layers[0]);
            // The local read keeps what a whole read finds, in the file's order.
            let whole: Vec<u64> =
                parse(&std::fs::read(&local).unwrap()).unwrap().features.iter().filter(|f| intersects(f, rect)).map(|f| f.fid).collect();
            assert_eq!(l.features.iter().map(|f| f.fid).collect::<Vec<_>>(), whole);
            // x in 21..=25 and y in 31..=33.
            assert_eq!(r.features.len(), 15, "index: {index}");
            assert_eq!(r.name, "grid");
            assert_eq!(r.crs_epsg(), Some(4326));
            assert_eq!(declared, [Some((false, false))]);
            assert_eq!(r.features.iter().map(|f| f.fid).collect::<Vec<_>>(), l.features.iter().map(|f| f.fid).collect::<Vec<_>>());
            for (r, l) in r.features.iter().zip(&l.features) {
                assert_eq!((&r.geometry, &r.attributes), (&l.geometry, &l.attributes));
            }
            // A stream of the URL reads it the same way.
            let streamed = crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
                crate::stream::open_layers(&format!("{base}/grid.fgb"), &options, 7).unwrap().remove(0).read_all().unwrap()
            });
            assert_eq!(streamed.features.iter().map(|f| f.fid).collect::<Vec<_>>(), l.features.iter().map(|f| f.fid).collect::<Vec<_>>());
            let (fetched, requests) = fetched(&seen, size);
            if index {
                // The header, four index levels and the features, for both reads: a request or two
                // each.
                assert!(fetched * 20 < size, "fetched {fetched} of {size} bytes");
                assert!(requests <= 10, "{requests} requests: {:?}", seen.lock().unwrap());
            } else {
                // Without an index, the file is downloaded whole, as before.
                assert!(fetched >= size, "fetched {fetched} of {size} bytes");
            }
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_open_without_bbox_reads_every_feature_without_the_index() {
        // Reading a URL's features in order needs none of its spatial index: the download leaves it
        // out, and the layer is the one a local read gives.
        for index in [true, false] {
            let bytes = grid(index);
            let size = bytes.len();
            let index_size = read_header(&mut std::io::Cursor::new(&bytes), size as u64).unwrap().0.index_size as usize;
            assert_eq!(index_size > 0, index);
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("grid.fgb");
            std::fs::write(&local, &bytes).unwrap();
            let expected = crate::open_vector(local.to_str().unwrap(), &Default::default()).unwrap();
            let (base, seen) = crate::http::test_server(bytes);
            let (remote, declared) = crate::dataset::open_vector_declared(&format!("{base}/grid.fgb"), &Default::default()).unwrap();
            let (l, r) = (&expected.layers[0], &remote.layers[0]);
            assert_eq!((r.name.as_str(), r.crs_epsg(), r.features.len()), ("grid", Some(4326), 10_000));
            assert_eq!(declared, [Some((false, false))]);
            assert_eq!(format!("{:?} {:?} {:?}", r.schema, r.geom_type, r.crs), format!("{:?} {:?} {:?}", l.schema, l.geom_type, l.crs));
            for (r, l) in r.features.iter().zip(&l.features) {
                assert_eq!((r.fid, &r.geometry, &r.attributes), (l.fid, &l.geometry, &l.attributes));
            }
            let (fetched, _) = fetched(&seen, size);
            assert!(fetched + index_size <= size + (1 << 17), "index: {index}, fetched {fetched} of {size} bytes, index {index_size}");
        }
    }

    fn sample() -> Layer {
        let mut l = Layer::new("sample").with_epsg(4326);
        l.add_field(FieldDef::new("name", FieldType::Text));
        l.add_field(FieldDef::new("count", FieldType::Integer));
        l.add_field(FieldDef::new("big", FieldType::Integer));
        l.add_field(FieldDef::new("value", FieldType::Float));
        l.add_field(FieldDef::new("flag", FieldType::Boolean));
        let square = |x: f64| vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x + 1.0, 1.0), Coord::xy(x, 1.0)];
        let geoms = [
            Geometry::polygon(square(0.0), vec![]),
            Geometry::multi_polygon(vec![(square(5.0), vec![]), (square(10.0), vec![square(10.2)])]),
        ];
        for (i, g) in geoms.into_iter().enumerate() {
            let attrs = vec![
                if i == 0 { FieldValue::Text("Zürich".into()) } else { FieldValue::Null },
                FieldValue::Integer(i as i64),
                FieldValue::Integer(1 << 40),
                FieldValue::Float(0.5 + i as f64),
                FieldValue::Boolean(i == 1),
            ];
            l.push(Feature { fid: i as u64, geometry: Some(g), attributes: attrs });
        }
        l
    }

    #[test]
    fn round_trips() {
        let l = sample();
        let back = parse(&to_bytes(&l, &Default::default()).unwrap()).unwrap();
        assert_eq!(back.name, "sample");
        assert_eq!(back.crs_epsg(), Some(4326));
        // A polygon and a multipolygon: declared Unknown, each keeping its type, as GDAL writes them.
        assert_eq!(back.geom_type, None);
        assert_eq!(back.len(), 2);
        let mut feats: Vec<&Feature> = back.features.iter().collect();
        feats.sort_by_key(|f| f.attributes[1].as_i64());
        assert_eq!(feats[0].attributes[0], FieldValue::Text("Zürich".into()));
        assert_eq!(feats[1].attributes[0], FieldValue::Null);
        assert_eq!(feats[1].attributes[2], FieldValue::Integer(1 << 40));
        assert_eq!(feats[1].attributes[4], FieldValue::Boolean(true));
        let Some(Geometry::MultiPolygon(ps)) = &feats[1].geometry else { panic!("not a multipolygon") };
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[1].1.len(), 1);
        assert_eq!(ps[1].0.len(), 4);
        assert!(matches!(&feats[0].geometry, Some(Geometry::Polygon { .. })));
    }

    #[test]
    fn round_trips_points_with_z() {
        let mut l = Layer::new("pts");
        for i in 0..40 {
            l.push(Feature { fid: i, geometry: Some(Geometry::point_z(i as f64, -(i as f64), 100.0 + i as f64)), attributes: vec![] });
        }
        let back = parse(&to_bytes(&l, &Default::default()).unwrap()).unwrap();
        assert_eq!(back.len(), 40);
        let z: f64 = back.features.iter().map(|f| f.geometry.as_ref().unwrap().all_coords()[0].z.unwrap()).sum();
        assert_eq!(z, (0..40).map(|i| 100.0 + i as f64).sum::<f64>());
    }

    #[test]
    fn unclosed_vertical_ring_keeps_last_vertex_on_read() {
        let mut fbb = FlatBufferBuilder::new();
        let name = fbb.create_string("vertical");
        let header = Header::create(
            &mut fbb,
            &HeaderArgs {
                name: Some(name),
                geometry_type: FgbType::Polygon,
                has_z: true,
                features_count: 1,
                index_node_size: 0,
                ..Default::default()
            },
        );
        fbb.finish_size_prefixed(header, None);
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(fbb.finished_data());

        // Craft an unclosed 3-vertex ring whose last vertex shares XY with the first but differs in Z.
        let mut fbb = FlatBufferBuilder::new();
        let xy = fbb.create_vector(&[0.0, 0.0, 1.0, 1.0, 0.0, 0.0]);
        let z = fbb.create_vector(&[1.0, 1.0, 0.0]);
        let geom = FgbGeometry::create(&mut fbb, &GeometryArgs { xy: Some(xy), z: Some(z), ..Default::default() });
        let feat = FgbFeature::create(&mut fbb, &FeatureArgs { geometry: Some(geom), ..Default::default() });
        fbb.finish_size_prefixed(feat, None);
        data.extend_from_slice(fbb.finished_data());

        let layer = parse(&data).unwrap();
        assert_eq!(
            layer.features[0].geometry,
            Some(Geometry::polygon(vec![Coord::xyz(0.0, 0.0, 1.0), Coord::xyz(1.0, 1.0, 1.0), Coord::xyz(0.0, 0.0, 0.0)], vec![]))
        );
    }

    #[test]
    fn writes_and_reads_back_zm_coordinates() {
        let mut layer = Layer::new("tracks");
        layer.geom_type = Some(GeometryType::LineString);
        layer
            .add_feature(
                Some(Geometry::LineString(vec![
                    Coord { x: 0.0, y: 1.0, z: Some(10.0), m: Some(100.0) },
                    Coord { x: 2.0, y: 3.0, z: Some(20.0), m: Some(200.0) },
                ])),
                &[],
            )
            .unwrap();
        let bytes = to_bytes(&layer, &Default::default()).unwrap();
        let (header, _) = read_header(&mut std::io::Cursor::new(&bytes), bytes.len() as u64).unwrap();
        assert_eq!((header.has_z, header.has_m), (true, true));
        let roundtrip = parse(&bytes).unwrap();
        assert_eq!(roundtrip.features[0].geometry, layer.features[0].geometry);
    }

    #[test]
    fn integer_column_widths_follow_declared_storage_type() {
        use crate::ops::vector_schema::{INTEGER64_WIDTH, OgrFieldType, ogr_type};

        let specs = [
            ("int_wide", ColumnType::Int, 10, 0, OgrFieldType::Integer),
            ("int_narrow", ColumnType::Int, 5, 5, OgrFieldType::Integer),
            ("short_wide", ColumnType::Short, 12, 0, OgrFieldType::Integer),
            ("long_default", ColumnType::Long, -1, INTEGER64_WIDTH, OgrFieldType::Integer64),
            ("long_narrow", ColumnType::Long, 5, INTEGER64_WIDTH, OgrFieldType::Integer64),
            ("long_wide", ColumnType::Long, 12, 12, OgrFieldType::Integer64),
            ("uint_narrow", ColumnType::UInt, 5, INTEGER64_WIDTH, OgrFieldType::Integer64),
            ("ulong_default", ColumnType::ULong, -1, INTEGER64_WIDTH, OgrFieldType::Integer64),
            ("text_wide", ColumnType::String, 25, 25, OgrFieldType::String),
        ];

        let mut fbb = FlatBufferBuilder::new();
        let cols: Vec<_> = specs
            .iter()
            .map(|&(name, type_, width, _, _)| {
                let name = Some(fbb.create_string(name));
                Column::create(&mut fbb, &ColumnArgs { name, type_, width, nullable: true, ..Default::default() })
            })
            .collect();
        let columns = Some(fbb.create_vector(&cols));
        let header = Header::create(
            &mut fbb,
            &HeaderArgs { geometry_type: FgbType::Point, columns, features_count: 1, index_node_size: 0, ..Default::default() },
        );
        fbb.finish_size_prefixed(header, None);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(fbb.finished_data());

        // Single feature with value 1 in `int_wide` (column 0) so small values do not widen it.
        let mut fbb = FlatBufferBuilder::new();
        let xy = fbb.create_vector(&[1.0, 2.0]);
        let geom = FgbGeometry::create(&mut fbb, &GeometryArgs { xy: Some(xy), ..Default::default() });
        let mut props = Vec::new();
        props.extend_from_slice(&0u16.to_le_bytes());
        props.extend_from_slice(&1i32.to_le_bytes());
        let properties = Some(fbb.create_vector(&props));
        let feat = FgbFeature::create(&mut fbb, &FeatureArgs { geometry: Some(geom), properties, ..Default::default() });
        fbb.finish_size_prefixed(feat, None);
        bytes.extend_from_slice(fbb.finished_data());

        let layer = parse(&bytes).unwrap();
        for (i, &(name, _, _, expected_width, expected_ogr)) in specs.iter().enumerate() {
            let def = &layer.schema.fields()[i];
            assert_eq!(def.name, name);
            assert_eq!(def.width, expected_width, "{name}");
            assert_eq!(ogr_type(&layer, i).field_type, expected_ogr, "{name}");
        }
    }
}
