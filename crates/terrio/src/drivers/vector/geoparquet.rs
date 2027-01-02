// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/parquet/ogrparquetlayer.cpp
//     ogr/ogrsf_frmts/parquet/ogrparquetwriterlayer.cpp
// No code is translated from these sources.

//! GeoParquet, read and written with the Arrow interface of the `parquet` crate.
//!
//! Reading follows GDAL's Parquet driver: the bounding-box covering columns are hidden, struct
//! columns are flattened into `parent.child` fields, decimals are reals, lists and maps are JSON
//! (lists of booleans, integers, reals and strings as JSON arrays of the OGR list type GDAL gives
//! them), a missing `crs` means OGC:CRS84 (EPSG:4326 here), and the layer's geometry type comes
//! from the `geometry_types` metadata. Geometries may be WKB or GeoArrow native encodings.
//!
//! The writer follows GeoParquet 1.1 as GDAL writes it: WKB geometries in a `geometry` column, a
//! `geometry_bbox` covering column (Float32, rounded outward; `GEOMETRY_NAME`, `COVERING_BBOX_NAME` and
//! `WRITE_COVERING_BBOX=NO` name or drop them), Snappy compression, and the `geo` metadata with the geometry
//! types, bounds and CRS.
//! `GEOMETRY_ENCODING=GEOARROW` writes GeoArrow native geometries (coordinates in a struct) of the type the features share
//! (GDAL 3.13.3's `GEOARROW`) instead of WKB, with the same covering column and `geo` metadata;
//! `GEOARROW_INTERLEAVED` keeps the coordinates of a vertex together in a fixed-size list.

use super::datetime::{format_date, format_datetime, format_duration, format_time, parse_date, parse_datetime};
use super::geoparquet_arrow::{DecodeGroup, GroupWindows, Prefetcher, SelectRows};
pub(crate) use super::geoparquet_column_order::ColumnOrderWriter;
use super::geoparquet_stored::StoredColumns;
use super::geoparquet_zstd::{self, SharedInput};
use super::parquet_options::{GeoParquetVersion, ParquetCompression, ParquetGeoTypes, ParquetGeometryEncoding, ParquetOptions};
use super::profile::LayerProfile;
use crate::arrow::{CoordinateLayout, Native, native_column_of, native_data_type, native_type_of};
use crate::crs::SpatialRef;
use crate::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType};
use crate::vector::{Coord, Curve, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Ring, Surface};
use crate::{Error, Result};
use arrow_array::builder::{
    ArrayBuilder, BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder, Int16Builder, Int32Builder, Int64Builder, ListBuilder,
    StringBuilder,
};
use arrow_array::cast::AsArray;
use arrow_array::types::{
    Date32Type, Date64Type, Decimal128Type, Decimal256Type, DurationMicrosecondType, DurationMillisecondType, DurationNanosecondType,
    DurationSecondType, Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, Time32MillisecondType,
    Time32SecondType, Time64MicrosecondType, Time64NanosecondType, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Date32Array, Float64Array, Int32Array, Int64Array, RecordBatch, StructArray, TimestampMillisecondArray,
};
use arrow_schema::{DataType, Field, Fields, Schema, TimeUnit};
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use parquet::arrow::arrow_writer::{ArrowLeafColumn, ArrowRowGroupWriterFactory, ArrowWriterOptions, compute_leaves};
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::basic::{BrotliLevel, Compression, EdgeInterpolationAlgorithm, GzipLevel, LogicalType};
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData, ParquetMetaDataReader};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::geospatial::{bounding_box::BoundingBox, statistics::GeospatialStatistics};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::Arc;

#[path = "geoparquet_predicate.rs"]
mod predicate;

type ReadColumns = Arc<dyn Fn(usize, ProjectionMask) -> Result<ParquetRecordBatchReader> + Send + Sync>;

/// An attribute column: the path from a top-level column through struct members.
#[derive(Clone)]
pub(crate) struct Column {
    pub(crate) path: Vec<usize>,
    pub(crate) field_type: FieldType,
    /// The OGR list type of a list column, as GDAL types it (see [`list_type`]).
    pub(crate) list: Option<crate::ops::vector_schema::OgrType>,
}

/// Reads a GeoParquet file, keeping the features whose geometry intersects `bbox`
/// `(min_x, min_y, max_x, max_y)`, as GDAL 3.13.3's filter does: whole row groups are skipped by the
/// statistics of the bounding-box covering column or native geometry bounds, then rows by covering
/// values (or by their geometries without one), and the features read are kept when their geometry
/// intersects the box. Feature ids stay the row numbers in the file, as in GDAL.
///
/// For columns with non-planar edges (such as `spherical` or Parquet `Geography`), planar bbox
/// row-group pruning and row filtering are skipped so geodesic edges that bow outside planar
/// vertex bounds are never dropped (returning a conservative superset).
pub fn read_filtered(path: &str, bbox: Option<(f64, f64, f64, f64)>) -> Result<Layer> {
    let name = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    parse_source(|| open_file(path), name, None, bbox, None)
}

/// The name of the layer of the local GeoParquet file at `path`, as [`read_filtered`] names it, when
/// its footer opens. `None` for another file.
pub(crate) fn layer_name(path: &str) -> Option<String> {
    if crate::formats::VectorDriver::for_extension(path) != Some(crate::formats::VectorDriver::Parquet) {
        return None;
    }
    crate::formats::check_driver_allowed("Parquet", path, crate::formats::Kind::Vector).ok()?;
    let name = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    Some(ParquetStream::open(|| open_file(path), name, None, None, 65536, None, None).ok()?.layer.name)
}

/// A local file opened for the `parquet` crate's readers, which threads decoding row groups in
/// parallel share (a `File`'s clones share its position; WASI has no `File::try_clone`).
pub(crate) type LocalFile = SharedFile;

/// Opens a local Parquet file.
pub(crate) fn open_file(path: &str) -> Result<LocalFile> {
    SharedFile::new(std::fs::File::open(path)?)
}

/// A local Parquet file whose readers share one handle: on WASI (no `dup`), and for the threads
/// that decode row groups in parallel (a `File`'s clones share its position).
mod shared_file {
    use crate::Result;
    use std::sync::Arc;

    /// A file whose readers share one handle, seeking where the handle is not. The `parquet` crate
    /// reads a `std::fs::File` through `File::try_clone`, which WASI (no `dup`) does not support, so
    /// the browser build could not read a local Parquet file at all.
    pub(crate) struct SharedFile {
        /// The handle, and its position.
        file: Arc<std::sync::Mutex<(std::fs::File, u64)>>,
        len: u64,
    }

    impl SharedFile {
        /// Shares `file`.
        pub(crate) fn new(mut file: std::fs::File) -> Result<Self> {
            use std::io::Seek;
            let len = file.metadata()?.len();
            let pos = file.stream_position()?;
            Ok(Self { file: Arc::new(std::sync::Mutex::new((file, pos))), len })
        }

        /// A reader from `start`.
        fn reader(&self, start: u64) -> SharedFileRead {
            SharedFileRead { file: self.file.clone(), pos: start }
        }
    }

    /// A reader of a [`SharedFile`] from a position.
    pub(crate) struct SharedFileRead {
        file: Arc<std::sync::Mutex<(std::fs::File, u64)>>,
        pos: u64,
    }

    impl std::io::Read for SharedFileRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::io::{Seek, SeekFrom};
            let mut guard = self.file.lock().map_err(|_| std::io::Error::other("Parquet: a poisoned file lock"))?;
            let (file, at) = &mut *guard;
            if *at != self.pos {
                *at = file.seek(SeekFrom::Start(self.pos))?;
            }
            let n = file.read(buf)?;
            *at += n as u64;
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl parquet::file::reader::Length for SharedFile {
        fn len(&self) -> u64 {
            self.len
        }
    }

    impl parquet::file::reader::ChunkReader for SharedFile {
        type T = std::io::BufReader<SharedFileRead>;

        fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
            Ok(std::io::BufReader::new(self.reader(start)))
        }

        fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<bytes::Bytes> {
            use std::io::Read;
            // A malformed file may declare more bytes than it has: refused before allocating them.
            if start.checked_add(length as u64).is_none_or(|end| end > self.len) {
                return Err(parquet::errors::ParquetError::EOF(format!(
                    "{length} bytes at {start} are past the end of a {}-byte file",
                    self.len
                )));
            }
            let mut buf = vec![0; length];
            self.reader(start).read_exact(&mut buf).map_err(|e| parquet::errors::ParquetError::External(Box::new(e)))?;
            Ok(bytes::Bytes::from(buf))
        }
    }
}
pub(crate) use shared_file::SharedFile;

/// Parses a GeoParquet (or plain Parquet) file held in memory. `name` names the layer.
pub fn parse(bytes: Vec<u8>, name: &str) -> Result<Layer> {
    let bytes = bytes::Bytes::from(bytes);
    parse_source(|| Ok(bytes.clone()), name, None, None, None)
}

/// The schema and record batches of a Parquet file held in memory, with every column as it is stored.
#[cfg(feature = "stac-validate")]
pub(crate) fn record_batches(bytes: Vec<u8>) -> Result<(arrow_schema::SchemaRef, Vec<RecordBatch>)> {
    let bytes = bytes::Bytes::from(bytes);
    let builder = ParquetRecordBatchReaderBuilder::try_new(bytes.clone()).map_err(|e| perr(&e))?;
    let (meta, schema) = (builder.metadata().clone(), builder.schema().clone());
    let groups: Vec<usize> = (0..meta.num_row_groups()).collect();
    let reader = if geoparquet_zstd::has_zstd(&meta, &groups, &ProjectionMask::all()) {
        geoparquet_zstd::reader(bytes, &meta, &schema, ProjectionMask::all(), groups, None, 1024)
    } else {
        builder.build()
    };
    let batches = reader.map_err(|e| perr(&e))?.map(|batch| batch.map_err(|e| perr(&e))).collect::<Result<_>>()?;
    Ok((schema, batches))
}

/// A row group of a GeoParquet file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RowGroupInfo {
    /// The number of rows.
    pub rows: u64,
    /// The row number (feature id) of its first row.
    pub first_row: u64,
    /// The bounding box `[min_x, min_y, max_x, max_y]` of its geometries, from the statistics of
    /// the bounding-box covering column or native geometry bounds, when the file has them.
    pub bbox: Option<[f64; 4]>,
    /// The size in bytes of its column chunks.
    pub bytes: u64,
}

/// The row groups of a GeoParquet file, from its footer.
pub(crate) fn row_groups<R: parquet::file::reader::ChunkReader + 'static>(input: R) -> Result<Vec<RowGroupInfo>> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(input).map_err(|e| perr(&e))?;
    let meta = builder.metadata().clone();
    let bboxes = group_bboxes(&meta, covering_leaves(&meta, &effective_geo(&meta)));
    let mut out = Vec::new();
    let mut first_row = 0u64;
    for (rg, bbox) in meta.row_groups().iter().zip(bboxes) {
        let bytes = rg.columns().iter().map(|c| c.byte_range().1).sum();
        out.push(RowGroupInfo { rows: rg.num_rows() as u64, first_row, bbox, bytes });
        first_row += rg.num_rows() as u64;
    }
    Ok(out)
}

/// The file's `geo` metadata, `null` without one.
pub(super) fn file_geo(meta: &parquet::file::metadata::ParquetMetaData) -> Value {
    meta.file_metadata()
        .key_value_metadata()
        .and_then(|kv| kv.iter().find(|k| k.key == "geo"))
        .and_then(|k| k.value.as_deref())
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or(Value::Null)
}

/// The file's `geo` metadata, or a GeoParquet-equivalent view synthesized from native Parquet
/// `Geometry` / `Geography` logical types when no `geo` key-value metadata is present (such as
/// files written with `USE_PARQUET_GEO_TYPES=ONLY`).
pub(super) fn effective_geo(meta: &parquet::file::metadata::ParquetMetaData) -> Value {
    let geo = file_geo(meta);
    if !geo.is_null() {
        return geo;
    }
    native_geo_metadata(meta).unwrap_or(Value::Null)
}

/// Synthesizes GeoParquet-equivalent column metadata from top-level Parquet columns annotated with
/// `LogicalType::Geometry` or `LogicalType::Geography`.
fn native_geo_metadata(meta: &parquet::file::metadata::ParquetMetaData) -> Option<Value> {
    let descr = meta.file_metadata().schema_descr();
    let kv = meta.file_metadata().key_value_metadata();
    let mut primary: Option<String> = None;
    let mut columns = serde_json::Map::new();
    for leaf in 0..descr.num_columns() {
        let col = descr.column(leaf);
        let parts = col.path().parts();
        if parts.len() != 1 {
            continue;
        }
        let (crs_str, edges) = match col.logical_type_ref() {
            Some(LogicalType::Geometry(g)) => (g.crs.as_deref(), None),
            Some(LogicalType::Geography(g)) => {
                let algo = match g.algorithm {
                    None | Some(EdgeInterpolationAlgorithm::SPHERICAL) => "spherical",
                    Some(EdgeInterpolationAlgorithm::VINCENTY) => "vincenty",
                    Some(EdgeInterpolationAlgorithm::THOMAS) => "thomas",
                    Some(EdgeInterpolationAlgorithm::ANDOYER) => "andoyer",
                    Some(EdgeInterpolationAlgorithm::KARNEY) => "karney",
                    Some(_) => "unknown",
                };
                (g.crs.as_deref(), Some(algo))
            }
            _ => continue,
        };
        let name = parts[0].clone();
        if primary.is_none() {
            primary = Some(name.clone());
        }
        // Only declare column geometry types when every potentially non-null row group reports
        // a non-empty list of recognized ISO WKB type codes.
        let mut type_codes: Vec<i32> = Vec::new();
        let mut types_complete = true;
        for rg in meta.row_groups() {
            let num_rows = rg.num_rows();
            if num_rows == 0 {
                continue;
            }
            let chunk = rg.column(leaf);
            let all_null = chunk.statistics().and_then(|s| s.null_count_opt()) == Some(num_rows as u64);
            if all_null {
                continue;
            }
            match chunk.geo_statistics().and_then(|g| g.geospatial_types()) {
                Some(ts) if !ts.is_empty() => type_codes.extend(ts.iter().copied()),
                _ => {
                    types_complete = false;
                    break;
                }
            }
        }
        let geometry_types: Vec<String> = if types_complete {
            type_codes.sort_unstable();
            type_codes.dedup();
            let mut names = Vec::with_capacity(type_codes.len());
            for code in type_codes {
                match wkb_type_code_name(code) {
                    Some(n) => names.push(n),
                    None => {
                        names.clear();
                        break;
                    }
                }
            }
            names
        } else {
            Vec::new()
        };
        let mut entry = serde_json::Map::new();
        entry.insert("encoding".into(), Value::String("WKB".into()));
        entry.insert("geometry_types".into(), json!(geometry_types));
        if let Some(edges) = edges {
            entry.insert("edges".into(), Value::String(edges.into()));
        }
        if let Some(crs) = crs_str.filter(|s| !s.is_empty()) {
            let value = if let Some(key) = crs.strip_prefix("projjson:") {
                kv.and_then(|pairs| pairs.iter().find(|p| p.key == key))
                    .and_then(|p| p.value.as_deref())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or_else(|| Value::String(crs.to_string()))
            } else if crs.eq_ignore_ascii_case("srid:0") {
                Value::Null
            } else if let Some(code) = crs.strip_prefix("srid:").or_else(|| crs.strip_prefix("SRID:")) {
                Value::String(format!("EPSG:{code}"))
            } else if crs.trim_start().starts_with('{') {
                serde_json::from_str::<Value>(crs).unwrap_or_else(|_| Value::String(crs.to_string()))
            } else {
                Value::String(crs.to_string())
            };
            entry.insert("crs".into(), value);
        }
        columns.insert(name, Value::Object(entry));
    }
    let primary = primary?;
    Some(json!({"version": "1.1.0", "primary_column": primary, "columns": Value::Object(columns)}))
}

/// Maps an ISO WKB geometry type code (as stored in Parquet `GeospatialStatistics::geospatial_types`)
/// to its GeoParquet `geometry_types` name.
fn wkb_type_code_name(code: i32) -> Option<String> {
    if code <= 0 {
        return None;
    }
    let base = match code % 1000 {
        1 => "Point",
        2 => "LineString",
        3 => "Polygon",
        4 => "MultiPoint",
        5 => "MultiLineString",
        6 => "MultiPolygon",
        7 => "GeometryCollection",
        8 => "CircularString",
        9 => "CompoundCurve",
        10 => "CurvePolygon",
        11 => "MultiCurve",
        12 => "MultiSurface",
        _ => return None,
    };
    let suffix = match code / 1000 {
        0 => "",
        1 => " Z",
        2 => " M",
        3 => " ZM",
        _ => return None,
    };
    Some(format!("{base}{suffix}"))
}

/// The leaf (Parquet column) indices of the `[xmin, ymin, xmax, ymax]` members of the primary
/// geometry's bounding-box covering column.
pub(super) fn covering_leaves(meta: &parquet::file::metadata::ParquetMetaData, geo: &Value) -> Option<[usize; 4]> {
    let descr = meta.file_metadata().schema_descr();
    let primary = geo["primary_column"].as_str().unwrap_or("geometry");
    let cov = &geo["columns"][primary]["covering"]["bbox"];
    let leaf = |k: &str| -> Option<usize> {
        let p: Vec<&str> = cov.get(k)?.as_array()?.iter().filter_map(Value::as_str).collect();
        (0..descr.num_columns()).find(|&i| descr.column(i).path().parts() == p.as_slice())
    };
    Some([leaf("xmin")?, leaf("ymin")?, leaf("xmax")?, leaf("ymax")?])
}

/// The bounding box `[min_x, min_y, max_x, max_y]` of each row group, from the statistics of the
/// covering column's `leaves`, native geospatial statistics on the primary geometry column, or
/// the statistics of a GeoArrow geometry's `x` and `y` coordinate columns (as GDAL 3.13.3 reads them).
/// Missing, non-finite and wrapped bounds cannot justify pruning and return `None`.
pub(super) fn group_bboxes(meta: &parquet::file::metadata::ParquetMetaData, leaves: Option<[usize; 4]>) -> Vec<Option<[f64; 4]>> {
    use parquet::file::statistics::Statistics as S;
    let geo = effective_geo(meta);
    let primary = geo["primary_column"].as_str().unwrap_or("geometry");
    let descr = meta.file_metadata().schema_descr();
    let geometry = (0..descr.num_columns()).find(|&i| descr.column(i).path().parts() == [primary]);
    // A GeoArrow geometry stored as separate coordinates: its `x` and `y` leaves, at any depth of
    // its lists. Interleaved coordinates (one leaf of x, y pairs) give no bounds.
    let geoarrow = !geo["columns"][primary]["encoding"].as_str().unwrap_or("WKB").eq_ignore_ascii_case("wkb");
    let coordinate = |name: &str| -> Vec<usize> {
        (0..descr.num_columns())
            .filter(|&i| {
                let column = descr.column(i);
                let parts = column.path().parts();
                geoarrow && parts.len() > 1 && parts[0] == primary && parts.last().is_some_and(|p| p == name)
            })
            .collect()
    };
    let (xs, ys) = (coordinate("x"), coordinate("y"));
    let usable = |b: &[f64; 4]| b.iter().all(|v| v.is_finite()) && b[0] <= b[2] && b[1] <= b[3];
    meta.row_groups()
        .iter()
        .map(|rg| {
            let stat = |leaf: usize, max: bool| -> Option<f64> {
                match rg.column(leaf).statistics()? {
                    S::Double(s) => if max { s.max_opt() } else { s.min_opt() }.copied(),
                    S::Float(s) => if max { s.max_opt() } else { s.min_opt() }.map(|v| *v as f64),
                    _ => None,
                }
            };
            let covering = leaves.and_then(|l| Some([stat(l[0], false)?, stat(l[1], false)?, stat(l[2], true)?, stat(l[3], true)?]));
            // The extent of the coordinate leaves `ls`: every one needs statistics.
            let extent = |ls: &[usize]| -> Option<(f64, f64)> {
                let (lo, hi) = ls
                    .iter()
                    .try_fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &l| Some((lo.min(stat(l, false)?), hi.max(stat(l, true)?))))?;
                (!ls.is_empty()).then_some((lo, hi))
            };
            covering
                .filter(usable)
                .or_else(|| {
                    let bbox = rg.column(geometry?).geo_statistics()?.bounding_box()?;
                    Some([bbox.get_xmin(), bbox.get_ymin(), bbox.get_xmax(), bbox.get_ymax()])
                })
                .filter(usable)
                .or_else(|| {
                    let ((x0, x1), (y0, y1)) = (extent(&xs)?, extent(&ys)?);
                    Some([x0, y0, x1, y1])
                })
                .filter(usable)
        })
        .collect()
}

/// Reads a file whose bytes the caller fetches: the rows of some row groups whose bounding box
/// intersects `bbox`, with the fields `columns` names (all by default; see
/// [`crate::stream::FeatureReader::select_fields`]), fetching only the column chunks needed.
pub(crate) fn read_sparse(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> Result<Layer> {
    let prefetch = |ranges: &[(u64, u64)]| -> Result<()> { Ok(file.prefetch(ranges)?) };
    ParquetStream::open(|| Ok(file.clone()), name, row_groups, bbox, 65536, Some(&prefetch), columns)?.read_all()
}

/// As [`read_sparse`], with the CRS reduced to the EPSG code the file's `crs` names, without the
/// CRS engine.
pub(crate) fn read_sparse_epsg_only(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> Result<Layer> {
    open_sparse_epsg_only(file, name, row_groups, bbox, 65536, columns)?.read_all()
}

/// As [`read_sparse_epsg_only`], without reading the rows: the stream gives them a record batch
/// at a time (`ParquetStream::next_batch`), once the bytes of every column chunk it reads are
/// fetched, which opening it announces. A batch has `batch_size` rows at most.
pub(crate) fn open_sparse_epsg_only(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    batch_size: usize,
    columns: Option<&[String]>,
) -> Result<ParquetStream> {
    let prefetch = |ranges: &[(u64, u64)]| -> Result<()> { Ok(file.prefetch(ranges)?) };
    ParquetStream::open_with::<false, _>(|| Ok(file.clone()), name, row_groups, bbox, batch_size, Some(&prefetch), columns, false)
}

/// Announces the byte ranges about to be read, to readers whose bytes the caller fetches.
type Prefetch<'a> = Option<crate::sparse::Prefetch<'a>>;

/// Parses a file whose bytes `open` gives (once, or twice with a filter): the rows of
/// `row_groups` (all by default) that intersect `bbox`.
fn parse_source<R: parquet::file::reader::ChunkReader + 'static>(
    open: impl Fn() -> Result<R>,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    prefetch: Prefetch<'_>,
) -> Result<Layer> {
    ParquetStream::open(open, name, row_groups, bbox, 65536, prefetch, None)?.read_all()
}

/// The most bytes at the end of a remote file its open fetches in one request once it knows the
/// file's length: 512 KiB, DataFusion's default `metadata_size_hint`, or 8 blocks when blocks are
/// smaller than 64 KiB, and at most half the cache. They hold the footer's last 8 bytes, its
/// metadata and, before them, the page index, which would otherwise take a request each, one
/// after another. The read is rounded in to whole blocks, its last block always read: up to
/// 512 KiB of the default 64 KiB blocks, the last block alone with blocks of 512 KiB or more.
#[cfg(remote)]
const REMOTE_FOOTER_BYTES: u64 = 512 << 10;

/// Opens a remote file to be read by range requests, its footer fetched with the open (see
/// [`REMOTE_FOOTER_BYTES`]), and the prefetcher that announces the byte ranges of the row groups
/// to its block cache ahead of the windows that decode them, at most half the cache at a time
/// (see [`GroupWindows::next`]). The ranges are the column chunks a read decodes, so the bytes
/// between them are not fetched with them ([`crate::http::RangeReader::prefetch_only`]), except
/// over a link whose round trip is [`UNSPLIT_ROUNDS_FROM`] or more: there each run is fetched in
/// one request, those bytes with it. Any other bytes are fetched as it reads them.
#[cfg(remote)]
pub(crate) fn open_remote_file(remote: &crate::http::Remote) -> Result<(crate::http::RangeReader, Prefetcher)> {
    let options = crate::http::HttpOptions::from_env();
    let budget = (options.cache_size / 2).max(1);
    let block = options.block_size.max(1);
    let footer = REMOTE_FOOTER_BYTES.min(block.saturating_mul(8)).min(budget);
    // `TERRIO_HTTP_MULTIRANGE` (or GDAL's option) set to a value it knows: its choice, whatever
    // the link.
    let multirange_set = crate::http::HttpOptions::multirange().is_some();
    let file = crate::http::RangeReader::open_with(remote, options)?;
    if !multirange_set {
        file.unsplit_from(UNSPLIT_ROUNDS_FROM);
    }
    let len = file.len();
    if len > 0 {
        let start = len.saturating_sub(footer).div_ceil(block).saturating_mul(block).min((len - 1) / block * block);
        // The footer's own reads fetch what a failed read would have, and report any error.
        let _ = file.prefetch(&[(start, len - start)]);
    }
    let prefetcher = file.clone();
    let prefetch: Prefetcher = (Box::new(move |ranges: &[(u64, u64)]| Ok(prefetcher.prefetch_only(ranges)?)), budget);
    Ok((file, prefetch))
}

/// The round trip from which a remote file's read-ahead rounds are fetched a request a run rather
/// than split into up to 8 pieces fetched in parallel (see [`open_remote_file`]), unless
/// `TERRIO_HTTP_MULTIRANGE` chooses. On a slow link a round waits for its slowest piece, and a
/// piece stalled with many connections in flight costs seconds: from AWS S3 (shortest response
/// 191 ms), a whole read of a 98 MB file took 17% less time unsplit. On a link whose bandwidth
/// bounds the read, the bytes between the column chunks a request a run fetches cost more than
/// the round trips the split pieces save: unsplit, a simulated 120 ms, 50 Mbit/s link read the
/// file 4% slower, and the matrix's 20 ms link 4% slower read as `SERIAL`. The round trip is taken
/// as the shortest time to a response's headers for the file
/// ([`crate::http::RangeReader::unsplit_from`]).
#[cfg(remote)]
const UNSPLIT_ROUNDS_FROM: std::time::Duration = std::time::Duration::from_millis(150);

/// A remote GeoParquet file (a URL whose file name ends in `.parquet` or `.geoparquet`) opened to
/// be read by range requests: its footer, the covering column of the row groups a filter keeps,
/// then the column chunks of the row groups, fetched in parallel through the block cache ahead of
/// the windows that decode them, at most half the cache at a time. `None` for other paths.
#[cfg(remote)]
pub(crate) fn open_remote(path: &str, bbox: Option<(f64, f64, f64, f64)>, batch_size: usize) -> Result<Option<ParquetStream>> {
    let location = crate::vfs::Location::parse(path);
    let Some(remote) = location.remote() else { return Ok(None) };
    let file_name = location.file_name();
    if crate::formats::VectorDriver::for_extension(&file_name) != Some(crate::formats::VectorDriver::Parquet) {
        return Ok(None);
    }
    crate::formats::check_driver_allowed("Parquet", path, crate::formats::Kind::Vector)?;
    let (file, remote_prefetch) = open_remote_file(&remote)?;
    let name = std::path::Path::new(&file_name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer").to_string();
    // The covering column of the row groups a filter keeps is fetched at once, when the stream
    // opens; their data chunks are announced as batches are asked for (`with_prefetcher`), not
    // at the open, which would fetch up to half the cache before a batch is asked for.
    let covering_pass = std::cell::Cell::new(bbox.is_some());
    let prefetch = |ranges: &[(u64, u64)]| -> Result<()> {
        if covering_pass.replace(false) {
            file.prefetch(ranges)?;
        }
        Ok(())
    };
    let stream = ParquetStream::open_with::<true, _>(|| Ok(file.clone()), &name, None, bbox, batch_size, Some(&prefetch), None, true)?;
    Ok(Some(stream.with_prefetcher(remote_prefetch)))
}

/// The features of a GeoParquet file, read a record batch at a time.
pub(crate) struct ParquetStream {
    /// The layer, without its features.
    pub layer: Layer,
    /// The row groups, decoded in parallel a window at a time.
    windows: GroupWindows,
    columns: Vec<Column>,
    geom_index: Option<usize>,
    encoding: String,
    fids: Option<Vec<u64>>,
    fid: u64,
    /// A filter whose rows were picked by bounding box: the features kept must also intersect it
    /// by their geometry, as GDAL 3.13.3 tests it.
    geometry_rect: Option<(f64, f64, f64, f64)>,
    /// The features are handed out without the geometry that `geometry_rect` tested.
    drop_geometry: bool,
    meta: Arc<parquet::file::metadata::ParquetMetaData>,
    /// The columns decoded (all by default; see [`Self::select_columns`]), and the file's
    /// top-level columns a decoded batch holds, in order, when not all.
    mask: Arc<std::sync::Mutex<ProjectionMask>>,
    roots: Option<Vec<usize>>,
    file_schema: Arc<Schema>,
    read_columns: ReadColumns,
    /// The columns kept for the writer (see [`Self::store_columns`]), whether each field's values
    /// are read too, and the bytes kept for each feature of the last batch.
    stored: Option<(StoredColumns, Vec<bool>)>,
    stored_bytes: usize,
}

impl ParquetStream {
    /// Opens a file whose bytes `open` gives (once, or twice with a filter), to read the rows of
    /// `row_groups` (all by default) that intersect `bbox` in batches of `batch_size` rows, with
    /// the fields `columns` names (all by default; see [`Self::select_columns`]). `prefetch`,
    /// when given, is told the byte ranges about to be read.
    pub(crate) fn open<R: parquet::file::reader::ChunkReader + 'static>(
        open: impl Fn() -> Result<R>,
        name: &str,
        row_groups: Option<&[usize]>,
        bbox: Option<(f64, f64, f64, f64)>,
        batch_size: usize,
        prefetch: Prefetch<'_>,
        columns: Option<&[String]>,
    ) -> Result<Self> {
        // Bytes the caller fetches are announced by whole column chunks: the page index would only
        // be one more read.
        Self::open_with::<true, R>(open, name, row_groups, bbox, batch_size, prefetch, columns, prefetch.is_none())
    }

    /// As [`Self::open`], with the layer's CRS resolved by the CRS engine (`ENGINE`), or reduced
    /// to the EPSG code the file's `crs` names (see [`epsg_only_crs`]). The choice is made at
    /// compile time, so a build that only opens files without the engine leaves it out. With
    /// `page_index`, a read with a filter loads the file's offset index, when it has a sound one, to
    /// skip the pages without a row in the rectangle.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with<const ENGINE: bool, R: parquet::file::reader::ChunkReader + 'static>(
        open: impl Fn() -> Result<R>,
        name: &str,
        row_groups: Option<&[usize]>,
        bbox: Option<(f64, f64, f64, f64)>,
        batch_size: usize,
        prefetch: Prefetch<'_>,
        columns: Option<&[String]>,
        page_index: bool,
    ) -> Result<Self> {
        let bbox = bbox.map(super::corners_extent);
        let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("Parquet: {e}"));
        let input = SharedInput(Arc::new(open()?));
        let builder = ParquetRecordBatchReaderBuilder::try_new(input.clone()).map_err(|e| err(&e))?;
        let num_groups = builder.metadata().num_row_groups();
        if let Some(g) = row_groups.and_then(|g| g.iter().find(|&&g| g >= num_groups)) {
            return Err(Error::InvalidArgument(format!("no row group {g}: the file has {num_groups}")));
        }
        let geo = effective_geo(builder.metadata());
        let schema = builder.schema().clone();
        let primary = geo["primary_column"].as_str().unwrap_or("geometry").to_string();
        let col = &geo["columns"][&primary];
        let encoding = geo_encoding(col);

        // Columns that are not attributes: the geometry columns and the covering columns.
        let mut hidden: Vec<String> = geo["columns"].as_object().map(|c| c.keys().cloned().collect()).unwrap_or_default();
        if let Some(cov) = col["covering"]["bbox"].as_object() {
            hidden.extend(cov.values().filter_map(|p| p.get(0)?.as_str().map(str::to_string)));
        }
        let geom_index = schema.fields().iter().position(|f| f.name() == &primary && !geo.is_null());

        let mut layer = Layer::new(name);
        let mut fields = Vec::new();
        let mut definitions = Vec::new();
        for (i, f) in schema.fields().iter().enumerate() {
            if !hidden.contains(f.name()) {
                add_columns(&mut definitions, &mut fields, vec![i], f.name().clone(), f.data_type());
            }
        }

        for field in super::unique_field_defs(definitions) {
            layer.add_field(field);
        }

        // The covering column's members, by top-level column and member index.
        let covering: Option<[(usize, usize); 4]> = (|| {
            let cov = col["covering"]["bbox"].as_object()?;
            let member = |k: &str| -> Option<(usize, usize)> {
                let p = cov.get(k)?.as_array()?;
                let (c, m) = (p.first()?.as_str()?, p.get(1)?.as_str()?);
                let ci = schema.fields().iter().position(|f| f.name() == c)?;
                let DataType::Struct(members) = schema.field(ci).data_type() else { return None };
                Some((ci, members.iter().position(|f| f.name() == m)?))
            };
            Some([member("xmin")?, member("ymin")?, member("xmax")?, member("ymax")?])
        })();

        // With a filter: the row groups whose statistics overlap it, then the rows that do.
        let mut row_selection = None;
        let mut fids: Option<Vec<u64>> = None;
        let mut meta = builder.metadata().clone();
        let mut groups: Vec<usize> = match row_groups {
            Some(g) => {
                let mut g = g.to_vec();
                g.sort_unstable();
                g.dedup();
                g
            }
            None => (0..num_groups).collect(),
        };
        let is_non_planar = col["edges"].as_str().is_some_and(|e| !e.eq_ignore_ascii_case("planar"));
        // Non-planar (spherical / Geography) edges can bow outside planar vertex bounds, so skip
        // planar row-group pruning and row filtering (returning a conservative superset).
        if let Some(rect) = bbox.filter(|_| !is_non_planar) {
            let (kept_groups, selected, kept) =
                select_rows(&builder, SharedInput(Arc::new(open()?)), covering, geom_index, &encoding, rect, &groups, prefetch)?;
            groups = kept_groups;
            if page_index && !groups.is_empty() {
                meta = with_offset_index(meta, &input, &groups);
            }
            row_selection = Some(selected);
            fids = Some(kept);
        } else if row_groups.is_some() {
            // Feature ids stay the row numbers in the file.
            let mut first = Vec::with_capacity(num_groups);
            let mut n = 0u64;
            for rg in meta.row_groups() {
                first.push(n);
                n += rg.num_rows() as u64;
            }
            fids = Some(groups.iter().flat_map(|&g| first[g]..first[g] + meta.row_group(g).num_rows() as u64).collect());
        }
        // Each row group with its rows of the selection, which runs over the groups kept.
        let mut selection = row_selection;
        let queue: Vec<_> =
            groups.iter().map(|&g| (g, selection.as_mut().map(|s| s.split_off(meta.row_group(g).num_rows() as usize)))).collect();
        let arrow_meta = ArrowReaderMetadata::try_new(meta.clone(), Default::default()).map_err(|e| err(&e))?;
        let (file_schema, batch_size) = (schema.clone(), batch_size.max(1));
        let (window_meta, mask) = (meta.clone(), Arc::new(std::sync::Mutex::new(ProjectionMask::all())));
        let decode_mask = mask.clone();
        let (filter_input, filter_meta, filter_schema) = (input.clone(), meta.clone(), file_schema.clone());
        let read_columns: ReadColumns = Arc::new(move |g, mask| {
            geoparquet_zstd::reader(filter_input.clone(), &filter_meta, &filter_schema, mask, vec![g], None, batch_size)
                .map_err(|e| perr(&e))
        });
        let decode: DecodeGroup = Box::new(move |g, selection| {
            let mask = decode_mask.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let reader = if geoparquet_zstd::has_zstd(&meta, &[g], &mask) {
                geoparquet_zstd::reader(input.clone(), &meta, &file_schema, mask, vec![g], selection, batch_size)
            } else {
                let mut b = ParquetRecordBatchReaderBuilder::new_with_metadata(input.clone(), arrow_meta.clone())
                    .with_row_groups(vec![g])
                    .with_projection(mask)
                    .with_batch_size(batch_size);
                if let Some(selection) = selection {
                    b = b.with_row_selection(selection);
                }
                b.build()
            }
            .map_err(|e| perr(&e))?;
            reader.collect::<std::result::Result<Vec<_>, _>>().map_err(|e| perr(&e))
        });
        let windows = GroupWindows::new(queue, decode, &window_meta, &ProjectionMask::all(), None);

        match col.get("crs") {
            _ if geo.is_null() => {}
            None => layer.set_crs_epsg(Some(4326)),
            Some(crs) if ENGINE => apply_crs(&mut layer, crs),
            Some(crs) => layer.set_crs_epsg(epsg_only_crs(crs)),
        }
        if let Some(types) = col["geometry_types"].as_array() {
            let types: Vec<&str> = types
                .iter()
                .filter_map(Value::as_str)
                .map(|t| t.strip_suffix(" ZM").or_else(|| t.strip_suffix(" Z")).or_else(|| t.strip_suffix(" M")).unwrap_or(t))
                .collect();
            layer.geom_type = declared_type(&types);
        }
        let mut stream = Self {
            layer,
            windows,
            columns: fields,
            geom_index,
            encoding,
            fids,
            fid: 0,
            geometry_rect: (!is_non_planar).then_some(bbox).flatten(),
            drop_geometry: false,
            meta: window_meta,
            mask,
            roots: None,
            file_schema: schema,
            read_columns,
            stored: None,
            stored_bytes: 0,
        };
        if let Some(names) = columns {
            stream.select_columns(&crate::stream::field_indices(&stream.layer.schema, names)?)?;
        } else {
            // A column that is no output (the covering column, another geometry column) is
            // neither announced nor decoded: only the fields' and the geometry's are.
            let outputs: std::collections::BTreeSet<usize> = stream.columns.iter().map(|c| c.path[0]).chain(stream.geom_index).collect();
            if outputs.len() < stream.file_schema.fields().len() {
                stream.select_columns(&(0..stream.columns.len()).collect::<Vec<_>>())?;
            }
        }
        // The OGR types of the list fields read, for the dataset (see
        // `geojson::with_list_types`).
        let lists: Vec<_> =
            stream.layer.schema.fields().iter().zip(&stream.columns).filter_map(|(f, c)| Some((f.name.clone(), c.list?))).collect();
        if !lists.is_empty() {
            super::geojson::declare_list_types(&stream.layer.name, lists);
        }
        if let Some(p) = prefetch {
            p(&stream.windows.ranges_left())?;
        }
        Ok(stream)
    }

    /// Reads only the columns under the schema roots `roots` (sorted, deduplicated) from now on:
    /// the prefetcher announces their chunks only, and the decoder reads them only. An empty
    /// `roots` changes nothing. `false`, changing nothing, when batches decoded with other
    /// columns are held.
    fn read_roots(&mut self, roots: Vec<usize>) -> bool {
        if roots.is_empty() {
            return true;
        }
        let mask = ProjectionMask::roots(self.meta.file_metadata().schema_descr(), roots.iter().copied());
        if !self.windows.set_mask(&self.meta, &mask) {
            return false;
        }
        *self.mask.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = mask;
        self.roots = Some(roots);
        true
    }

    /// Reads only the fields `keep` (indices into the layer's fields, in the order kept) and the
    /// geometry: the columns that hold them are the only ones fetched and decoded. `false`,
    /// changing nothing, when batches decoded with other columns are held.
    pub(crate) fn select_columns(&mut self, keep: &[usize]) -> Result<bool> {
        let mut roots: Vec<usize> = keep.iter().map(|&i| self.columns[i].path[0]).chain(self.geom_index).collect();
        roots.sort_unstable();
        roots.dedup();
        // Without a geometry or a field to read, the columns read stay as they are, none kept.
        if !self.read_roots(roots) {
            return Ok(false);
        }
        self.columns = keep.iter().map(|&i| self.columns[i].clone()).collect();
        let fields = std::mem::replace(&mut self.layer.schema, crate::vector::Schema::new());
        for &i in keep {
            self.layer.schema.add_field(fields.fields()[i].clone());
        }
        Ok(true)
    }

    /// Reads no geometry from now on: the features have none. Without a bounding-box filter the
    /// geometry column (and the covering column) is neither fetched nor decoded, only the fields'
    /// columns; with one, the geometry is read to test the rows and then dropped. With no field
    /// to read, the smallest other column is read to count the rows (the geometry only in a file
    /// that has no other). `false`, changing nothing, when batches decoded with other columns are
    /// held.
    pub(crate) fn skip_geometry(&mut self) -> Result<bool> {
        if self.geom_index.is_none() {
            return Ok(true);
        }
        // A bounding-box filter tests the geometry of the rows it picks: it is read, then dropped.
        let tested = self.geometry_rect.is_some();
        let mut roots: Vec<usize> = self.columns.iter().map(|c| c.path[0]).chain(self.geom_index.filter(|_| tested)).collect();
        roots.sort_unstable();
        roots.dedup();
        if roots.is_empty() {
            // The rows still have to be counted: by the column whose chunks are the smallest.
            let descr = self.meta.file_metadata().schema_descr();
            let size = |root: usize| -> i64 {
                self.meta
                    .row_groups()
                    .iter()
                    .flat_map(|g| g.columns().iter().enumerate())
                    .filter(|(leaf, _)| descr.get_column_root_idx(*leaf) == root)
                    .map(|(_, c)| c.compressed_size())
                    .sum()
            };
            roots.extend((0..self.file_schema.fields().len()).filter(|&r| Some(r) != self.geom_index).min_by_key(|&r| size(r)));
        }
        if !self.read_roots(roots) {
            return Ok(false);
        }
        if tested {
            self.drop_geometry = true;
        } else {
            self.geom_index = None;
        }
        Ok(true)
    }

    /// The column of the file, or member of a struct, that holds the layer's field `field`.
    pub(crate) fn column(&self, field: usize) -> Option<&Field> {
        let (root, members) = self.columns.get(field)?.path.split_first()?;
        members.iter().try_fold(self.file_schema.fields().get(*root)?.as_ref(), |field, &member| match field.data_type() {
            DataType::Struct(members) => members.get(member).map(AsRef::as_ref),
            _ => None,
        })
    }

    /// Keeps the columns of the fields `written` (indices into the layer's fields, with the names
    /// they are written under) as the file stores them, for a GeoParquet writer with `options` to
    /// write them so. With `whole_structs`, for a layer whose fields are all written, a struct is one
    /// column, as GDAL 3.13.3 writes it, unless one of the fields given, written beside those of the
    /// layer, has its name; otherwise each member is a column. The features read from
    /// now on have the values of the fields `used` only, the others null. `None`, changing nothing,
    /// when Parquet cannot store one of the columns or a feature was read.
    pub(crate) fn store_columns(
        &mut self,
        used: &[usize],
        written: &[(usize, String)],
        whole_structs: Option<&[FieldDef]>,
        options: &ParquetOptions,
    ) -> Option<StoredColumns> {
        if self.fid != 0 {
            return None;
        }
        let covering = options.covering_name();
        // Two columns of one name make a file that readers cannot use: avoid reserved geometry and
        // covering names, empty names, duplicate roots in the source schema, and any root name that
        // collides with another output column (such as a flattened member of a split struct).
        let taken = |name: &str| {
            name.is_empty()
                || name == options.geometry_name
                || Some(name) == covering.as_deref()
                || self.file_schema.fields().iter().filter(|f| f.name() == name).count() > 1
        };
        fn struct_leaves(dt: &DataType) -> usize {
            match dt {
                DataType::Struct(fields) => fields.iter().map(|f| struct_leaves(f.data_type())).sum(),
                _ => 1,
            }
        }
        let path = |field: &(usize, String)| &self.columns[field.0].path;
        let chunks: Vec<&[(usize, String)]> = written.chunk_by(|a, b| whole_structs.is_some() && path(a)[0] == path(b)[0]).collect();
        let roots: Vec<&Field> =
            chunks.iter().map(|c| self.file_schema.fields().get(path(&c[0])[0]).map(AsRef::as_ref)).collect::<Option<_>>()?;
        let mut whole: Vec<bool> = chunks
            .iter()
            .zip(&roots)
            .map(|(c, r)| {
                whole_structs.is_some_and(|beside| !beside.iter().any(|f| f.name.eq_ignore_ascii_case(r.name())))
                    && path(&c[0]).len() > 1
                    && c.len() == struct_leaves(r.data_type())
                    && !taken(r.name())
            })
            .collect();
        // If a struct falls back to flattened members (or another column emits its root name), any
        // struct whose root name collides with those emitted names also stays split into members.
        loop {
            let mut changed = false;
            for i in 0..chunks.len() {
                if !whole[i] {
                    continue;
                }
                let name = roots[i].name();
                let collides = (0..chunks.len())
                    .any(|j| j != i && if whole[j] { roots[j].name() == name } else { chunks[j].iter().any(|(_, n)| n == name) });
                if collides {
                    whole[i] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut stored = Vec::new();
        for ((fields, root), keep_whole) in chunks.into_iter().zip(roots).zip(whole) {
            if keep_whole {
                stored.push((path(&fields[0])[..1].to_vec(), root.clone().with_nullable(true)));
                continue;
            }
            for spec in fields {
                let field = self.column(spec.0)?;
                stored.push((path(spec).clone(), field.clone().with_name(&spec.1).with_nullable(true)));
            }
        }
        let stored = StoredColumns::new(stored)?;
        self.stored = Some((stored.clone(), (0..self.columns.len()).map(|i| used.contains(&i)).collect()));
        Some(stored)
    }

    /// The bytes [`Self::store_columns`] keeps for each feature of the last batch.
    pub(crate) fn stored_bytes(&self) -> usize {
        self.stored_bytes
    }

    /// Planar bounds from `geo` metadata or Parquet geospatial statistics across all non-empty row
    /// groups, when available and unfiltered.
    pub(crate) fn stored_extent(&self) -> crate::stream::StoredExtent {
        use crate::stream::StoredExtent;
        // `self.fids` is set both by spatial selection and by `filter_attributes`.
        if self.geometry_rect.is_some() || self.fids.is_some() || self.fid != 0 || self.drop_geometry {
            return StoredExtent::Unknown;
        }
        if self.geom_index.is_none() || self.meta.file_metadata().num_rows() == 0 {
            return StoredExtent::Empty;
        }
        let geo = effective_geo(&self.meta);
        let primary = geo["primary_column"].as_str().unwrap_or("geometry");
        let col = &geo["columns"][primary];
        if col["edges"].as_str().is_some_and(|e| !e.eq_ignore_ascii_case("planar")) {
            return StoredExtent::Unknown;
        }
        if let Some(arr) = col["bbox"].as_array() {
            let bounds = match arr.as_slice() {
                [x0, y0, x1, y1] => Some((x0.as_f64(), y0.as_f64(), x1.as_f64(), y1.as_f64())),
                [x0, y0, _, x1, y1, _] | [x0, y0, _, _, x1, y1, _, _] => Some((x0.as_f64(), y0.as_f64(), x1.as_f64(), y1.as_f64())),
                _ => None,
            };
            if let Some((Some(x0), Some(y0), Some(x1), Some(y1))) = bounds
                && [x0, y0, x1, y1].iter().all(|v| v.is_finite())
                && x0 <= x1
                && y0 <= y1
            {
                return StoredExtent::Bounds((x0, y0, x1, y1));
            }
        }
        let encoding = col["encoding"].as_str().unwrap_or("WKB");
        if !encoding.eq_ignore_ascii_case("WKB") {
            return StoredExtent::Unknown;
        }
        let descr = self.meta.file_metadata().schema_descr();
        let mut geom_leaves = (0..descr.num_columns()).filter(|&i| descr.column(i).path().parts() == [primary]);
        let (Some(geom_leaf), None) = (geom_leaves.next(), geom_leaves.next()) else {
            return StoredExtent::Unknown;
        };
        let mut combined: Option<(f64, f64, f64, f64)> = None;
        let mut saw_non_empty = false;
        for rg in self.meta.row_groups() {
            let num_rows = rg.num_rows();
            if num_rows == 0 {
                continue;
            }
            let col_meta = rg.column(geom_leaf);
            if col_meta.statistics().and_then(|s| s.null_count_opt()) == Some(num_rows as u64) {
                continue;
            }
            saw_non_empty = true;
            let Some(bbox) = col_meta.geo_statistics().and_then(|g| g.bounding_box()) else {
                return StoredExtent::Unknown;
            };
            let b = [bbox.get_xmin(), bbox.get_ymin(), bbox.get_xmax(), bbox.get_ymax()];
            if !b.iter().all(|v| v.is_finite()) || b[0] > b[2] || b[1] > b[3] {
                return StoredExtent::Unknown;
            }
            combined = Some(match combined {
                None => (b[0], b[1], b[2], b[3]),
                Some((ax0, ay0, ax1, ay1)) => (ax0.min(b[0]), ay0.min(b[1]), ax1.max(b[2]), ay1.max(b[3])),
            });
        }
        if !saw_non_empty {
            return StoredExtent::Empty;
        }
        combined.map_or(StoredExtent::Unknown, StoredExtent::Bounds)
    }

    /// The layer with all its features.
    pub(crate) fn read_all(mut self) -> Result<Layer> {
        let mut layer = std::mem::replace(&mut self.layer, Layer::new(""));
        while let Some(batch) = self.next_batch()? {
            layer.features.extend(batch);
        }
        Ok(layer)
    }

    /// Announces the column chunks of the row groups to `prefetch` ahead of the windows that
    /// decode them (a remote file's block cache, which fetches them in parallel requests).
    pub(crate) fn with_prefetcher(mut self, prefetch: Prefetcher) -> Self {
        self.windows.set_prefetcher(prefetch);
        self
    }

    /// The features of the next record batch, decoded in parallel; `None` at the end.
    pub(crate) fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        loop {
            let Some(features) = self.next_decoded()? else { return Ok(None) };
            if !features.is_empty() {
                return Ok(Some(features));
            }
        }
    }

    fn next_decoded(&mut self) -> Result<Option<Vec<Feature>>> {
        let Some(batch) = self.windows.next()? else { return Ok(None) };
        if let Some(fids) = &mut self.fids {
            fids.extend(self.windows.take_fids());
        }
        // the position in the batch of a top-level column of the file
        let at = |root: usize| self.roots.as_ref().map_or(root, |r| r.binary_search(&root).unwrap_or_default());
        let geoms = self.geom_index.map(|i| batch.column(at(i)).clone());
        let array = |path: &[usize]| {
            let mut path = path.to_vec();
            path[0] = at(path[0]);
            nested(&batch, &path)
        };
        let arrays: Vec<NestedArray> = self.columns.iter().map(|c| array(&c.path)).collect();
        let (columns, encoding, fids, first) = (&self.columns, self.encoding.as_str(), &self.fids, self.fid);
        let rect = self.geometry_rect.filter(|_| self.geom_index.is_some());
        let drop_geometry = self.drop_geometry;
        let read = self.stored.as_ref().map(|(_, read)| read.as_slice());
        let features: Vec<Option<Feature>> = crate::par::map_range(batch.num_rows(), |row| {
            // As GDAL 3.13.3's filter: a Float32 covering can touch a rectangle that its geometry
            // does not, and a bounding box one that the geometry does not intersect. For WKB, test
            // the raw bytes iteratively so collections deeper than the recursive decoder's limit
            // are not turned into spatial rejections.
            let geometry = if let Some(rect) = rect {
                if encoding == "wkb" {
                    let ok =
                        geoms.as_ref().and_then(|g| blob(g.as_ref(), row)).is_some_and(|b| super::geoparquet_arrow::wkb_meets(b, rect));
                    if !ok {
                        return None;
                    }
                    if drop_geometry { None } else { geoms.as_ref().and_then(|g| geometry(g.as_ref(), row, encoding)) }
                } else {
                    let decoded = geoms.as_ref().and_then(|g| geometry(g.as_ref(), row, encoding));
                    if !decoded.as_ref().is_some_and(|g| geometry_meets(g, rect)) {
                        return None;
                    }
                    if drop_geometry { None } else { decoded }
                }
            } else if drop_geometry {
                None
            } else {
                geoms.as_ref().and_then(|g| geometry(g.as_ref(), row, encoding))
            };
            let attributes = columns
                .iter()
                .zip(&arrays)
                .enumerate()
                .map(|(i, (c, a))| {
                    let unread = read.is_some_and(|read| !read[i]);
                    if unread || a.is_parent_null(row) { FieldValue::Null } else { column_value(c, a.array.as_ref(), row) }
                })
                .collect();
            let n = first + row as u64;
            let id = fids.as_ref().and_then(|f| f.get(n as usize).copied()).unwrap_or(n);
            Some(Feature { fid: id, geometry, attributes })
        });
        if let Some((stored, _)) = &self.stored {
            let kept: Vec<NestedArray> = stored.paths().map(array).collect();
            self.stored_bytes = stored.push(&features, &kept)?;
        }
        self.fid += batch.num_rows() as u64;
        // Where they are: `flatten` would copy them to a second list.
        #[allow(clippy::filter_map_identity)]
        let features = features.into_iter().filter_map(|f| f).collect();
        Ok(Some(features))
    }
}

/// Sets a layer's CRS from a GeoParquet or GeoArrow `crs` value: PROJJSON, or a string PROJ
/// understands (an authority code, WKT or a PROJ string). `null` leaves the CRS unknown.
pub(crate) fn apply_crs(layer: &mut Layer, crs: &Value) {
    match crs {
        Value::Null => {}
        Value::String(s) => {
            if let Ok(s) = SpatialRef::parse_literal(s) {
                s.apply_to_layer(layer);
            }
        }
        crs => match projjson_epsg(crs) {
            Some(code) => match SpatialRef::from_epsg(code) {
                Ok(s) => s.apply_to_layer(layer),
                Err(_) => layer.set_crs_epsg(Some(code)),
            },
            // A CRS without an EPSG code: through WKT.
            None => {
                // WKT built from PROJJSON, whose names keep a NUL JSON gives (`\u0000`): its
                // names cut there (`wkt_for_files`), so the WKT reads whole.
                if let Some(wkt) = super::projjson::to_wkt1(crs) {
                    SpatialRef::from_wkt(&terrio_crs::wkt_for_files(&wkt)).apply_to_layer(layer);
                }
            }
        },
    }
}

/// Whether a geometry meets the rectangle, as GDAL 3.13.3's spatial filter tests it: a geometry
/// whose bounding box lies inside the rectangle does, one whose box does not meet it does not,
/// and one whose box crosses the rectangle's edge does when it intersects it. The exact test
/// takes the rectangle's infinite sides at the geometry's own box, which a ring cannot hold.
pub(super) fn geometry_meets(g: &Geometry, (x0, y0, x1, y1): (f64, f64, f64, f64)) -> bool {
    let Some(b) = g.bbox() else { return false };
    if b.max_x < x0 || b.min_x > x1 || b.max_y < y0 || b.min_y > y1 {
        return false;
    }
    if b.min_x >= x0 && b.max_x <= x1 && b.min_y >= y0 && b.max_y <= y1 {
        return true;
    }
    let finite = |v: f64, at: f64| if v.is_finite() { v } else { at };
    crate::ops::vector_filter::SpatialFilter::rect((finite(x0, b.min_x), finite(y0, b.min_y), finite(x1, b.max_x), finite(y1, b.max_y)))
        .intersects(g)
}

/// `meta` with the file's offset index, which tells where each page of a column chunk is: `meta` as
/// it is when the file has none, or one that cannot be read or does not describe the chunks of
/// `groups`. The chunks are read whole then, as the index is only there to read less.
pub(super) fn with_offset_index<T: parquet::file::reader::ChunkReader>(
    meta: Arc<ParquetMetaData>,
    input: &T,
    groups: &[usize],
) -> Arc<ParquetMetaData> {
    if groups.iter().all(|&g| meta.row_group(g).columns().iter().all(|c| c.offset_index_offset().is_none())) {
        return meta;
    }
    let mut reader = ParquetMetaDataReader::new_with_metadata(meta.as_ref().clone()).with_offset_index_policy(PageIndexPolicy::Optional);
    let Ok(indexed) = reader.read_page_indexes(input).and_then(|()| reader.finish()) else { return meta };
    let sound = groups.iter().all(|&g| {
        let index = indexed.page_index_for_row_group(g);
        let rows = indexed.row_group(g).num_rows();
        indexed.row_group(g).columns().iter().enumerate().all(|(leaf, chunk)| {
            let (start, len) = chunk.byte_range();
            index.offset_index(leaf).map(|o| o.page_locations()).is_none_or(|pages| {
                super::geoparquet_arrow::pages_fill_chunk(pages, start, len)
                    && pages.first().is_some_and(|p| p.first_row_index == 0)
                    && pages.last().is_some_and(|p| p.first_row_index < rows)
                    && pages.is_sorted_by_key(|p| p.first_row_index)
            })
        })
    });
    if sound { Arc::new(indexed) } else { meta }
}

/// The row groups and rows a bounding-box filter keeps, with the file row numbers of the kept
/// rows. Row groups are kept when the statistics of the covering column overlap the rectangle
/// (or are missing); rows when their covering bounding box (or else their geometry's) does. This
/// is the first pass: [`ParquetStream::next_batch`] then keeps the features whose geometry
/// intersects the rectangle, as GDAL 3.13.3's filter does.
#[allow(clippy::type_complexity)]
#[allow(clippy::too_many_arguments)]
fn select_rows<T: parquet::file::reader::ChunkReader + 'static>(
    builder: &ParquetRecordBatchReaderBuilder<T>,
    input: T,
    covering: Option<[(usize, usize); 4]>,
    geom_index: Option<usize>,
    encoding: &str,
    rect: (f64, f64, f64, f64),
    allowed: &[usize],
    prefetch: Prefetch<'_>,
) -> Result<(Vec<usize>, parquet::arrow::arrow_reader::RowSelection, Vec<u64>)> {
    use parquet::arrow::arrow_reader::{RowSelection, RowSelector};
    let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("Parquet: {e}"));
    let meta = builder.metadata().clone();
    let descr = meta.file_metadata().schema_descr();
    let schema = builder.schema().clone();
    // The leaf (Parquet column) index of a covering member.
    let leaf = |(c, m): (usize, usize)| -> Option<usize> {
        let DataType::Struct(members) = schema.field(c).data_type() else { return None };
        let path = [schema.field(c).name().as_str(), members[m].name().as_str()];
        (0..descr.num_columns()).find(|&i| descr.column(i).path().parts() == path)
    };
    let leaves: Option<[usize; 4]> = covering.and_then(|cov| Some([leaf(cov[0])?, leaf(cov[1])?, leaf(cov[2])?, leaf(cov[3])?]));
    let bboxes = group_bboxes(&meta, leaves);
    let (fxmin, fymin, fxmax, fymax) = rect;
    let mut groups = Vec::new();
    let mut first_rows = Vec::new();
    let mut start = 0u64;
    for (rg, bbox) in bboxes.iter().enumerate() {
        let n = meta.row_group(rg).num_rows() as u64;
        let outside = bbox.is_some_and(|b| b[0] > fxmax || b[1] > fymax || b[2] < fxmin || b[3] < fymin);
        if !outside && allowed.binary_search(&rg).is_ok() {
            groups.push(rg);
            first_rows.push(start);
        }
        start += n;
    }
    // Read only the covering column (or the geometry) of those row groups to choose the rows.
    let mask = match (leaves, geom_index) {
        (Some(l), _) => ProjectionMask::leaves(descr, l),
        (None, Some(g)) => ProjectionMask::roots(descr, [g]),
        (None, None) => ProjectionMask::all(),
    };
    if let Some(p) = prefetch {
        let leaves: Vec<usize> = (0..descr.num_columns()).filter(|&i| mask.leaf_included(i)).collect();
        let ranges: Vec<(u64, u64)> = groups
            .iter()
            .flat_map(|&g| leaves.iter().map(|&l| (g, l)).collect::<Vec<_>>())
            .map(|(g, l)| meta.row_group(g).column(l).byte_range())
            .collect();
        p(&ranges)?;
    }
    let reader = if geoparquet_zstd::has_zstd(&meta, &groups, &mask) {
        geoparquet_zstd::reader(input, &meta, &schema, mask, groups.clone(), None, 65536)
    } else {
        let src = ParquetRecordBatchReaderBuilder::new_with_metadata(
            input,
            parquet::arrow::arrow_reader::ArrowReaderMetadata::try_new(meta.clone(), Default::default()).map_err(|e| err(&e))?,
        );
        src.with_row_groups(groups.clone()).with_projection(mask).with_batch_size(65536).build()
    }
    .map_err(|e| err(&e))?;
    let mut keep: Vec<bool> = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|e| err(&e))?;
        if leaves.is_some() {
            let s = batch.column(0).as_struct();
            let cov = covering.unwrap_or_default();
            let DataType::Struct(members) = schema.field(cov[0].0).data_type() else { continue };
            let col = |m: usize| s.column_by_name(members[m].name()).map(|a| f64_values(a.as_ref())).unwrap_or_default();
            let (x0, y0, x1, y1) = (col(cov[0].1), col(cov[1].1), col(cov[2].1), col(cov[3].1));
            for i in 0..batch.num_rows() {
                let null = s.is_null(i);
                keep.push(!null && x0[i] <= fxmax && x1[i] >= fxmin && y0[i] <= fymax && y1[i] >= fymin);
            }
        } else if geom_index.is_some() {
            let g = batch.column(0);
            for i in 0..batch.num_rows() {
                let b = geometry(g.as_ref(), i, encoding).and_then(|g| g.bbox());
                keep.push(b.is_some_and(|b| b.min_x <= fxmax && b.max_x >= fxmin && b.min_y <= fymax && b.max_y >= fymin));
            }
        } else {
            keep.extend(std::iter::repeat_n(true, batch.num_rows()));
        }
    }
    // Run-length selectors over the row groups with rows kept (the others are not read), and
    // the file row numbers of the kept rows.
    let mut selectors: Vec<RowSelector> = Vec::new();
    let mut kept = Vec::new();
    let mut kept_groups = Vec::new();
    let mut i = 0usize;
    for (g, &rg) in groups.iter().enumerate() {
        let n = meta.row_group(rg).num_rows() as usize;
        if !keep[i.min(keep.len())..(i + n).min(keep.len())].contains(&true) {
            i += n;
            continue;
        }
        kept_groups.push(rg);
        for r in 0..n {
            let k = keep.get(i).copied().unwrap_or(false);
            if k {
                kept.push(first_rows[g] + r as u64);
            }
            match selectors.last_mut() {
                Some(s) if s.skip != k => s.row_count += 1,
                _ => selectors.push(if k { RowSelector::select(1) } else { RowSelector::skip(1) }),
            }
            i += 1;
        }
    }
    Ok((kept_groups, RowSelection::from(selectors), kept))
}

/// Adds the fields of a column, flattening structs as GDAL does.
pub(crate) fn add_columns(definitions: &mut Vec<FieldDef>, columns: &mut Vec<Column>, path: Vec<usize>, name: String, t: &DataType) {
    if let DataType::Struct(fields) = t {
        for (i, f) in fields.iter().enumerate() {
            let mut p = path.clone();
            p.push(i);
            add_columns(definitions, columns, p, format!("{name}.{}", f.name()), f.data_type());
        }
        return;
    }
    let field_type = field_type(t);
    let mut def = FieldDef::new(name, field_type);
    // 64-bit integer columns are GDAL's Integer64 fields: they declare the width that keeps them
    // 64-bit when written.
    if matches!(t, DataType::Int64 | DataType::UInt32 | DataType::UInt64) {
        def.width = crate::ops::vector_schema::INTEGER64_WIDTH;
    }
    definitions.push(def);
    columns.push(Column { path, field_type, list: list_type(t) });
}

/// The OGR list type GDAL's Arrow-based drivers (Parquet, Arrow IPC) give a list column, checked
/// with GDAL 3.13.3's Parquet driver: a `List`, `LargeList` or `FixedSizeList` of booleans is an
/// `IntegerList` of the `Boolean` subtype; of 8, 16 or 32-bit integers (save unsigned 32-bit) an
/// `IntegerList`; of unsigned 32-bit or signed 64-bit integers an `Integer64List`; of unsigned 64-bit
/// integers, decimals or double-precision reals a `RealList`; of half or single-precision reals a
/// `RealList` of the `Float32` subtype; of strings a `StringList`. Other lists (of lists, structs,
/// binaries, dates, dictionaries) and list views stay JSON: GDAL makes JSON of the first two kinds
/// and a `StringList` of binaries, and leaves the others out.
pub(crate) fn list_type(t: &DataType) -> Option<crate::ops::vector_schema::OgrType> {
    use crate::ops::vector_schema::{OgrFieldSubType as S, OgrFieldType as T, OgrType};
    use DataType as D;
    let (D::List(item) | D::LargeList(item) | D::FixedSizeList(item, _)) = t else { return None };
    let (field_type, subtype) = match item.data_type() {
        D::Boolean => (T::IntegerList, S::Boolean),
        D::Int8 | D::UInt8 | D::Int16 | D::UInt16 | D::Int32 => (T::IntegerList, S::None),
        D::UInt32 | D::Int64 => (T::Integer64List, S::None),
        D::UInt64 | D::Float64 | D::Decimal128(..) | D::Decimal256(..) => (T::RealList, S::None),
        D::Float16 | D::Float32 => (T::RealList, S::Float32),
        D::Utf8 | D::LargeUtf8 | D::Utf8View => (T::StringList, S::None),
        _ => return None,
    };
    Some(OgrType { field_type, subtype })
}

/// The value of a column in a row: a list of a column with a list type ([`Column::list`]) as
/// [`list_value`] gives it, other values as [`value`] does.
pub(crate) fn column_value(c: &Column, a: &dyn Array, row: usize) -> FieldValue {
    match c.list {
        Some(t) => list_value(a, row, t),
        None => value(a, row, c.field_type),
    }
}

/// A list as the JSON array of its OGR list type, as GDAL 3.13.3's Parquet driver reads it: a
/// null element of a list of integers is 0 (`false` in a boolean list), of a string list an empty
/// string, and of a list of reals or decimals null, as is a real that is not finite (GDAL: NaN,
/// which JSON has no way to hold); unsigned 64-bit integers and decimals are reals.
fn list_value(a: &dyn Array, row: usize, t: crate::ops::vector_schema::OgrType) -> FieldValue {
    use crate::ops::vector_schema::{OgrFieldSubType as S, OgrFieldType as T};
    let Some(items) = list_item(a, row).filter(|_| !a.is_null(row)) else { return FieldValue::Null };
    let integers = items.data_type().is_integer();
    let items = (0..items.len()).map(|i| {
        let v = json_value(items.as_ref(), i);
        match t.field_type {
            T::IntegerList if t.subtype == S::Boolean => Value::Bool(v.as_bool().unwrap_or(false)),
            T::IntegerList | T::Integer64List if v.is_null() => json!(0),
            T::RealList if v.is_null() && integers => json!(0.0),
            T::RealList => v.as_f64().map_or(Value::Null, Value::from),
            T::StringList if v.is_null() => json!(""),
            _ => v,
        }
    });
    FieldValue::Text(Value::Array(items.collect()).to_string())
}

pub(crate) fn field_type(t: &DataType) -> FieldType {
    use DataType as D;
    match t {
        D::Int8 | D::Int16 | D::Int32 | D::Int64 | D::UInt8 | D::UInt16 | D::UInt32 | D::UInt64 => FieldType::Integer,
        D::Float16 | D::Float32 | D::Float64 | D::Decimal128(..) | D::Decimal256(..) => FieldType::Float,
        D::Boolean => FieldType::Boolean,
        D::Binary | D::LargeBinary | D::FixedSizeBinary(_) | D::BinaryView => FieldType::Blob,
        D::Date32 | D::Date64 => FieldType::Date,
        D::Timestamp(..) => FieldType::DateTime,
        D::List(_) | D::LargeList(_) | D::FixedSizeList(..) | D::Map(..) | D::ListView(_) | D::LargeListView(_) => FieldType::Json,
        D::Dictionary(_, v) => field_type(v),
        _ => FieldType::Text,
    }
}

pub(crate) struct NestedArray {
    pub array: ArrayRef,
    pub parent_nulls: Option<arrow_buffer::NullBuffer>,
}

impl NestedArray {
    pub fn is_parent_null(&self, row: usize) -> bool {
        self.parent_nulls.as_ref().is_some_and(|n| n.is_null(row))
    }
}

/// The array at a path of struct members, together with combined ancestor struct nulls.
pub(crate) fn nested(batch: &RecordBatch, path: &[usize]) -> NestedArray {
    let mut a = batch.column(path[0]).clone();
    let mut parent_nulls: Option<arrow_buffer::NullBuffer> = None;
    for &i in &path[1..] {
        let s = a.as_struct();
        parent_nulls = arrow_buffer::NullBuffer::union(parent_nulls.as_ref(), s.nulls());
        a = s.column(i).clone();
    }
    NestedArray { array: a, parent_nulls }
}

fn dict_entry<'a>(a: &'a dyn Array, k: &DataType, row: usize) -> Option<(&'a dyn Array, usize)> {
    let (values, key) = match k {
        DataType::Int8 => {
            let d = a.as_dictionary::<Int8Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        DataType::Int16 => {
            let d = a.as_dictionary::<Int16Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        DataType::Int32 => {
            let d = a.as_dictionary::<Int32Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        DataType::Int64 => {
            let d = a.as_dictionary::<Int64Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        DataType::UInt8 => {
            let d = a.as_dictionary::<UInt8Type>();
            (d.values().as_ref(), usize::from(d.keys().value(row)))
        }
        DataType::UInt16 => {
            let d = a.as_dictionary::<UInt16Type>();
            (d.values().as_ref(), usize::from(d.keys().value(row)))
        }
        DataType::UInt32 => {
            let d = a.as_dictionary::<UInt32Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        DataType::UInt64 => {
            let d = a.as_dictionary::<UInt64Type>();
            (d.values().as_ref(), usize::try_from(d.keys().value(row)).ok()?)
        }
        _ => return None,
    };
    (key < values.len()).then_some((values, key))
}

/// The bytes of a binary column's value, not copied.
pub(super) fn blob(a: &dyn Array, row: usize) -> Option<&[u8]> {
    if row >= a.len() || a.is_null(row) {
        return None;
    }
    match a.data_type() {
        DataType::Binary => Some(a.as_binary::<i32>().value(row)),
        DataType::LargeBinary => Some(a.as_binary::<i64>().value(row)),
        DataType::BinaryView => Some(a.as_binary_view().value(row)),
        DataType::FixedSizeBinary(_) => Some(a.as_fixed_size_binary().value(row)),
        DataType::Dictionary(k, _) => {
            let (values, key) = dict_entry(a, k, row)?;
            blob(values, key)
        }
        _ => None,
    }
}

fn float_scalar(a: &dyn Array, row: usize) -> Option<f64> {
    if row >= a.len() || a.is_null(row) {
        return None;
    }
    match a.data_type() {
        DataType::Float64 => Some(a.as_primitive::<Float64Type>().value(row)),
        DataType::Float32 => Some(f64::from(a.as_primitive::<Float32Type>().value(row))),
        DataType::Float16 => Some(f64::from(a.as_primitive::<Float16Type>().value(row))),
        DataType::Dictionary(k, _) => {
            let (values, key) = dict_entry(a, k, row)?;
            float_scalar(values, key)
        }
        _ => None,
    }
}

pub(crate) fn value(a: &dyn Array, row: usize, t: FieldType) -> FieldValue {
    if a.is_null(row) {
        return FieldValue::Null;
    }
    if t == FieldType::Blob {
        return blob(a, row).map_or(FieldValue::Null, |b| FieldValue::Blob(b.to_vec()));
    }
    if t == FieldType::Float {
        // Match GDAL 3.13.3 for scalar ±Inf (non-null real attributes); map NaN to Null.
        // Unlike `list_value()`, which encodes lists as JSON and therefore maps all non-finite
        // elements to JSON `null`, scalar `FieldValue::Float` preserves finite and infinite f64s.
        if let Some(x) = float_scalar(a, row) {
            return if x.is_nan() { FieldValue::Null } else { FieldValue::Float(x) };
        }
        if matches!(
            a.data_type(),
            DataType::Dictionary(_, v) if matches!(v.as_ref(), DataType::Float16 | DataType::Float32 | DataType::Float64)
        ) {
            return FieldValue::Null;
        }
    }
    let v = json_value(a, row);
    match (t, v) {
        (_, Value::Null) => FieldValue::Null,
        (FieldType::Integer, v) => v.as_i64().or_else(|| v.as_u64().map(|x| x as i64)).map_or(FieldValue::Null, FieldValue::Integer),
        (FieldType::Float, v) => v.as_f64().map_or(FieldValue::Null, FieldValue::Float),
        (FieldType::Boolean, v) => v.as_bool().map_or(FieldValue::Null, FieldValue::Boolean),
        (FieldType::Date, Value::String(s)) => FieldValue::Date(s),
        (FieldType::DateTime, Value::String(s)) => FieldValue::DateTime(s),
        (_, Value::String(s)) => FieldValue::Text(s),
        (_, v) => FieldValue::Text(v.to_string()),
    }
}

/// A value as JSON: numbers, strings (dates, times and durations in ISO 8601), lists, structs and maps.
fn json_value(a: &dyn Array, row: usize) -> Value {
    use DataType as D;
    if a.is_null(row) {
        return Value::Null;
    }
    match a.data_type() {
        D::Boolean => json!(a.as_boolean().value(row)),
        D::Int8 => json!(a.as_primitive::<Int8Type>().value(row)),
        D::Int16 => json!(a.as_primitive::<Int16Type>().value(row)),
        D::Int32 => json!(a.as_primitive::<Int32Type>().value(row)),
        D::Int64 => json!(a.as_primitive::<Int64Type>().value(row)),
        D::UInt8 => json!(a.as_primitive::<UInt8Type>().value(row)),
        D::UInt16 => json!(a.as_primitive::<UInt16Type>().value(row)),
        D::UInt32 => json!(a.as_primitive::<UInt32Type>().value(row)),
        D::UInt64 => json!(a.as_primitive::<UInt64Type>().value(row)),
        D::Float16 => json!(f64::from(a.as_primitive::<Float16Type>().value(row))),
        D::Float32 => json!(a.as_primitive::<Float32Type>().value(row) as f64),
        D::Float64 => json!(a.as_primitive::<Float64Type>().value(row)),
        D::Decimal128(_, scale) => json!(a.as_primitive::<Decimal128Type>().value(row) as f64 / 10f64.powi(*scale as i32)),
        D::Decimal256(_, scale) => {
            let unscaled: f64 = a.as_primitive::<Decimal256Type>().value(row).to_string().parse().unwrap_or(f64::NAN);
            json!(unscaled / 10f64.powi(*scale as i32))
        }
        D::Utf8 => json!(a.as_string::<i32>().value(row)),
        D::LargeUtf8 => json!(a.as_string::<i64>().value(row)),
        D::Utf8View => json!(a.as_string_view().value(row)),
        D::Date32 => json!(format_date(a.as_primitive::<Date32Type>().value(row) as i64)),
        D::Date64 => json!(format_date(a.as_primitive::<Date64Type>().value(row).div_euclid(86_400_000))),
        D::Timestamp(unit, tz) => {
            let ms = match unit {
                TimeUnit::Second => a.as_primitive::<TimestampSecondType>().value(row) * 1000,
                TimeUnit::Millisecond => a.as_primitive::<TimestampMillisecondType>().value(row),
                TimeUnit::Microsecond => a.as_primitive::<TimestampMicrosecondType>().value(row).div_euclid(1000),
                TimeUnit::Nanosecond => a.as_primitive::<TimestampNanosecondType>().value(row).div_euclid(1_000_000),
            };
            json!(format_datetime(ms, tz.is_some()))
        }
        D::Time32(unit) | D::Time64(unit) => {
            let (time, per_second) = match unit {
                TimeUnit::Second => (a.as_primitive::<Time32SecondType>().value(row).into(), 1),
                TimeUnit::Millisecond => (a.as_primitive::<Time32MillisecondType>().value(row).into(), 1000),
                TimeUnit::Microsecond => (a.as_primitive::<Time64MicrosecondType>().value(row), 1_000_000),
                TimeUnit::Nanosecond => (a.as_primitive::<Time64NanosecondType>().value(row), 1_000_000_000),
            };
            json!(format_time(time, per_second))
        }
        D::Duration(unit) => {
            let (duration, per_second) = match unit {
                TimeUnit::Second => (a.as_primitive::<DurationSecondType>().value(row), 1),
                TimeUnit::Millisecond => (a.as_primitive::<DurationMillisecondType>().value(row), 1000),
                TimeUnit::Microsecond => (a.as_primitive::<DurationMicrosecondType>().value(row), 1_000_000),
                TimeUnit::Nanosecond => (a.as_primitive::<DurationNanosecondType>().value(row), 1_000_000_000),
            };
            json!(format_duration(duration, per_second))
        }
        D::Binary | D::LargeBinary | D::BinaryView | D::FixedSizeBinary(_) => {
            let FieldValue::Blob(b) = value(a, row, FieldType::Blob) else { return Value::Null };
            json!(b.iter().map(|x| format!("{x:02X}")).collect::<String>())
        }
        D::List(_) => list_json(a.as_list::<i32>().value(row).as_ref()),
        D::LargeList(_) => list_json(a.as_list::<i64>().value(row).as_ref()),
        D::FixedSizeList(..) => list_json(a.as_fixed_size_list().value(row).as_ref()),
        D::Struct(fields) => {
            let s = a.as_struct();
            Value::Object(fields.iter().enumerate().map(|(i, f)| (f.name().clone(), json_value(s.column(i).as_ref(), row))).collect())
        }
        D::Map(..) => {
            let m = a.as_map();
            let entries = m.value(row);
            let (k, v) = (entries.column(0), entries.column(1));
            Value::Object(
                (0..entries.len())
                    .map(|i| {
                        let key = match json_value(k.as_ref(), i) {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        (key, json_value(v.as_ref(), i))
                    })
                    .collect(),
            )
        }
        D::Dictionary(k, _) => dict_entry(a, k, row).map_or(Value::Null, |(values, key)| json_value(values, key)),
        _ => Value::Null,
    }
}

fn list_json(a: &dyn Array) -> Value {
    Value::Array((0..a.len()).map(|i| json_value(a, i)).collect())
}

pub(super) fn geometry(a: &dyn Array, row: usize, encoding: &str) -> Option<Geometry> {
    if row >= a.len() || a.is_null(row) {
        return None;
    }
    match encoding {
        "wkb" => super::wkb::from_wkb(blob(a, row)?),
        "point" => coords(a.slice(row, 1).as_ref()).into_iter().next().map(Geometry::Point),
        "linestring" => Some(Geometry::LineString(coords(list_item(a, row)?.as_ref()))),
        "multipoint" => Some(Geometry::MultiPoint(coords(list_item(a, row)?.as_ref()))),
        "polygon" => {
            let rings = list_item(a, row)?;
            match polygon(rings.as_ref())? {
                Some((exterior, interiors)) => Some(Geometry::Polygon { exterior, interiors }),
                None => Some(Geometry::Polygon { exterior: Ring::default(), interiors: Vec::new() }),
            }
        }
        "multilinestring" => {
            let parts = list_item(a, row)?;
            Some(Geometry::MultiLineString((0..parts.len()).filter_map(|i| Some(coords(list_item(parts.as_ref(), i)?.as_ref()))).collect()))
        }
        "multipolygon" => {
            let parts = list_item(a, row)?;
            Some(Geometry::MultiPolygon(
                (0..parts.len()).filter_map(|i| polygon(list_item(parts.as_ref(), i)?.as_ref()).flatten()).collect(),
            ))
        }
        _ => None,
    }
}

fn list_item(a: &dyn Array, row: usize) -> Option<ArrayRef> {
    match a.data_type() {
        DataType::List(_) => Some(a.as_list::<i32>().value(row)),
        DataType::LargeList(_) => Some(a.as_list::<i64>().value(row)),
        DataType::FixedSizeList(..) => Some(a.as_fixed_size_list().value(row)),
        _ => None,
    }
}

/// Whether `rings` is a list of GeoArrow coordinate arrays (separated `Struct` with `x` and `y`
/// or interleaved `FixedSizeList` of at least 2 coordinates), distinguishing valid 0-ring or
/// all-empty-ring polygons from malformed storage.
fn is_polygon_rings_array(rings: &dyn Array) -> bool {
    let (DataType::List(item) | DataType::LargeList(item)) = rings.data_type() else { return false };
    match item.data_type() {
        DataType::Struct(fields) => fields.iter().any(|f| f.name() == "x") && fields.iter().any(|f| f.name() == "y"),
        DataType::FixedSizeList(_, n) => *n >= 2,
        _ => false,
    }
}

/// Decodes polygon rings (`List<ring>`): returns `None` when storage is malformed (non-list
/// ring items or non-coordinate ring elements), `Some(None)` for a valid 0-ring or all-empty-ring
/// `POLYGON EMPTY`, and `Some(Some((exterior, interiors)))` otherwise.
fn polygon(rings: &dyn Array) -> Option<Option<(Ring, Vec<Ring>)>> {
    if !is_polygon_rings_array(rings) {
        return None;
    }
    if rings.is_empty() {
        return Some(None);
    }
    let ring = |i| Some(crate::vector::open_ring(coords(list_item(rings, i)?.as_ref())));
    let exterior = ring(0)?;
    // Of their number, which `collect` would not know: a layer may have many polygons of one hole.
    let mut interiors = Vec::with_capacity(rings.len() - 1);
    for i in 1..rings.len() {
        interiors.push(ring(i)?);
    }
    if crate::arrow::is_empty_polygon(&exterior, &interiors) { Some(None) } else { Some(Some((exterior, interiors))) }
}

/// The values of a number array as `f64`, nulls as NaN. GeoArrow coordinates are Float64 and
/// covering bbox columns Float32 or Float64: read directly; other types through their JSON value.
pub(super) fn f64_values(a: &dyn Array) -> Vec<f64> {
    if let Some(p) = a.as_primitive_opt::<Float64Type>() {
        return if p.null_count() == 0 { p.values().to_vec() } else { p.iter().map(|v| v.unwrap_or(f64::NAN)).collect() };
    }
    if let Some(p) = a.as_primitive_opt::<Float32Type>() {
        return p.iter().map(|v| v.map_or(f64::NAN, f64::from)).collect();
    }
    (0..a.len()).map(|i| json_value(a, i).as_f64().unwrap_or(f64::NAN)).collect()
}

/// GeoArrow coordinates: a struct of `x`, `y` (and `z`) arrays, or interleaved fixed-size lists.
fn coords(a: &dyn Array) -> Vec<Coord> {
    // Those of a Float64 array without nulls are read in place: a layer has many short rings.
    fn f64s(a: &ArrayRef) -> Cow<'_, [f64]> {
        match a.as_primitive_opt::<Float64Type>() {
            Some(p) if p.null_count() == 0 => Cow::Borrowed(p.values()),
            _ => Cow::Owned(f64_values(a.as_ref())),
        }
    }
    match a.data_type() {
        DataType::Struct(fields) => {
            let s = a.as_struct();
            let col = |n: &str| fields.iter().position(|f| f.name() == n).map(|i| f64s(s.column(i)));
            let (Some(x), Some(y)) = (col("x"), col("y")) else { return Vec::new() };
            let (z, m) = (col("z"), col("m"));
            (0..x.len()).map(|i| Coord { x: x[i], y: y[i], z: z.as_ref().map(|z| z[i]), m: m.as_ref().map(|m| m[i]) }).collect()
        }
        DataType::FixedSizeList(_, n) => {
            let l = a.as_fixed_size_list();
            let n = *n as usize;
            let v = f64s(l.values());
            // Three values are x, y and z (as GDAL writes them) unless the list is named `xym`.
            let m_only = n == 3 && matches!(a.data_type(), DataType::FixedSizeList(f, _) if f.name() == "xym");
            (0..l.len())
                .map(|i| Coord {
                    x: v[i * n],
                    y: v[i * n + 1],
                    z: (n > 2 && !m_only).then(|| v[i * n + 2]),
                    m: if m_only { Some(v[i * n + 2]) } else { (n > 3).then(|| v[i * n + 3]) },
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The `encoding` of a `geo` metadata column in lower case, without the `geoarrow.` prefix GDAL gives
/// the interleaved layouts (`geoarrow.point` is a `point` whose coordinates are fixed-size lists).
pub(crate) fn geo_encoding(col: &Value) -> String {
    let e = col["encoding"].as_str().unwrap_or("WKB").to_ascii_lowercase();
    e.strip_prefix("geoarrow.").map_or(e.clone(), str::to_string)
}

/// The EPSG code a GeoParquet `crs` names, without the CRS engine: a PROJJSON definition's
/// (see [`projjson_epsg`]), or an EPSG reference string's (see
/// [`terrio_crs::epsg_reference_code`]). `None` for `null`, a definition without a code (but an
/// unidentified WGS 84 geographic CRS, 4326), any other string (WKT, PROJ strings, compound
/// references), or code 0.
pub(crate) fn epsg_only_crs(crs: &Value) -> Option<u32> {
    match crs {
        Value::Null => None,
        Value::String(s) => terrio_crs::epsg_reference_code(s),
        crs => projjson_epsg(crs).filter(|&code| code != 0),
    }
}

/// The EPSG code of a PROJJSON definition: its `id`, or that of a bound CRS's source.
fn projjson_epsg(v: &Value) -> Option<u32> {
    let id = v.get("id").or_else(|| v.get("ids").and_then(|ids| ids.get(0)));
    if let Some(id) = id
        && id["authority"].as_str().is_some_and(|a| a.eq_ignore_ascii_case("EPSG"))
    {
        return id["code"].as_u64().and_then(|c| u32::try_from(c).ok()).or_else(|| id["code"].as_str()?.parse().ok());
    }
    if id.is_some_and(|id| id["authority"] == "OGC" && id["code"] == "CRS84") {
        return Some(4326);
    }
    if let Some(code) = v.get("source_crs").and_then(projjson_epsg) {
        return Some(code);
    }
    // A geographic CRS on WGS 84 without an identifier (as GDAL writes Esri definitions).
    let datum = v["datum"]["name"].as_str().or_else(|| v["datum_ensemble"]["name"].as_str()).unwrap_or_default();
    let wgs84 = datum == "World Geodetic System 1984" || datum.starts_with("World Geodetic System 1984 ") || datum == "WGS_1984";
    (v["type"] == "GeographicCRS" && wgs84).then_some(4326)
}

/// The layer type for the `geometry_types` metadata: one type, or a type and its multi-part form.
pub(crate) fn declared_type(types: &[&str]) -> Option<GeometryType> {
    let parse = |t: &str| match t {
        "Point" => Some(GeometryType::Point),
        "LineString" => Some(GeometryType::LineString),
        "Polygon" => Some(GeometryType::Polygon),
        "MultiPoint" => Some(GeometryType::MultiPoint),
        "MultiLineString" => Some(GeometryType::MultiLineString),
        "MultiPolygon" => Some(GeometryType::MultiPolygon),
        "GeometryCollection" => Some(GeometryType::GeometryCollection),
        "CircularString" => Some(GeometryType::CircularString),
        "CompoundCurve" => Some(GeometryType::CompoundCurve),
        "CurvePolygon" => Some(GeometryType::CurvePolygon),
        "MultiCurve" => Some(GeometryType::MultiCurve),
        "MultiSurface" => Some(GeometryType::MultiSurface),
        _ => None,
    };
    let mut parsed: Vec<GeometryType> = types.iter().map(|t| parse(t)).collect::<Option<_>>()?;
    parsed.sort_by_key(|t| t.wkb_type());
    parsed.dedup();
    use GeometryType as T;
    match parsed.as_slice() {
        [t] => Some(*t),
        [T::Point, T::MultiPoint] => Some(T::MultiPoint),
        [T::LineString, T::MultiLineString] => Some(T::MultiLineString),
        [T::Polygon, T::MultiPolygon] => Some(T::MultiPolygon),
        [T::LineString | T::CircularString | T::CompoundCurve, T::MultiCurve] => Some(T::MultiCurve),
        [T::Polygon | T::CurvePolygon, T::MultiSurface] => Some(T::MultiSurface),
        _ => None,
    }
}

#[cfg(test)]
/// Writes a layer as GeoParquet, with the default [`ParquetOptions`].
pub fn write(layer: &Layer, path: &str) -> Result<()> {
    write_with(layer, path, &ParquetOptions::default())
}

/// Writes a layer as GeoParquet.
pub fn write_with(layer: &Layer, path: &str, options: &ParquetOptions) -> Result<()> {
    std::fs::write(path, to_bytes_with(layer, options)?)?;
    Ok(())
}

#[cfg(test)]
/// Encodes a layer as a GeoParquet file, with the default [`ParquetOptions`].
pub fn to_bytes(layer: &Layer) -> Result<Vec<u8>> {
    to_bytes_with(layer, &ParquetOptions::default())
}

/// Encodes a layer as a GeoParquet file.
pub fn to_bytes_with(layer: &Layer, options: &ParquetOptions) -> Result<Vec<u8>> {
    let profile = if ParquetEncoder::needs_profile(layer) || options.geometry_encoding != ParquetGeometryEncoding::Wkb {
        LayerProfile::of(layer)
    } else {
        LayerProfile::new(layer)
    };
    let enc = ParquetEncoder::new(layer, &profile).with_options(options, layer, &profile)?;
    let mut buf = Vec::new();
    let mut writer = enc.writer(&mut buf)?;
    if options.sort_by_bbox {
        // The order is a list of indices: only one row group of features is copied at a time.
        let order = crate::ops::vector_geom::sort_order(&layer.features, crate::ops::vector_geom::SortMethod::Hilbert);
        for ids in order.chunks(enc.options.row_group_size) {
            let chunk: Vec<Feature> = ids.iter().map(|&i| layer.features[i].clone()).collect();
            enc.write(&mut writer, &chunk)?;
        }
        // The `geo` metadata lists the types in the order they come: the input's, not the sorted one.
        if enc.native.is_none() {
            let mut names = Vec::new();
            for g in layer.features.iter().filter_map(|f| f.geometry.as_ref()) {
                options.add_listed_type(&mut names, g);
            }
            writer.geo.type_names = names;
        }
    } else {
        for chunk in layer.features.chunks(enc.options.row_group_size) {
            enc.write(&mut writer, chunk)?;
        }
    }
    writer.close()?;
    Ok(buf)
}

pub(super) fn perr(e: &dyn std::fmt::Display) -> Error {
    Error::InvalidData(format!("Parquet: {e}"))
}

/// Encodes the features of a layer as record batches of a GeoParquet file, with the column
/// types its profile decides. The geometry types and extent of the `geo` metadata are gathered
/// from the batches and written in the footer.
pub(crate) struct ParquetEncoder {
    kinds: Vec<Kind>,
    /// The attribute columns, when the source's are written as they are rather than from the features.
    stored: Option<StoredColumns>,
    /// The columns of the last fields, when they are joined from another file's.
    joined: Option<StoredColumns>,
    /// The fields written from the features: those before are stored, those after joined.
    built: std::ops::Range<usize>,
    bbox_fields: Fields,
    schema: Arc<Schema>,
    crs: Option<Value>,
    options: ParquetOptions,
    /// The GeoArrow geometry type, and whether the coordinates have Z and M, when the geometry
    /// column is native; `None` for WKB.
    native: Option<(Native, bool, bool)>,
    /// How the coordinates of a native column are laid out.
    layout: CoordinateLayout,
}

/// A record batch, what its geometries hold for the `geo` metadata, and per-row native
/// geospatial statistics (empty when `USE_PARQUET_GEO_TYPES=NO`).
pub(crate) type EncodedBatch = (RecordBatch, GeoStats, Vec<Option<RowGeoStat>>);

/// Per-row bounds and ISO WKB type code for aggregating Parquet `GeospatialStatistics` across a
/// row group without re-parsing WKB.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RowGeoStat {
    x: [f64; 2],
    y: [f64; 2],
    z: Option<[f64; 2]>,
    m: Option<[f64; 2]>,
    wkb_type: i32,
}

/// Accumulated Parquet `GeospatialStatistics` for one row group.
#[derive(Debug, Clone, Default)]
struct GroupGeoStats {
    x: Option<[f64; 2]>,
    y: Option<[f64; 2]>,
    z: Option<[f64; 2]>,
    m: Option<[f64; 2]>,
    unbounded_xy: bool,
    unbounded_z: bool,
    unbounded_m: bool,
    wkb_types: Vec<i32>,
}

impl GroupGeoStats {
    fn extend_range(slot: &mut Option<[f64; 2]>, r: [f64; 2]) -> bool {
        if !(r[0].is_finite() && r[1].is_finite() && r[0] <= r[1]) {
            return false;
        }
        *slot = Some(match *slot {
            None => r,
            Some([lo, hi]) => [lo.min(r[0]), hi.max(r[1])],
        });
        true
    }

    fn add(&mut self, s: &RowGeoStat) {
        if !Self::extend_range(&mut self.x, s.x) || !Self::extend_range(&mut self.y, s.y) {
            self.unbounded_xy = true;
        }
        if let Some(z) = s.z
            && !Self::extend_range(&mut self.z, z)
        {
            self.unbounded_z = true;
        }
        if let Some(m) = s.m
            && !Self::extend_range(&mut self.m, m)
        {
            self.unbounded_m = true;
        }
        if !self.wkb_types.contains(&s.wkb_type) {
            self.wkb_types.push(s.wkb_type);
        }
    }

    fn into_parquet(mut self) -> Option<GeospatialStatistics> {
        let bbox = if self.unbounded_xy {
            None
        } else {
            match (self.x, self.y) {
                (Some([xmin, xmax]), Some([ymin, ymax])) => {
                    let mut b = BoundingBox::new(xmin, xmax, ymin, ymax);
                    if !self.unbounded_z
                        && let Some([zmin, zmax]) = self.z
                    {
                        b = b.with_zrange(zmin, zmax);
                    }
                    if !self.unbounded_m
                        && let Some([mmin, mmax]) = self.m
                    {
                        b = b.with_mrange(mmin, mmax);
                    }
                    Some(b)
                }
                _ => None,
            }
        };
        self.wkb_types.sort_unstable();
        let types = (!self.wkb_types.is_empty()).then_some(self.wkb_types);
        (bbox.is_some() || types.is_some()).then(|| GeospatialStatistics::new(bbox, types))
    }
}

/// Z and M ordinate ranges of `g`, matching the coordinates written by `write_iso_wkb` (which fills
/// missing Z or M ordinates with `0.0` in mixed-dimension geometries). A non-finite ordinate yields
/// a non-finite range so [`GroupGeoStats`] drops that dimension's range rather than writing a
/// truncated finite bound.
fn geometry_zm_bounds(g: &Geometry, has_z: bool, has_m: bool) -> (Option<[f64; 2]>, Option<[f64; 2]>) {
    fn visit(
        g: &Geometry,
        has_z: bool,
        has_m: bool,
        z: &mut Option<[f64; 2]>,
        m: &mut Option<[f64; 2]>,
        bad_z: &mut bool,
        bad_m: &mut bool,
    ) {
        let mut add = |c: &Coord| {
            if has_z {
                let zv = c.z.unwrap_or(0.0);
                if !GroupGeoStats::extend_range(z, [zv, zv]) {
                    *bad_z = true;
                }
            }
            if has_m {
                let mv = c.m.unwrap_or(0.0);
                if !GroupGeoStats::extend_range(m, [mv, mv]) {
                    *bad_m = true;
                }
            }
        };
        match g {
            Geometry::Point(c) => add(c),
            Geometry::LineString(cs) | Geometry::MultiPoint(cs) | Geometry::CircularString(cs) => cs.iter().for_each(&mut add),
            Geometry::Polygon { exterior, interiors } => {
                exterior.0.iter().chain(interiors.iter().flat_map(|r| r.0.iter())).for_each(&mut add);
            }
            Geometry::MultiLineString(ls) => ls.iter().flatten().for_each(&mut add),
            Geometry::MultiPolygon(ps) => {
                ps.iter().flat_map(|(e, h)| e.0.iter().chain(h.iter().flat_map(|r| r.0.iter()))).for_each(&mut add);
            }
            Geometry::CompoundCurve(segs) => segs.iter().flat_map(|s| s.coords().iter()).for_each(&mut add),
            Geometry::CurvePolygon { exterior, interiors } => {
                exterior.all_coords().into_iter().chain(interiors.iter().flat_map(Curve::all_coords)).for_each(&mut add);
            }
            Geometry::MultiCurve(cs) => cs.iter().flat_map(Curve::all_coords).for_each(&mut add),
            Geometry::MultiSurface(ss) => ss.iter().flat_map(Surface::all_coords).for_each(&mut add),
            Geometry::GeometryCollection(gs) => {
                for child in gs {
                    visit(child, has_z, has_m, z, m, bad_z, bad_m);
                }
            }
        }
    }
    let (mut z, mut m) = (None, None);
    let (mut bad_z, mut bad_m) = (false, false);
    visit(g, has_z, has_m, &mut z, &mut m, &mut bad_z, &mut bad_m);
    if bad_z {
        z = Some([f64::NAN, f64::NAN]);
    }
    if bad_m {
        m = Some([f64::NAN, f64::NAN]);
    }
    (z, m)
}

/// Converts `schema` to a Parquet `SchemaDescriptor` whose `geometry_name` column carries
/// `LogicalType::Geometry(crs)`, matching GDAL 3.13.3's `USE_PARQUET_GEO_TYPES=YES|ONLY`.
fn parquet_schema_with_geometry(
    schema: &Schema,
    geometry_name: &str,
    crs: Option<&Value>,
) -> Result<parquet::schema::types::SchemaDescriptor> {
    let base = parquet::arrow::ArrowSchemaConverter::new().convert(schema).map_err(|e| perr(&e))?;
    let crs_param = match crs {
        None => None,
        Some(Value::Null) => Some("srid:0".to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => Some(v.to_string()),
    };
    let root = base.root_schema();
    let mut fields: Vec<parquet::schema::types::TypePtr> = Vec::with_capacity(root.get_fields().len());
    for field in root.get_fields() {
        if field.name() == geometry_name {
            let geom = parquet::schema::types::Type::primitive_type_builder(geometry_name, parquet::basic::Type::BYTE_ARRAY)
                .with_repetition(field.get_basic_info().repetition())
                .with_logical_type(Some(LogicalType::geometry(crs_param.clone())))
                .build()
                .map_err(|e| perr(&e))?;
            fields.push(Arc::new(geom));
        } else {
            fields.push(field.clone());
        }
    }
    let new_root = parquet::schema::types::Type::group_type_builder(root.name()).with_fields(fields).build().map_err(|e| perr(&e))?;
    Ok(parquet::schema::types::SchemaDescriptor::new(Arc::new(new_root)))
}

impl ParquetOptions {
    /// The geometry written for `g`: `g`, or its linear form in GeoParquet 2.0, which takes no curves.
    fn written<'g>(&self, g: &'g Geometry) -> Cow<'g, Geometry> {
        match self.geoparquet_version {
            GeoParquetVersion::V1_1 => Cow::Borrowed(g),
            GeoParquetVersion::V2_0 => g.as_linear(),
        }
    }

    /// Adds the type of a geometry of the input to those that the `geo` metadata lists. GeoParquet
    /// 2.0 lists the types of the statistics, which leave out an empty geometry, written as null.
    pub(crate) fn add_listed_type(&self, names: &mut Vec<String>, g: &Geometry) {
        let (z, m) = crate::vector::geometry_dims(g);
        match self.geoparquet_version {
            GeoParquetVersion::V1_1 => super::profile::add_type_name(names, g.geom_type(), z, m),
            GeoParquetVersion::V2_0 if g.bbox().is_none() => {}
            GeoParquetVersion::V2_0 => super::profile::add_type_name(names, g.geom_type().to_linear(), z, m),
        }
    }
}

/// The geometry types and extent of the features written, for the `geo` metadata.
#[derive(Debug, Clone, Default)]
pub(crate) struct GeoStats {
    /// The geometry type names, in the order they first appear.
    type_names: Vec<String>,
    /// The extent `[min_x, min_y, max_x, max_y]`.
    bbox: Option<[f64; 4]>,
    /// The ranges of the Z and M values, for GeoParquet 2.0.
    zm: [Option<[f64; 2]>; 2],
    /// Some geometry has Z or M values without a range (not finite).
    unbounded_zm: bool,
}

impl GeoStats {
    /// Adds the stats of the features that follow.
    fn merge(&mut self, o: &GeoStats) {
        for n in &o.type_names {
            if !self.type_names.contains(n) {
                self.type_names.push(n.clone());
            }
        }
        if let Some(b) = o.bbox {
            self.add_bbox(b);
        }
        for (range, more) in self.zm.iter_mut().zip(o.zm) {
            if let Some(r) = more {
                GroupGeoStats::extend_range(range, r);
            }
        }
        self.unbounded_zm |= o.unbounded_zm;
    }

    /// The `bbox` of the `geo` metadata: GeoParquet 2.0 asks for the range of each dimension (M only
    /// beside Z), and 1.1 files keep those of X and Y.
    fn listed_bbox(&self, version: GeoParquetVersion) -> Option<Vec<f64>> {
        let [min_x, min_y, max_x, max_y] = self.bbox?;
        let ([Some(z), m], GeoParquetVersion::V2_0) = (self.zm, version) else {
            return (version == GeoParquetVersion::V1_1 || !self.unbounded_zm).then(|| vec![min_x, min_y, max_x, max_y]);
        };
        let ends = |i: usize| [Some(z), m].into_iter().flatten().map(move |r| r[i]);
        let bounds = [min_x, min_y].into_iter().chain(ends(0)).chain([max_x, max_y]).chain(ends(1));
        (!self.unbounded_zm).then(|| bounds.collect())
    }

    /// Extends the extent to a geometry's bounds.
    fn add_bbox(&mut self, b: [f64; 4]) {
        self.bbox = Some(match self.bbox {
            None => b,
            Some(a) => [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])],
        });
    }
}

impl ParquetEncoder {
    /// Whether the column types depend on the values of the features of `layer`, so that
    /// [`ParquetEncoder::new`] needs a profile of them: layers with integer, date or date-time
    /// fields. Otherwise an empty profile gives the same columns.
    pub(crate) fn needs_profile(layer: &Layer) -> bool {
        layer.schema.fields().iter().any(|f| matches!(f.field_type, FieldType::Integer | FieldType::Date | FieldType::DateTime))
    }

    /// An encoder for the features of `layer` (its fields and CRS), whose field values `profile`
    /// describes (when [`ParquetEncoder::needs_profile`]; its geometries are not used).
    pub(crate) fn new(layer: &Layer, profile: &LayerProfile) -> Self {
        let fields = layer.schema.fields();
        let kinds: Vec<Kind> = fields.iter().enumerate().map(|(i, f)| column_kind(profile, i, f)).collect();
        let bbox_fields: Fields = ["xmin", "ymin", "xmax", "ymax"].iter().map(|n| Field::new(*n, DataType::Float32, false)).collect();
        let stored = profile.stored.clone();
        let joined = profile.joined.clone();
        let first = stored.as_ref().map_or(0, |s| fields.len() - s.joined);
        let built = first..fields.len() - joined.as_ref().map_or(0, |j| j.fields().count());
        let mut schema_fields: Vec<Field> = stored.iter().flat_map(|s| s.fields().cloned()).collect();
        schema_fields.extend(built.clone().map(|i| Field::new(&fields[i].name, kinds[i].data_type(), true)));
        // The names of the fields joined may have changed.
        let names = fields[built.end..].iter().map(|f| &f.name);
        schema_fields.extend(joined.iter().flat_map(|j| j.fields()).zip(names).map(|(f, n)| f.clone().with_name(n)));
        schema_fields.push(Field::new("geometry", DataType::Binary, true));
        schema_fields.push(Field::new("geometry_bbox", DataType::Struct(bbox_fields.clone()), true));
        Self {
            kinds,
            stored,
            joined,
            built,
            bbox_fields,
            schema: Arc::new(Schema::new(schema_fields)),
            crs: geo_crs(layer),
            options: ParquetOptions::default(),
            native: None,
            layout: CoordinateLayout::Separated,
        }
    }

    /// The encoder with the compression, row group size and geometry encoding of `options`, GDAL's
    /// layer creation options of the Parquet driver (Snappy, 65,536 rows and WKB by default).
    /// A GeoArrow geometry column takes its type from `profile`, which must describe all the
    /// features of `layer`.
    pub(crate) fn with_options(mut self, options: &ParquetOptions, layer: &Layer, profile: &LayerProfile) -> Result<Self> {
        options.check()?;
        self.options = options.clone();
        // GeoParquet 2.0 takes a CRS as PROJJSON only, where 1.1 readers also take WKT.
        if options.geoparquet_version == GeoParquetVersion::V2_0 && matches!(self.crs, Some(Value::String(_))) {
            return Err(Error::Unsupported(format!(
                "the CRS of layer '{}' has no PROJJSON form, which GeoParquet 2.0 requires: write GEOPARQUET_VERSION=1.1",
                layer.name
            )));
        }
        let covering = options.covering_name();
        // A repeated column name would write a file that readers cannot use (GDAL writes it).
        let attributes = self.schema.fields().len() - 2;
        let mut names: Vec<&str> = self.schema.fields().iter().take(attributes).map(|f| f.name().as_str()).collect();
        for (option, name) in [("GEOMETRY_NAME", Some(options.geometry_name.as_str())), ("COVERING_BBOX_NAME", covering.as_deref())] {
            let Some(name) = name else { continue };
            if names.contains(&name) {
                return Err(Error::InvalidArgument(format!(
                    "Parquet {option} '{name}' is the name of another column of layer '{}'",
                    layer.name
                )));
            }
            names.push(name);
        }
        let mut fields: Vec<Field> = self.schema.fields().iter().map(|f| f.as_ref().clone()).collect();
        let geometry = fields.len() - 2;
        // The fields written from the features, and those joined, are the last columns before the geometry.
        let written = self.built.clone().map(|i| (i, &layer.schema.fields()[i]));
        for (i, f) in written.filter(|(_, f)| f.field_type == FieldType::Json) {
            if let Some(element) = options.list_types.get(&f.name).and_then(|t| list_element(*t)) {
                self.kinds[i] = Kind::List(element);
                fields[geometry + i - layer.schema.len()] = Field::new(&f.name, self.kinds[i].data_type(), true);
            }
        }
        fields[geometry] = Field::new(&options.geometry_name, DataType::Binary, true);
        match &covering {
            Some(name) => fields[geometry + 1] = Field::new(name, DataType::Struct(self.bbox_fields.clone()), true),
            None => {
                fields.pop();
            }
        }
        if options.geometry_encoding != ParquetGeometryEncoding::Wkb {
            self.layout = match options.geometry_encoding {
                ParquetGeometryEncoding::GeoArrowInterleaved => CoordinateLayout::Interleaved,
                _ => CoordinateLayout::Separated,
            };
            // Empty geometries (no bounds) are written as null: only the others set the type and
            // the dimensions.
            let g = &profile.geometry.bounded;
            if g.any_z && g.missing_z || g.has_m && g.missing_m {
                return Err(Error::Unsupported(format!(
                    "layer '{}' mixes geometries with and without {}, which one GeoArrow column cannot hold: use WKB",
                    layer.name,
                    if g.any_z && g.missing_z { "Z values" } else { "M values" }
                )));
            }
            // A layer of only empty geometries takes the type they have.
            let shared = g.shared.or(profile.geometry.shared);
            let kind = native_type_of(layer, shared.flatten(), shared.is_none())?;
            let (z, m) = (g.any_z, g.has_m);
            fields[geometry] = Field::new(&options.geometry_name, native_data_type(kind, z, m, self.layout), true);
            self.native = Some((kind, z, m));
        }
        self.schema = Arc::new(Schema::new(fields));
        // Resolved now, so that a level the codec does not take (Gzip, Brotli, ZSTD with
        // `libzstd`) is refused before the output file is created.
        self.compression()?;
        Ok(self)
    }

    fn compression(&self) -> Result<Compression> {
        let o = &self.options;
        let level = o.level();
        let bad = |e: parquet::errors::ParquetError| perr(&e);
        Ok(match o.compression {
            ParquetCompression::None => Compression::UNCOMPRESSED,
            ParquetCompression::Snappy => Compression::SNAPPY,
            ParquetCompression::Gzip => Compression::GZIP(GzipLevel::try_new(level as u32).map_err(bad)?),
            ParquetCompression::Brotli => Compression::BROTLI(BrotliLevel::try_new(level as u32).map_err(bad)?),
            #[cfg(feature = "libzstd")]
            ParquetCompression::Zstd => Compression::ZSTD(parquet::basic::ZstdLevel::try_new(level).map_err(bad)?),
            // Encoded uncompressed, then compressed with `zrip` (`geoparquet_zstd::compress_chunks`).
            #[cfg(not(feature = "libzstd"))]
            ParquetCompression::Zstd => Compression::UNCOMPRESSED,
            ParquetCompression::Lz4Raw => Compression::LZ4_RAW,
            ParquetCompression::Lz4Hadoop => Compression::LZ4,
        })
    }

    /// A Parquet writer of the file into `out`.
    pub(crate) fn writer<W: std::io::Write + Send>(&self, out: W) -> Result<ParquetFileWriter<W>> {
        let props = WriterProperties::builder()
            .set_compression(self.compression()?)
            // GDAL's default row group size is 65,536: with the covering column's statistics,
            // readers skip the row groups outside a bounding-box filter.
            .set_max_row_group_row_count(Some(self.options.row_group_size))
            .build();
        // ArrowWriter sets up the file, without the `ARROW:schema` metadata, which
        // `ParquetFileWriter::close` writes; its row groups are encoded here, their columns in parallel.
        // The columns' order is declared as the Arrow C++ readers (GDAL, pyarrow) know it,
        // or they drop the min/max statistics of the covering columns.
        let mut opts = ArrowWriterOptions::new().with_properties(props).with_skip_arrow_metadata(true);
        if self.options.geo_types() != ParquetGeoTypes::No {
            opts = opts.with_parquet_schema(parquet_schema_with_geometry(&self.schema, &self.options.geometry_name, self.crs.as_ref())?);
        }
        let arrow = ArrowWriter::try_new_with_options(ColumnOrderWriter::new(out), self.schema.clone(), opts).map_err(|e| perr(&e))?;
        let (mut writer, factory) = arrow.into_serialized_writer().map_err(|e| perr(&e))?;
        let descr = writer.schema_descr();
        let columns = descr.num_columns();
        let geometry_leaf = (0..columns).find(|&i| descr.column(i).path().parts() == [self.options.geometry_name.as_str()]);
        writer.inner_mut().set_columns(columns);
        Ok(ParquetFileWriter {
            writer,
            factory,
            schema: self.schema.clone(),
            pending: Vec::new(),
            rows: 0,
            groups: 0,
            row_group_size: self.options.row_group_size,
            // GDAL names the interleaved layouts `geoarrow.point` and so on, the separated ones `point`.
            encoding: match (self.native, self.layout) {
                (None, _) => "WKB".to_string(),
                (Some((kind, ..)), CoordinateLayout::Separated) => kind.name().to_string(),
                (Some((kind, ..)), CoordinateLayout::Interleaved) => format!("geoarrow.{}", kind.name()),
            },
            geometry_name: self.options.geometry_name.clone(),
            covering_name: self.options.covering_name(),
            crs: self.crs.clone(),
            geo: GeoStats { type_names: self.stored.as_ref().map(|s| s.type_names.clone()).unwrap_or_default(), ..GeoStats::default() },
            geo_types: self.options.geo_types(),
            version: self.options.geoparquet_version,
            geometry_leaf,
            group_geo: GroupGeoStats::default(),
            zrip_level: (cfg!(not(feature = "libzstd")) && self.options.compression == ParquetCompression::Zstd)
                .then(|| self.options.level()),
        })
    }

    /// Writes features, in batches of at most the row group size.
    pub(crate) fn write<W: std::io::Write + Send>(&self, writer: &mut ParquetFileWriter<W>, features: &[Feature]) -> Result<()> {
        for b in self.batches(features)? {
            writer.push(b)?;
        }
        Ok(())
    }

    /// The record batches of features, of at most the row group size.
    pub(crate) fn batches(&self, features: &[Feature]) -> Result<Vec<EncodedBatch>> {
        let chunks = features.chunks(self.options.row_group_size);
        match &self.stored {
            Some(stored) => chunks.flat_map(|chunk| stored.split(chunk)).map(|part| self.batch(part)).collect(),
            None => chunks.map(|chunk| self.batch(chunk)).collect(),
        }
    }

    fn batch(&self, chunk: &[Feature]) -> Result<EncodedBatch> {
        // The columns, built in parallel.
        let mut columns = self.stored.as_ref().map(|s| s.columns(chunk)).transpose()?.unwrap_or_default();
        let first = self.built.start;
        for column in crate::par::map_range(self.built.len(), |i| self.kinds[first + i].build(chunk, first + i)) {
            columns.push(column?);
        }
        if let Some(joined) = &self.joined {
            let row = |f: &Feature| f.attributes.get(self.built.end).and_then(FieldValue::as_i64).map(|row| row as u64);
            columns.extend(joined.gather(chunk.iter().map(row))?);
        }
        let mut wkb = BinaryBuilder::new();
        let mut bounds = [Float32Builder::new(), Float32Builder::new(), Float32Builder::new(), Float32Builder::new()];
        let mut valid = Vec::with_capacity(chunk.len());
        let mut geo = GeoStats::default();
        let collect_geo_stats = self.options.geo_types() != ParquetGeoTypes::No;
        let mut row_stats = if collect_geo_stats { Vec::with_capacity(chunk.len()) } else { Vec::new() };
        // Each geometry's bounds, ISO WKB, type and Z/M dimensions, computed in parallel.
        let encoded = crate::par::map_range(chunk.len(), |j| {
            let g = chunk[j].geometry.as_ref().map(|g| self.options.written(g));
            let g = g.as_deref();
            let bb = g.and_then(|g| g.bbox());
            let t = g.map(|g| {
                let (z, m) = crate::vector::geometry_dims(g);
                (g.geom_type(), z, m)
            });
            let wkb_bytes = bb.is_some().then(|| g.filter(|_| self.native.is_none()).map(crate::vector::to_wkb)).flatten();
            let row_stat = if collect_geo_stats {
                match (&bb, wkb_bytes.as_deref(), t) {
                    (Some(b), Some(w), Some((_, z, m))) if w.len() >= 5 => {
                        let wkb_type = u32::from_le_bytes([w[1], w[2], w[3], w[4]]) as i32;
                        let (z_bounds, m_bounds) =
                            if z || m { g.map(|geom| geometry_zm_bounds(geom, z, m)).unwrap_or((None, None)) } else { (None, None) };
                        Some(RowGeoStat { x: [b.min_x, b.max_x], y: [b.min_y, b.max_y], z: z_bounds, m: m_bounds, wkb_type })
                    }
                    _ => None,
                }
            } else {
                None
            };
            (wkb_bytes, bb, t, row_stat)
        });
        let v2 = self.options.geoparquet_version == GeoParquetVersion::V2_0;
        for (geometry, bb, t, row_stat) in encoded {
            if let (true, Some(s), Some((_, z, m))) = (v2, &row_stat, t) {
                for (range, (has, r)) in geo.zm.iter_mut().zip([(z, s.z), (m, s.m)]) {
                    geo.unbounded_zm |= has && !r.is_some_and(|r| GroupGeoStats::extend_range(range, r));
                }
            }
            if collect_geo_stats {
                row_stats.push(row_stat);
            }
            // A native column stores one type, which is the one listed (see below). GeoParquet 2.0
            // lists the types of the statistics: not that of an empty geometry, written as null.
            if let (Some((t, z, m)), None) = (t, self.native)
                && (bb.is_some() || !v2)
            {
                super::profile::add_type_name(&mut geo.type_names, t, z, m);
            }
            if let Some(b) = &bb {
                geo.add_bbox([b.min_x, b.min_y, b.max_x, b.max_y]);
            }
            match geometry {
                Some(w) => wkb.append_value(w),
                None => wkb.append_null(),
            }
            valid.push(bb.is_some());
            let b = bb.map_or([0.0; 4], |b| [b.min_x, b.min_y, b.max_x, b.max_y]);
            // The covering is Float32 as GDAL writes it, rounded outward so it contains the geometry (a
            // value past the Float32 range gives an infinite bound on its side, which keeps containing it
            // but cannot prune: readers ignore non-finite bounds).
            let b = [f32_below(b[0]), f32_below(b[1]), f32_above(b[2]), f32_above(b[3])];
            for (builder, v) in bounds.iter_mut().zip(b) {
                builder.append_value(v);
            }
        }
        // Listed when features are written, as the reader restores the layer's type from it.
        if let Some((kind, z, m)) = self.native
            && !chunk.is_empty()
        {
            super::profile::add_type_name(&mut geo.type_names, kind.geometry_type(), z, m);
        }
        columns.push(match self.native {
            // An empty geometry (no bounds) is null, as in WKB output.
            Some((kind, z, m)) => {
                let geometries = chunk.iter().zip(&valid).map(|(f, v)| f.geometry.as_ref().filter(|_| *v));
                native_column_of(geometries, kind, z, m, self.layout)?
            }
            None => Arc::new(wkb.finish()),
        });
        if self.options.writes_covering_bbox() {
            let bbox_arrays: Vec<ArrayRef> = bounds.iter_mut().map(|b| Arc::new(b.finish()) as ArrayRef).collect();
            let bbox = StructArray::try_new(self.bbox_fields.clone(), bbox_arrays, Some(valid.into())).map_err(|e| perr(&e))?;
            columns.push(Arc::new(bbox));
        }
        Ok((RecordBatch::try_new(self.schema.clone(), columns).map_err(|e| perr(&e))?, geo, row_stats))
    }
}

/// The largest `f32` that is at most `v`: GDAL 3.13.3 writes its covering minimums as float32
/// that contain the geometry (observed on its output, at most one step below this).
fn f32_below(v: f64) -> f32 {
    let f = v as f32;
    if f64::from(f) > v { f.next_down() } else { f }
}

/// The smallest `f32` that is at least `v`: GDAL 3.13.3 writes its covering maximums as float32
/// that contain the geometry (observed on its output, at most one step above this).
fn f32_above(v: f64) -> f32 {
    let f = v as f32;
    if f64::from(f) < v { f.next_up() } else { f }
}

/// A Parquet file being written in row groups of at most `row_group_size` rows, as `ArrowWriter` writes them
/// (each batch written to the column writers in turn), the columns of a row group encoded in
/// parallel.
pub(crate) struct ParquetFileWriter<W: std::io::Write + Send> {
    writer: SerializedFileWriter<ColumnOrderWriter<W>>,
    factory: ArrowRowGroupWriterFactory,
    schema: Arc<Schema>,
    pending: Vec<RecordBatch>,
    rows: usize,
    groups: usize,
    row_group_size: usize,
    /// The `encoding` of the `geo` metadata.
    encoding: String,
    /// The names of the geometry column and of the covering column, when there is one.
    geometry_name: String,
    covering_name: Option<String>,
    /// The `crs` of the `geo` metadata (see `geo_metadata`).
    crs: Option<Value>,
    geo: GeoStats,
    /// Native Parquet `Geometry` logical type and statistics mode (`USE_PARQUET_GEO_TYPES`).
    geo_types: ParquetGeoTypes,
    version: GeoParquetVersion,
    /// Parquet leaf column index of the geometry column, for attaching per-row-group geospatial
    /// statistics.
    geometry_leaf: Option<usize>,
    /// Native geospatial statistics accumulated for the pending row group.
    group_geo: GroupGeoStats,
    /// The Zstandard level of a ZSTD file written without the `libzstd` feature: its chunks are
    /// encoded uncompressed and compressed with `zrip` (`geoparquet_zstd::compress_chunks`).
    zrip_level: Option<i32>,
}

impl<W: std::io::Write + Send> ParquetFileWriter<W> {
    /// Adds a batch, writing the row groups it completes.
    pub(crate) fn push(&mut self, (mut batch, geo, row_stats): EncodedBatch) -> Result<()> {
        self.geo.merge(&geo);
        let mut offset = 0usize;
        while batch.num_rows() > 0 {
            let take = batch.num_rows().min(self.row_group_size - self.rows);
            self.pending.push(batch.slice(0, take));
            if self.geo_types != ParquetGeoTypes::No {
                for s in row_stats[offset..offset + take].iter().flatten() {
                    self.group_geo.add(s);
                }
                offset += take;
            }
            self.rows += take;
            batch = batch.slice(take, batch.num_rows() - take);
            if self.rows == self.row_group_size {
                self.flush_group()?;
            }
        }
        Ok(())
    }

    /// Writes the pending rows as a row group.
    fn flush_group(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let group_geo = std::mem::take(&mut self.group_geo);
        // The leaf columns of each batch, by column.
        let mut by_column: Vec<Vec<ArrowLeafColumn>> = Vec::new();
        for batch in std::mem::take(&mut self.pending) {
            let mut k = 0;
            for (array, field) in batch.columns().iter().zip(self.schema.fields()) {
                for leaf in compute_leaves(field, array).map_err(|e| perr(&e))? {
                    if by_column.len() == k {
                        by_column.push(Vec::new());
                    }
                    by_column[k].push(leaf);
                    k += 1;
                }
            }
        }
        let writers = self.factory.create_column_writers(self.groups).map_err(|e| perr(&e))?;
        let work: Vec<std::sync::Mutex<Option<_>>> = writers.into_iter().zip(by_column).map(|w| std::sync::Mutex::new(Some(w))).collect();
        let chunks = crate::par::map_range(work.len(), |i| {
            let Some((mut writer, leaves)) = work[i].lock().ok().and_then(|mut w| w.take()) else {
                return Err(perr(&"column writer"));
            };
            for leaf in &leaves {
                writer.write(leaf).map_err(|e| perr(&e))?;
            }
            writer.close().map_err(|e| perr(&e))
        });
        let mut chunks = chunks.into_iter().collect::<Result<Vec<_>>>()?;
        if self.geo_types != ParquetGeoTypes::No
            && let Some(stats) = group_geo.into_parquet()
            && let Some(leaf) = self.geometry_leaf
        {
            let close = chunks[leaf].close_mut();
            close.metadata = close.metadata.clone().into_builder().set_geo_statistics(Box::new(stats)).build().map_err(|e| perr(&e))?;
        }
        if let Some(level) = self.zrip_level {
            let root = self.writer.schema_descr().root_schema_ptr();
            let compressed = geoparquet_zstd::compress_chunks(chunks, root, level).map_err(|e| perr(&e))?;
            let mut group = self.writer.next_row_group().map_err(|e| perr(&e))?;
            for (bytes, close) in compressed {
                group.append_column(&bytes, close).map_err(|e| perr(&e))?;
            }
            group.close().map_err(|e| perr(&e))?;
        } else {
            let mut group = self.writer.next_row_group().map_err(|e| perr(&e))?;
            for chunk in chunks {
                chunk.append_to_row_group(&mut group).map_err(|e| perr(&e))?;
            }
            group.close().map_err(|e| perr(&e))?;
        }
        self.groups += 1;
        self.rows = 0;
        Ok(())
    }

    /// Writes the last row group and the footer, with the `geo` metadata (unless
    /// `USE_PARQUET_GEO_TYPES=ONLY`), and returns the output. As GDAL 3.13.3 does, the Arrow schema of
    /// the footer holds `geo` too: pyarrow takes the metadata of a table from that schema alone.
    pub(crate) fn close(mut self) -> Result<W> {
        self.flush_group()?;
        let mut schema = self.schema.as_ref().clone();
        if self.geo_types != ParquetGeoTypes::Only {
            let covering = self.covering_name.as_deref();
            let geo = geo_metadata(self.version, &self.encoding, &self.geometry_name, covering, self.crs.take(), &self.geo);
            let geo = geo.to_string();
            self.writer.append_key_value_metadata(parquet::file::metadata::KeyValue::new("geo".into(), geo.clone()));
            schema.metadata.insert("geo", geo);
        }
        let mut props = WriterProperties::default();
        parquet::arrow::add_encoded_arrow_schema_to_metadata(&schema, &mut props);
        for entry in props.key_value_metadata().into_iter().flatten() {
            self.writer.append_key_value_metadata(entry.clone());
        }
        self.writer.into_inner().map_err(|e| perr(&e))?.finish().map_err(|e| perr(&e))
    }
}

/// The `geo` metadata of a file whose geometries `geo` describes, with `crs` (from `geo_crs`).
fn geo_metadata(
    version: GeoParquetVersion,
    encoding: &str,
    geometry: &str,
    covering: Option<&str>,
    crs: Option<Value>,
    geo: &GeoStats,
) -> Value {
    let types = &geo.type_names;
    let mut col = json!({"encoding": encoding, "geometry_types": types});
    if let Some(c) = covering {
        col["covering"] = json!({"bbox": {
            "xmin": [c, "xmin"], "ymin": [c, "ymin"],
            "xmax": [c, "xmax"], "ymax": [c, "ymax"],
        }});
    }
    if let Some(b) = geo.listed_bbox(version) {
        col["bbox"] = json!(b);
    }
    if let Some(crs) = crs {
        col["crs"] = crs;
    }
    let version = match version {
        GeoParquetVersion::V1_1 => "1.1.0",
        GeoParquetVersion::V2_0 => "2.0.0",
    };
    json!({"version": version, "primary_column": geometry, "columns": {geometry: col}})
}

/// The `crs` of the `geo` metadata for a layer: `None` to leave it out.
fn geo_crs(layer: &Layer) -> Option<Value> {
    // A missing `crs` means OGC:CRS84 (longitude/latitude on WGS 84) and `null` an unknown CRS;
    // others are PROJJSON, as the specification asks (WKT, which GDAL and PROJ-based readers
    // also accept, for what cannot be converted).
    let srs = SpatialRef::from_layer(layer);
    if srs.is_unknown() {
        Some(Value::Null)
    } else if super::trusted_epsg(layer) != Some(4326) {
        let wkt = super::output_wkt(layer);
        Some(match wkt.as_deref().and_then(|w| super::projjson::from_wkt1(w, super::trusted_epsg(layer))) {
            Some(j) => j,
            None => wkt.map_or(Value::Null, Value::String),
        })
    } else {
        None
    }
}

/// How a field is stored.
#[derive(Clone, Copy)]
enum Kind {
    Int32,
    Int64,
    Float64,
    Utf8,
    Bool,
    Binary,
    Date32,
    Timestamp,
    List(ListElement),
}

/// The type of the elements of a list column.
#[derive(Clone, Copy)]
enum ListElement {
    Bool,
    Int16,
    Int32,
    Int64,
    Float32,
    Float64,
    Utf8,
}

/// The element type GDAL 3.13.3 gives the column of a list field; `None` when `t` is no list.
fn list_element(t: OgrType) -> Option<ListElement> {
    Some(match (t.field_type, t.subtype) {
        (OgrFieldType::IntegerList, OgrFieldSubType::Boolean) => ListElement::Bool,
        (OgrFieldType::IntegerList, OgrFieldSubType::Int16) => ListElement::Int16,
        (OgrFieldType::IntegerList, _) => ListElement::Int32,
        (OgrFieldType::Integer64List, _) => ListElement::Int64,
        (OgrFieldType::RealList, OgrFieldSubType::Float32) => ListElement::Float32,
        (OgrFieldType::RealList, _) => ListElement::Float64,
        (OgrFieldType::StringList, _) => ListElement::Utf8,
        _ => return None,
    })
}

impl ListElement {
    /// The field of the elements, named as the Parquet format asks and GDAL does.
    fn field(self) -> Arc<Field> {
        let data_type = match self {
            Self::Bool => DataType::Boolean,
            Self::Int16 => DataType::Int16,
            Self::Int32 => DataType::Int32,
            Self::Int64 => DataType::Int64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Utf8 => DataType::Utf8,
        };
        Arc::new(Field::new("element", data_type, true))
    }

    fn build<'a>(self, values: impl Iterator<Item = Option<&'a FieldValue>>) -> Result<ArrayRef> {
        match self {
            Self::Bool => self.build_as::<bool, BooleanBuilder>(values),
            Self::Int16 => self.build_as::<i16, Int16Builder>(values),
            Self::Int32 => self.build_as::<i32, Int32Builder>(values),
            Self::Int64 => self.build_as::<i64, Int64Builder>(values),
            Self::Float32 => self.build_as::<f32, Float32Builder>(values),
            Self::Float64 => self.build_as::<f64, Float64Builder>(values),
            Self::Utf8 => self.build_as::<String, StringBuilder>(values),
        }
    }

    fn build_as<'a, T, B>(self, values: impl Iterator<Item = Option<&'a FieldValue>>) -> Result<ArrayRef>
    where
        T: serde::de::DeserializeOwned,
        B: ArrayBuilder + Default + Extend<Option<T>>,
    {
        let mut lists = ListBuilder::new(B::default()).with_field(self.field());
        for v in values {
            let list = match v {
                None => None,
                Some(FieldValue::Text(s)) => Some(serde_json::from_str::<Vec<Option<T>>>(s).map_err(|e| perr(&e))?),
                Some(v) => return Err(perr(&format!("a list column cannot hold {v:?}"))),
            };
            lists.append_option(list);
        }
        Ok(Arc::new(lists.finish()))
    }
}

fn column_kind(profile: &LayerProfile, i: usize, f: &FieldDef) -> Kind {
    let p = profile.fields.get(i).cloned().unwrap_or_default();
    match f.field_type {
        // Integer fields at least 10 wide are 64-bit (GDAL's Integer64), whatever their values.
        FieldType::Integer if p.all_int32 && f.width < 10 => Kind::Int32,
        FieldType::Integer => Kind::Int64,
        FieldType::Float => Kind::Float64,
        FieldType::Boolean => Kind::Bool,
        FieldType::Blob => Kind::Binary,
        FieldType::Date if p.all_dates => Kind::Date32,
        FieldType::DateTime if p.all_datetimes => Kind::Timestamp,
        _ => Kind::Utf8,
    }
}

impl Kind {
    fn data_type(self) -> DataType {
        match self {
            Kind::Int32 => DataType::Int32,
            Kind::Int64 => DataType::Int64,
            Kind::Float64 => DataType::Float64,
            Kind::Utf8 => DataType::Utf8,
            Kind::Bool => DataType::Boolean,
            Kind::Binary => DataType::Binary,
            Kind::Date32 => DataType::Date32,
            Kind::Timestamp => DataType::Timestamp(TimeUnit::Millisecond, None),
            Kind::List(element) => DataType::List(element.field()),
        }
    }

    fn build(self, features: &[crate::vector::Feature], i: usize) -> Result<ArrayRef> {
        let values = features.iter().map(|f| f.attributes.get(i).filter(|v| !v.is_null()));
        Ok(match self {
            Kind::List(element) => return element.build(values),
            Kind::Int32 => Arc::new(values.map(|v| v.and_then(FieldValue::as_i64).map(|x| x as i32)).collect::<Int32Array>()),
            Kind::Int64 => Arc::new(values.map(|v| v.and_then(FieldValue::as_i64)).collect::<Int64Array>()),
            Kind::Float64 => Arc::new(values.map(|v| v.and_then(FieldValue::as_f64)).collect::<Float64Array>()),
            Kind::Bool => Arc::new(values.map(|v| v.and_then(FieldValue::as_bool)).collect::<BooleanArray>()),
            Kind::Binary => {
                let mut b = BinaryBuilder::new();
                for v in values {
                    b.append_option(v.and_then(FieldValue::as_blob));
                }
                Arc::new(b.finish())
            }
            Kind::Date32 => Arc::new(values.map(|v| v.and_then(FieldValue::as_str).and_then(parse_date)).collect::<Date32Array>()),
            Kind::Timestamp => Arc::new(TimestampMillisecondArray::from(
                values.map(|v| v.and_then(FieldValue::as_str).and_then(parse_datetime)).collect::<Vec<_>>(),
            )),
            Kind::Utf8 => {
                let mut b = StringBuilder::new();
                for v in values {
                    match v {
                        None => b.append_null(),
                        Some(FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s)) => b.append_value(s),
                        Some(FieldValue::Integer(x)) => b.append_value(x.to_string()),
                        Some(FieldValue::Float(x)) => b.append_value(x.to_string()),
                        Some(FieldValue::Boolean(x)) => b.append_value(x.to_string()),
                        Some(_) => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each value of a dictionary column (a pandas `category`) is read from its own key, whatever the
    /// type of the keys: 60,000 rows take milliseconds, not the minute it took when each
    /// row read the keys of the whole column.
    #[test]
    fn dictionary_values_are_read_from_their_own_key() {
        use arrow_array::types::ArrowDictionaryKeyType;
        use arrow_array::{DictionaryArray, ListArray, PrimitiveArray, StringArray};
        use arrow_buffer::ArrowNativeType;
        fn check<K: ArrowDictionaryKeyType>(rows: usize) {
            let key = |row: usize| (row % 11 != 3).then(|| row * 7 % 90);
            let keys = PrimitiveArray::<K>::from_iter((0..rows).map(|row| key(row).and_then(K::Native::from_usize)));
            let names: ArrayRef = Arc::new(StringArray::from_iter((0..90).map(|k| (k != 5).then(|| format!("kind {k}")))));
            let dates: ArrayRef = Arc::new(Date32Array::from_iter_values(0..90));
            let kinds = DictionaryArray::new(keys.clone(), names);
            let days = DictionaryArray::new(keys, dates);
            let lists = ListArray::new(
                Arc::new(Field::new("item", kinds.data_type().clone(), true)),
                arrow_buffer::OffsetBuffer::from_lengths((0..rows).map(|_| 1)),
                Arc::new(kinds.clone()),
                None,
            );
            for row in 0..rows {
                let name = key(row).filter(|k| *k != 5).map(|k| format!("kind {k}"));
                assert_eq!(value(&kinds, row, FieldType::Text), name.clone().map_or(FieldValue::Null, FieldValue::Text), "row {row}");
                let day = key(row).map(|k| format_date(k as i64));
                assert_eq!(value(&days, row, FieldType::Date), day.map_or(FieldValue::Null, FieldValue::Date), "row {row}");
                assert_eq!(json_value(&lists, row), json!([name]), "row {row}");
            }
        }
        let start = std::time::Instant::now();
        check::<Int32Type>(60_000);
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
        check::<Int8Type>(300);
        check::<Int16Type>(300);
        check::<Int64Type>(300);
        check::<UInt8Type>(300);
        check::<UInt16Type>(300);
        check::<UInt32Type>(300);
        check::<UInt64Type>(300);
    }

    /// Times of day and durations of each unit are read as ISO 8601 text, on their own and in a
    /// dictionary, a list or a struct, as they are and by a WHERE clause.
    #[test]
    fn times_and_durations_are_read_as_text() {
        use arrow_array::{DictionaryArray, ListArray, PrimitiveArray};
        use arrow_array::{DurationMicrosecondArray, DurationMillisecondArray, DurationNanosecondArray, DurationSecondArray};
        use arrow_array::{Time32MillisecondArray, Time32SecondArray, Time64MicrosecondArray, Time64NanosecondArray};
        use std::collections::HashMap;
        let day = 86_400;
        let columns: Vec<(&str, ArrayRef, [&str; 2])> = vec![
            ("t_s", Arc::new(Time32SecondArray::from(vec![Some(0), None, Some(day - 1)])), ["00:00:00", "23:59:59"]),
            ("t_ms", Arc::new(Time32MillisecondArray::from(vec![Some(37_230_500), None, Some(7)])), ["10:20:30.500", "00:00:00.007"]),
            ("t_us", Arc::new(Time64MicrosecondArray::from(vec![Some(37_230_000_000), None, Some(1)])), ["10:20:30", "00:00:00.000001"]),
            (
                "t_ns",
                Arc::new(Time64NanosecondArray::from(vec![Some(1_500_000_000), None, Some(1)])),
                ["00:00:01.500", "00:00:00.000000001"],
            ),
            ("d_s", Arc::new(DurationSecondArray::from(vec![Some(90), None, Some(-90)])), ["PT90S", "-PT90S"]),
            ("d_ms", Arc::new(DurationMillisecondArray::from(vec![Some(0), None, Some(-1_500)])), ["PT0S", "-PT1.500S"]),
            (
                "d_us",
                Arc::new(DurationMicrosecondArray::from(vec![Some(5), None, Some(i64::MIN)])),
                ["PT0.000005S", "-PT9223372036854.775808S"],
            ),
            (
                "d_ns",
                Arc::new(DurationNanosecondArray::from(vec![Some(1), None, Some(day as i64 * 1_000_000_000)])),
                ["PT0.000000001S", "PT86400S"],
            ),
        ];
        let text = |s: &str| FieldValue::Text(s.into());
        let mut fields = vec![Field::new("geometry", DataType::Binary, true)];
        let points = (0..3).map(|i| Geometry::point(i as f64, 0.0).to_wkb());
        let mut arrays: Vec<ArrayRef> = vec![Arc::new(arrow_array::BinaryArray::from_iter_values(points))];
        for (name, array, _) in &columns {
            let keys = PrimitiveArray::<Int32Type>::from(vec![2, 1, 0]);
            let dictionary = DictionaryArray::new(keys, array.clone());
            assert_eq!(field_type(dictionary.data_type()), FieldType::Text, "{name}");
            let item = Arc::new(Field::new("item", array.data_type().clone(), true));
            let list = ListArray::new(item, arrow_buffer::OffsetBuffer::from_lengths([1, 1, 1]), array.clone(), None);
            let member = StructArray::from(vec![(Arc::new(Field::new("m", array.data_type().clone(), true)), array.clone())]);
            let nested: [(&str, ArrayRef); 4] =
                [("", array.clone()), ("_dictionary", Arc::new(dictionary)), ("_list", Arc::new(list)), ("_struct", Arc::new(member))];
            for (suffix, array) in nested {
                fields.push(Field::new(format!("{name}{suffix}"), array.data_type().clone(), true));
                arrays.push(array);
            }
        }
        let geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":[]}}}"#;
        let schema = Arc::new(Schema::new(fields).with_metadata(HashMap::from([("geo".to_string(), geo.to_string())])));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("times.parquet").to_str().unwrap().to_string();
        let mut writer = ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), schema.clone(), None).unwrap();
        writer.write(&RecordBatch::try_new(schema, arrays).unwrap()).unwrap();
        writer.close().unwrap();
        let layer = read_filtered(&path, None).unwrap();
        for (name, _, [first, last]) in columns {
            let of = |field: String| {
                let i = layer.schema.field_index(&field).unwrap_or_else(|| panic!("{field}"));
                layer.features.iter().map(|f| f.attributes[i].clone()).collect::<Vec<_>>()
            };
            assert_eq!(of(name.into()), [text(first), FieldValue::Null, text(last)], "{name}");
            assert_eq!(of(format!("{name}_dictionary")), [text(last), FieldValue::Null, text(first)], "{name}");
            assert_eq!(of(format!("{name}_struct.m")), [text(first), FieldValue::Null, text(last)], "{name}");
            let lists = [format!("[\"{first}\"]"), "[null]".into(), format!("[\"{last}\"]")];
            assert_eq!(of(format!("{name}_list")), lists.map(|l| text(&l)), "{name}");
            let mut options = crate::stream::ConvertOptions::default();
            options.translate.where_clause = Some(format!("{name} = '{last}'"));
            let out = dir.path().join(format!("{name}.csv")).to_str().unwrap().to_string();
            crate::stream::convert(&path, &out, &options).unwrap();
            assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2, "{name}");
        }
    }

    /// Each row of a GeoArrow point column decodes to its own point, from that row alone: decoding
    /// row after row of 20000 takes milliseconds (it took minutes when each row decoded the column).
    /// A sliced column and null coordinates keep their positions.
    #[test]
    fn geoarrow_points_decode_row_by_row() {
        let n = 20_000;
        let xs: Vec<Option<f64>> = (0..n).map(|i| (i != 7).then_some(i as f64)).collect();
        let ys: Vec<f64> = (0..n).map(|i| -(i as f64) / 2.0).collect();
        let points = StructArray::from(vec![
            (Arc::new(Field::new("x", DataType::Float64, true)), Arc::new(Float64Array::from(xs)) as ArrayRef),
            (Arc::new(Field::new("y", DataType::Float64, false)), Arc::new(Float64Array::from(ys)) as ArrayRef),
        ]);
        // The values below are the same when each row decodes the whole column: the time is what
        // this test guards. 10 s is far above the milliseconds it takes, even in a debug build.
        let start = std::time::Instant::now();
        for i in 0..n {
            let Some(Geometry::Point(c)) = geometry(&points, i, "point") else { panic!("row {i}") };
            assert_eq!(c.y, -(i as f64) / 2.0);
            assert!(if i == 7 { c.x.is_nan() } else { c.x == i as f64 }, "row {i}: {}", c.x);
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "{:?}", start.elapsed());
        let tail = points.slice(100, 5);
        let Some(Geometry::Point(c)) = geometry(&tail, 2, "point") else { panic!() };
        assert_eq!((c.x, c.y), (102.0, -51.0));
        assert!(geometry(&tail, tail.len(), "point").is_none());
        assert!(geometry(&tail, usize::MAX, "point").is_none());
        let interleaved = arrow_array::FixedSizeListArray::new(
            Arc::new(Field::new("xy", DataType::Float64, false)),
            2,
            Arc::new(Float64Array::from(vec![0., 1., 2., 3., 4., 5., 6., 7.])),
            None,
        );
        let tail = interleaved.slice(1, 3);
        let Some(Geometry::Point(c)) = geometry(&tail, 1, "point") else { panic!() };
        assert_eq!((c.x, c.y), (4., 5.));
    }

    /// Float32 covering columns and other number types read as `f64`, nulls as NaN, infinities as infinite.
    #[test]
    fn number_arrays_read_as_f64() {
        use arrow_array::Float32Array;
        let f32s = Float32Array::from(vec![Some(1.5), None, Some(-2.25)]);
        let got = f64_values(&f32s);
        assert_eq!((got[0], got[2]), (1.5, -2.25));
        assert!(got[1].is_nan());
        assert_eq!(f64_values(&Int32Array::from(vec![3, -4])), vec![3.0, -4.0]);
        // Infinities stay infinite (the JSON path made them NaN): a covering bbox reaching
        // +inf contains every query box.
        assert_eq!(f64_values(&Float32Array::from(vec![f32::INFINITY, f32::NEG_INFINITY])), vec![f64::INFINITY, f64::NEG_INFINITY]);
        assert_eq!(f64_values(&Float64Array::from(vec![1.0, 2.0]).slice(1, 1)), vec![2.0]);
    }

    /// A GeoParquet `crs` given as PROJJSON with a NUL (`\u0000`) in its name (EPSG:32631's PROJ
    /// 9.8.1 PROJJSON without its code) is read as without it: the WKT built from it has the name cut at the NUL.
    #[test]
    fn a_projjson_crs_with_a_nul_in_its_name_is_read() {
        // EPSG:32631's PROJ 9.8.1 PROJJSON without its code, so that it is read through WKT.
        let data: serde_json::Value = serde_json::from_str(include_str!("../../../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(data["projjson"]["projjson"].as_str().unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("id");
        let plain = v.to_string();
        v["name"] = "WGS\0 84 / UTM zone 31N".into();
        let text = v.to_string();
        assert!(text.contains(r"WGS\u0000 84"), "{text}");
        let proj4 = |t: &str| {
            let mut layer = Layer::new("p");
            apply_crs(&mut layer, &serde_json::from_str::<serde_json::Value>(t).unwrap());
            crate::crs::SpatialRef::from_layer(&layer).to_proj4()
        };
        assert!(proj4(&plain).is_some());
        assert_eq!(proj4(&text), proj4(&plain));
    }

    #[test]
    fn attribute_selection_preserves_fids_spatial_selection_and_sql_semantics() {
        use crate::ops::sql::Expression;
        let mut layer = Layer::new("t");
        layer.add_field(FieldDef::new("number", FieldType::Integer));
        layer.add_field(FieldDef::new("text", FieldType::Text));
        for i in 0..30 {
            layer.push(Feature {
                fid: i,
                geometry: Some(Geometry::point(i as f64, 0.0)),
                attributes: vec![
                    FieldValue::Integer(i as i64),
                    if i % 7 == 0 { FieldValue::Null } else { FieldValue::Text(if i % 2 == 0 { "Hello" } else { "WORLD" }.into()) },
                ],
            });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&layer, path).unwrap();
        for bbox in [None, Some((5.0, -1.0, 25.0, 1.0))] {
            let base = read_filtered(path, bbox).unwrap();
            for text in [
                "number = 13",
                "10 < number AND number <= 20",
                "number BETWEEN 10 AND 20",
                "number > 50",
                "text = 'hello'",
                "text IS NULL",
                "text LIKE 'W%' OR number % 3 = 0",
                "NOT (number > 12)",
                "FID BETWEEN 10 AND 20",
                "number = '13'",
                "number >= -2",
            ] {
                let expression = Expression::parse(text).unwrap();
                let predicate = expression.bind(&base.schema).unwrap();
                let expected = base.features.iter().filter(|f| predicate.matches(f)).collect::<Vec<_>>();
                let mut stream = ParquetStream::open(|| open_file(path), "t", None, bbox, 4, None, None).unwrap();
                stream.filter_attributes(&expression).unwrap();
                stream.select_columns(&[0]).unwrap();
                let got = stream.read_all().unwrap();
                assert_eq!(
                    got.features.iter().map(|f| f.fid).collect::<Vec<_>>(),
                    expected.iter().map(|f| f.fid).collect::<Vec<_>>(),
                    "{text}, {bbox:?}"
                );
                for (a, b) in got.features.iter().zip(expected) {
                    assert_eq!(a.geometry, b.geometry);
                    assert_eq!(a.attributes, b.attributes[..1]);
                }
            }
        }
    }

    #[test]
    fn geoarrow_coordinate_statistics_supply_group_bounds() {
        use parquet::file::metadata::KeyValue;
        use parquet::file::properties::WriterProperties;
        // A GeoArrow column, in row groups of two rows, read back for its groups' bounds.
        let bounds = |encoding: &str, geometry: ArrayRef| {
            let schema = Arc::new(Schema::new(vec![Field::new("geometry", geometry.data_type().clone(), true)]));
            let batch = RecordBatch::try_new(schema.clone(), vec![geometry]).unwrap();
            let geo = format!(r#"{{"version":"1.1.0","primary_column":"geometry","columns":{{"geometry":{{"encoding":"{encoding}"}}}}}}"#);
            let props = WriterProperties::builder()
                .set_max_row_group_row_count(Some(2))
                .set_key_value_metadata(Some(vec![KeyValue::new("geo".into(), geo)]))
                .build();
            let mut bytes = Vec::new();
            let mut writer = ArrowWriter::try_new(&mut bytes, schema, Some(props)).unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
            group_bboxes(builder.metadata(), None)
        };
        let xy = |xs: Vec<f64>, ys: Vec<f64>| {
            StructArray::from(vec![
                (Arc::new(Field::new("x", DataType::Float64, false)), Arc::new(Float64Array::from(xs)) as ArrayRef),
                (Arc::new(Field::new("y", DataType::Float64, false)), Arc::new(Float64Array::from(ys)) as ArrayRef),
            ])
        };
        let points = xy(vec![0.0, 1.0, 100.0, 103.0], vec![5.0, 4.0, 200.0, 201.0]);
        assert_eq!(bounds("point", Arc::new(points.clone())), vec![Some([0.0, 4.0, 1.0, 5.0]), Some([100.0, 200.0, 103.0, 201.0])]);
        // Coordinates in lists (a linestring a row): the leaves' statistics cover them all.
        let field = Arc::new(Field::new("xy", points.data_type().clone(), false));
        let offsets = arrow_buffer::OffsetBuffer::new(vec![0, 2, 3, 4].into());
        let lines = arrow_array::ListArray::new(field, offsets, Arc::new(points.clone()), None);
        assert_eq!(bounds("linestring", Arc::new(lines)), vec![Some([0.0, 4.0, 100.0, 200.0]), Some([103.0, 201.0, 103.0, 201.0])]);
        // Polygons nest their closed rings inside a second list level.
        let vertices = xy(
            vec![0.0, 2.0, 0.0, 0.0, 10.0, 12.0, 10.0, 10.0, 100.0, 102.0, 100.0, 100.0],
            vec![0.0, 0.0, 2.0, 0.0, 10.0, 10.0, 12.0, 10.0, 100.0, 100.0, 102.0, 100.0],
        );
        let rings = arrow_array::ListArray::new(
            Arc::new(Field::new("xy", vertices.data_type().clone(), false)),
            arrow_buffer::OffsetBuffer::new(vec![0, 4, 8, 12].into()),
            Arc::new(vertices),
            None,
        );
        let polygons = arrow_array::ListArray::new(
            Arc::new(Field::new("ring", rings.data_type().clone(), false)),
            arrow_buffer::OffsetBuffer::new(vec![0, 1, 2, 3].into()),
            Arc::new(rings),
            None,
        );
        assert_eq!(bounds("polygon", Arc::new(polygons)), vec![Some([0.0, 0.0, 12.0, 12.0]), Some([100.0, 100.0, 102.0, 102.0])]);
        // A WKB file's struct column named like coordinates is not a GeoArrow geometry.
        assert_eq!(bounds("WKB", Arc::new(points)), vec![None, None]);
    }

    #[test]
    fn native_geometry_statistics_supply_group_bounds() {
        use parquet::geospatial::{bounding_box::BoundingBox, statistics::GeospatialStatistics};
        let schema = Arc::new(Schema::new(vec![Field::new("geometry", DataType::Binary, false)]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(arrow_array::BinaryArray::from_iter_values([Geometry::point(12.0, 44.0).to_wkb()]))],
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
        let meta = builder.metadata().as_ref().clone();
        let column = meta
            .row_group(0)
            .column(0)
            .clone()
            .into_builder()
            .set_geo_statistics(Box::new(GeospatialStatistics::new(Some(BoundingBox::new(12.0, 13.0, 44.0, 45.0)), None)))
            .build()
            .unwrap();
        let group = meta.row_group(0).clone().into_builder().set_column_metadata(vec![column]).build().unwrap();
        let meta = meta.into_builder().set_row_groups(vec![group]).build();
        assert_eq!(group_bboxes(&meta, None), vec![Some([12.0, 44.0, 13.0, 45.0])]);
        for bbox in [BoundingBox::new(170.0, -170.0, -10.0, 10.0), BoundingBox::new(f64::NAN, 13.0, 44.0, 45.0)] {
            let column = meta
                .row_group(0)
                .column(0)
                .clone()
                .into_builder()
                .set_geo_statistics(Box::new(GeospatialStatistics::new(Some(bbox), None)))
                .build()
                .unwrap();
            let group = meta.row_group(0).clone().into_builder().set_column_metadata(vec![column]).build().unwrap();
            let invalid = meta.clone().into_builder().set_row_groups(vec![group]).build();
            assert_eq!(group_bboxes(&invalid, None), vec![None], "unusable bounds cannot exclude rows");
        }
    }

    #[cfg(remote)]
    #[test]
    fn native_spatial_statistics_prune_remote_feature_and_arrow_reads() {
        use arrow_array::{BinaryArray, StringArray};
        use parquet::arrow::arrow_writer::ArrowWriterOptions;
        use parquet::file::metadata::ParquetMetaDataWriter;
        use parquet::geospatial::{bounding_box::BoundingBox, statistics::GeospatialStatistics};
        use parquet::schema::{parser::parse_message_type, types::SchemaDescriptor};
        for logical in ["GEOMETRY", "GEOGRAPHY"] {
            let schema =
                Arc::new(Schema::new(vec![Field::new("payload", DataType::Utf8, false), Field::new("geometry", DataType::Binary, false)]));
            let parquet_schema = SchemaDescriptor::new(Arc::new(
                parse_message_type(&format!(
                    "message schema {{ REQUIRED BINARY payload (STRING); REQUIRED BINARY geometry ({logical}); }}"
                ))
                .unwrap(),
            ));
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from_iter_values((0..6000).map(|i| format!("{i:0>300}")))),
                    Arc::new(BinaryArray::from_iter_values((0..6000).map(|i| Geometry::point(i as f64 / 100.0, 0.0).to_wkb()))),
                ],
            )
            .unwrap();
            let geo = json!({"version":"2.0.0", "primary_column":"geometry", "columns":{"geometry":{"encoding":"WKB", "geometry_types":["Point"]}}});
            let props = WriterProperties::builder()
                .set_dictionary_enabled(false)
                .set_max_row_group_row_count(Some(500))
                .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]))
                .build();
            let options = ArrowWriterOptions::new().with_properties(props).with_parquet_schema(parquet_schema);
            let mut bytes = Vec::new();
            let mut writer = ArrowWriter::try_new_with_options(&mut bytes, schema, options).unwrap();
            writer.write(&batch).unwrap();
            writer.close().unwrap();
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().as_ref().clone();
            let groups = meta
                .row_groups()
                .iter()
                .enumerate()
                .map(|(g, group)| {
                    let mut columns = group.columns().to_vec();
                    columns[1] = columns[1]
                        .clone()
                        .into_builder()
                        .set_geo_statistics(Box::new(GeospatialStatistics::new(
                            Some(BoundingBox::new(g as f64 * 5.0, g as f64 * 5.0 + 4.99, 0.0, 0.0)),
                            None,
                        )))
                        .build()
                        .unwrap();
                    group.clone().into_builder().set_column_metadata(columns).build().unwrap()
                })
                .collect();
            let meta = meta.into_builder().set_row_groups(groups).build();
            // Append an independently supplied statistics footer. Data offsets remain unchanged.
            ParquetMetaDataWriter::new(&mut bytes, &meta).finish().unwrap();
            let size = bytes.len();
            let (base, seen) = crate::http::test_server(bytes);
            crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
                let bbox = Some((12.00, -1.0, 12.02, 1.0));
                let layer = crate::open_vector(
                    &format!("{base}/features.parquet"),
                    &crate::VectorOpenOptions { spatial_filter: bbox, ..Default::default() },
                )
                .unwrap()
                .layers
                .remove(0);
                assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), [1200, 1201, 1202]);
                assert_eq!(layer.features[0].geometry, Some(Geometry::point(12.0, 0.0)));
                let options = crate::arrow::GeoParquetReadOptions { bbox, columns: Some(vec!["payload".into()]), ..Default::default() };
                let batches = crate::arrow::open_geoparquet(&format!("{base}/arrow.parquet"), &options)
                    .unwrap()
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .unwrap();
                assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 3);
                assert_eq!(batches[0].column(0).as_any().downcast_ref::<StringArray>().unwrap().value(0), format!("{:0>300}", 1200));
            });
            let seen = seen.lock().unwrap();
            let fetched: usize = seen
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    b.parse::<usize>().unwrap().min(size - 1) - a.parse::<usize>().unwrap() + 1
                })
                .sum();
            assert!(fetched * 3 < size, "{logical}: fetched {fetched} of {size}: {seen:?}");
        }
    }

    #[cfg(remote)]
    #[test]
    fn attribute_conversion_prunes_remote_groups_and_payloads() {
        use arrow_array::StringArray;
        let schema = Arc::new(Schema::new(vec![
            Field::new("foglio", DataType::Utf8, false),
            Field::new("particella", DataType::Utf8, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from_iter_values((0..8000).map(|i| format!("{:04}", i / 500)))),
                Arc::new(StringArray::from_iter_values((0..8000).map(|i| format!("{:04}", i % 500)))),
                Arc::new(StringArray::from_iter_values((0..8000).map(|i| format!("{i:0>300}")))),
            ],
        )
        .unwrap();
        let props = WriterProperties::builder().set_dictionary_enabled(false).set_max_row_group_row_count(Some(500)).build();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, Some(props)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let predicate_ranges: Vec<_> = meta.row_groups().iter().map(|g| g.column(0).byte_range()).collect();
        let size = bytes.len();
        let (base, seen) = crate::http::test_server(bytes);
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("result.csv");
        let options = crate::stream::ConvertOptions {
            translate: crate::ops::vector_filter::VectorTranslateOptions {
                where_clause: Some("foglio = '0007' AND particella BETWEEN '0010' AND '0012'".into()),
                select: Some(vec!["payload".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::stream::convert(&format!("{base}/index.parquet"), output.to_str().unwrap(), &options).unwrap();
        });
        let output = std::fs::read_to_string(output).unwrap();
        for i in 3510..=3512 {
            assert!(output.contains(&format!("{i:0>300}")));
        }
        assert_eq!(output.lines().count(), 4);
        let requests = seen.lock().unwrap();
        let fetched: usize = requests
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(size - 1) - a.parse::<usize>().unwrap() + 1
            })
            .sum();
        assert!(fetched * 4 < size, "fetched {fetched} of {size} bytes: {requests:?}");
        drop(requests);
        let before = seen.lock().unwrap().len();
        let output = dir.path().join("empty.csv");
        let mut options = options;
        // Both independent bounds overlap the group, but no row matches. Reading the filter
        // columns must discover this before fetching the large payload column.
        options.translate.where_clause = Some("foglio = '0007' AND particella > '0000' AND particella < '0001'".into());
        crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::stream::convert(&format!("{base}/empty.parquet"), output.to_str().unwrap(), &options).unwrap();
        });
        assert_eq!(std::fs::read_to_string(output).unwrap().lines().count(), 1);
        let requests = seen.lock().unwrap();
        let fetched: usize = requests[before..]
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                b.parse::<usize>().unwrap().min(size - 1) - a.parse::<usize>().unwrap() + 1
            })
            .sum();
        assert!(fetched * 20 < size, "empty selection fetched {fetched} of {size} bytes: {:?}", &requests[before..]);
        drop(requests);

        let before = seen.lock().unwrap().len();
        let output = dir.path().join("limited.csv");
        options.translate.where_clause = Some("foglio LIKE '%'".into());
        options.translate.limit = Some(1);
        crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            crate::stream::convert(&format!("{base}/limited.parquet"), output.to_str().unwrap(), &options).unwrap();
        });
        assert_eq!(std::fs::read_to_string(output).unwrap().lines().count(), 2);
        let requests = seen.lock().unwrap();
        let ranges: Vec<(u64, u64)> = requests[before..]
            .iter()
            .map(|r| {
                let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (a.parse().unwrap(), b.parse().unwrap())
            })
            .collect();
        let received: u64 = ranges.iter().map(|&(a, b)| b.min(size as u64 - 1) - a + 1).sum();
        for (offset, _) in predicate_ranges {
            assert!(
                ranges.iter().any(|&(a, b)| a <= offset && offset <= b),
                "all candidate predicate chunks are read before LIMIT: {ranges:?}"
            );
        }
        assert!(received > meta.row_groups().iter().map(|g| g.column(0).compressed_size() as u64).sum::<u64>());
    }

    #[cfg(remote)]
    #[test]
    fn remote_conversion_enforces_asset_policy_and_removes_failed_output() {
        let mut layer = Layer::new("t");
        layer.add_field(FieldDef::new("value", FieldType::Integer));
        layer.push(Feature { fid: 0, geometry: None, attributes: vec![FieldValue::Integer(42)] });
        let file = tempfile::NamedTempFile::new().unwrap();
        write(&layer, file.path().to_str().unwrap()).unwrap();
        let bytes = std::fs::read(file.path()).unwrap();
        let (base, seen) = crate::http::test_server(bytes.clone());
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("refused.csv");
        let policy = crate::stac::AssetReadPolicy::for_tests(&base, false);
        let _scope = policy.enter().unwrap();
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "Authorization: synthetic"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                let error =
                    crate::stream::convert(&format!("{base}/refused.parquet"), output.to_str().unwrap(), &Default::default()).unwrap_err();
                assert!(error.to_string().contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{error}");
                assert!(seen.lock().unwrap().is_empty(), "refuse before sending requests");
                assert!(!output.exists());
            },
        );
        drop(_scope);

        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let offset = meta.row_group(0).column(0).data_page_offset() as usize;
        let mut corrupt = bytes;
        corrupt[offset..offset + 16].fill(0xff);
        let (base, _) = crate::http::test_server(corrupt);
        let output = dir.path().join("failed.csv");
        let url = format!("{base}/corrupt.parquet");
        assert!(crate::stream::can_convert_stream(&url, output.to_str().unwrap(), &Default::default()));
        let error = crate::stream::convert(&url, output.to_str().unwrap(), &Default::default()).unwrap_err();
        assert!(error.to_string().contains("Parquet"), "{error}");
        assert!(!output.exists(), "remove partial output after decode failure");
    }

    #[test]
    fn invalid_covering_bounds_fall_back_to_native_statistics() {
        use parquet::geospatial::{bounding_box::BoundingBox, statistics::GeospatialStatistics};
        let mut layer = Layer::new("t");
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(12.0, 44.0)), attributes: vec![] });
        let file = tempfile::NamedTempFile::new().unwrap();
        write(&layer, file.path().to_str().unwrap()).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(file.path().to_str().unwrap()).unwrap())
            .unwrap()
            .metadata()
            .as_ref()
            .clone();
        let leaves = covering_leaves(&meta, &file_geo(&meta)).unwrap();
        let mut columns = meta.row_group(0).columns().to_vec();
        columns[leaves[0]] = columns[leaves[0]]
            .clone()
            .into_builder()
            .set_statistics(parquet::file::statistics::Statistics::double(Some(f64::NAN), Some(f64::NAN), None, Some(0), false))
            .build()
            .unwrap();
        let geometry = columns.iter().position(|c| c.column_descr().path().parts() == ["geometry"]).unwrap();
        columns[geometry] = columns[geometry]
            .clone()
            .into_builder()
            .set_geo_statistics(Box::new(GeospatialStatistics::new(Some(BoundingBox::new(12.0, 13.0, 44.0, 45.0)), None)))
            .build()
            .unwrap();
        let group = meta.row_group(0).clone().into_builder().set_column_metadata(columns).build().unwrap();
        let meta = meta.into_builder().set_row_groups(vec![group]).build();
        assert_eq!(group_bboxes(&meta, Some(leaves)), vec![Some([12.0, 44.0, 13.0, 45.0])]);
    }

    #[test]
    fn epsg_only_crs_reads_codes_without_the_engine() {
        for (crs, code) in [
            (json!(null), None),
            (json!("EPSG:32631"), Some(32631)),
            (json!(" epsg:2154 "), Some(2154)),
            (json!("urn:ogc:def:crs:EPSG::32631"), Some(32631)),
            (json!("http://www.opengis.net/def/crs/EPSG/0/32631"), Some(32631)),
            (json!("32631"), Some(32631)),
            (json!("OGC:CRS84"), Some(4326)),
            (json!("urn:ogc:def:crs:OGC:1.3:CRS84"), Some(4326)),
            (json!("EPSG:4326+5773"), None),
            (json!("EPSG:0"), None),
            (json!("EPSG:4326\0junk"), Some(4326)),
            (json!("EPSG:x"), None),
            (json!("+proj=longlat +datum=WGS84"), None),
            (json!({"type": "ProjectedCRS", "id": {"authority": "EPSG", "code": 32610}}), Some(32610)),
            (json!({"type": "ProjectedCRS", "name": "x"}), None),
            (json!({"type": "GeographicCRS", "id": {"authority": "EPSG", "code": 0}}), None),
            // 2^32 + 4326: out of range, not wrapped to 4326.
            (json!({"type": "GeographicCRS", "id": {"authority": "EPSG", "code": 4_294_971_622_u64}}), None),
        ] {
            assert_eq!(epsg_only_crs(&crs), code, "{crs}");
        }
    }

    #[test]
    fn identifies_projjson() {
        assert_eq!(projjson_epsg(&json!({"type": "GeographicCRS", "id": {"authority": "EPSG", "code": 4269}})), Some(4269));
        assert_eq!(
            projjson_epsg(&json!({"type": "GeographicCRS", "name": "WGS 84", "datum": {"name": "World Geodetic System 1984"}})),
            Some(4326)
        );
        assert_eq!(projjson_epsg(&json!({"type": "ProjectedCRS", "name": "x"})), None);
        // 2^32 + 4326: out of range, not wrapped to 4326.
        let wrapped = json!({"type": "GeographicCRS", "id": {"authority": "EPSG", "code": 4_294_971_622_u64}});
        assert_eq!(projjson_epsg(&wrapped), None);
    }

    #[test]
    fn declared_types() {
        assert_eq!(declared_type(&["Polygon", "MultiPolygon"]), Some(GeometryType::MultiPolygon));
        assert_eq!(declared_type(&["Point"]), Some(GeometryType::Point));
        assert_eq!(declared_type(&["Point", "Polygon"]), None);
        assert_eq!(declared_type(&[]), None);
    }

    #[test]
    fn writes_geo_metadata() {
        let mut l = Layer::new("t").with_epsg(32633);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        l.add_field(FieldDef::new("d", FieldType::Date));
        l.push(Feature {
            fid: 0,
            geometry: Some(Geometry::point(500000.0, 0.0)),
            attributes: vec![FieldValue::Integer(1), FieldValue::Date("2020-01-02".into())],
        });
        l.push(Feature { fid: 1, geometry: None, attributes: vec![FieldValue::Null, FieldValue::Null] });
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let back = read_filtered(path, None).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back.crs_epsg(), Some(32633));
        assert_eq!(back.geom_type, Some(GeometryType::Point));
        assert_eq!(back.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["n", "d"]);
        assert_eq!(back.features[0].attributes, [FieldValue::Integer(1), FieldValue::Date("2020-01-02".into())]);
        assert_eq!(back.features[0].geometry, Some(Geometry::point(500000.0, 0.0)));
        assert_eq!(back.features[1].geometry, None);
    }

    /// A selection of fields reads the column chunks of those fields and of the geometry only,
    /// and their values land in the fields kept, with or without a filter.
    #[test]
    fn selected_columns_read_only_their_chunks() {
        let mut l = Layer::new("t").with_epsg(4326);
        for name in ["a", "b", "c", "d"] {
            l.add_field(FieldDef::new(name, FieldType::Integer));
        }
        for i in 0..20 {
            let attributes = (0..4).map(|k| FieldValue::Integer(i * 10 + k)).collect();
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 0.0)), attributes });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(path).unwrap()).unwrap().metadata().clone();
        let roots = |names: &[&str]| -> Vec<(u64, u64)> {
            let mut r: Vec<_> = meta.row_groups()[0]
                .columns()
                .iter()
                .filter(|c| names.contains(&c.column_descr().path().parts()[0].as_str()))
                .map(|c| c.byte_range())
                .collect();
            r.sort_unstable();
            r
        };
        for bbox in [None, Some((4.5, -1.0, 7.5, 1.0))] {
            let mut s = ParquetStream::open(|| open_file(path), "t", None, bbox, 64, None, None).unwrap();
            assert!(s.select_columns(&[2, 0]).unwrap());
            let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = announced.clone();
            let record = move |r: &[(u64, u64)]| {
                seen.lock().unwrap().extend_from_slice(r);
                Ok(())
            };
            let mut s = s.with_prefetcher((Box::new(record), u64::MAX));
            let features = s.next_batch().unwrap().unwrap();
            assert_eq!(*announced.lock().unwrap(), roots(&["a", "c", "geometry"]), "bbox {bbox:?}");
            let ids: Vec<i64> = if bbox.is_some() { (5..8).collect() } else { (0..20).collect() };
            assert_eq!(features.len(), ids.len());
            for (f, i) in features.iter().zip(ids) {
                assert_eq!(f.attributes, [FieldValue::Integer(i * 10 + 2), FieldValue::Integer(i * 10)]);
                assert_eq!(f.geometry, Some(Geometry::point(i as f64, 0.0)));
            }
            assert_eq!(s.layer.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["c", "a"]);
        }
    }

    /// A stream told to skip the geometry announces and decodes the fields' column chunks only,
    /// after a selection of fields or without one, and its features have no geometry.
    #[test]
    fn skipped_geometry_reads_only_field_chunks() {
        let mut l = Layer::new("t").with_epsg(4326);
        for name in ["a", "b", "c"] {
            l.add_field(FieldDef::new(name, FieldType::Integer));
        }
        for i in 0..20 {
            let attributes = (0..3).map(|k| FieldValue::Integer(i * 10 + k)).collect();
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 0.0)), attributes });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(path).unwrap()).unwrap().metadata().clone();
        let roots = |names: &[&str]| -> Vec<(u64, u64)> {
            let mut r: Vec<_> = meta.row_groups()[0]
                .columns()
                .iter()
                .filter(|c| names.contains(&c.column_descr().path().parts()[0].as_str()))
                .map(|c| c.byte_range())
                .collect();
            r.sort_unstable();
            r
        };
        for (select, names) in [(Some(vec![2, 0]), vec!["a", "c"]), (None, vec!["a", "b", "c"])] {
            let mut s = ParquetStream::open(|| open_file(path), "t", None, None, 64, None, None).unwrap();
            if let Some(keep) = &select {
                assert!(s.select_columns(keep).unwrap());
            }
            assert!(s.skip_geometry().unwrap());
            let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = announced.clone();
            let record = move |r: &[(u64, u64)]| {
                seen.lock().unwrap().extend_from_slice(r);
                Ok(())
            };
            let mut s = s.with_prefetcher((Box::new(record), u64::MAX));
            let features = s.next_batch().unwrap().unwrap();
            assert_eq!(*announced.lock().unwrap(), roots(&names), "{select:?}");
            assert_eq!(features.len(), 20);
            assert!(features.iter().all(|f| f.geometry.is_none()));
            let expected: Vec<FieldValue> = match &select {
                Some(_) => vec![FieldValue::Integer(72), FieldValue::Integer(70)],
                None => (0..3).map(|k| FieldValue::Integer(70 + k)).collect(),
            };
            assert_eq!(features[7].attributes, expected);
        }
    }

    /// A stream opened without columns reads the fields and the geometry, not the covering bbox
    /// column that is no output: its schema, values and ids are those of the file's rows, with and
    /// without a bbox filter, and a later `skip_geometry` or `select_columns` still works.
    #[test]
    fn default_stream_skips_the_covering_column() {
        let mut l = Layer::new("t").with_epsg(4326);
        for name in ["a", "b"] {
            l.add_field(FieldDef::new(name, FieldType::Integer));
        }
        for i in 0..20 {
            let attributes = (0..2).map(|k| FieldValue::Integer(i * 10 + k)).collect();
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 0.0)), attributes });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(path).unwrap()).unwrap().metadata().clone();
        let covering = "geometry_bbox";
        assert!(meta.row_groups()[0].columns().iter().any(|c| c.column_descr().path().parts()[0] == covering));
        let roots = |names: &[&str]| -> Vec<(u64, u64)> {
            let mut r: Vec<_> = meta.row_groups()[0]
                .columns()
                .iter()
                .filter(|c| names.contains(&c.column_descr().path().parts()[0].as_str()))
                .map(|c| c.byte_range())
                .collect();
            r.sort_unstable();
            r
        };
        // The ranges a stream announces while its first batch is read.
        let announced = |s: ParquetStream| {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let record = seen.clone();
            let record = move |r: &[(u64, u64)]| {
                record.lock().unwrap().extend_from_slice(r);
                Ok(())
            };
            let mut s = s.with_prefetcher((Box::new(record), u64::MAX));
            let features = s.next_batch().unwrap().unwrap();
            let mut ranges = std::mem::take(&mut *seen.lock().unwrap());
            ranges.sort_unstable();
            (features, ranges, s.layer.schema.fields().iter().map(|f| f.name.clone()).collect::<Vec<_>>())
        };
        for bbox in [None, Some((4.5, -1.0, 7.5, 1.0))] {
            let ids: Vec<usize> = if bbox.is_some() { (5..8).collect() } else { (0..20).collect() };
            let open = || ParquetStream::open(|| open_file(path), "t", None, bbox, 64, None, None).unwrap();
            // The file's rows, ids included.
            let (features, ranges, names) = announced(open());
            assert_eq!(names, ["a", "b"], "bbox {bbox:?}");
            assert_eq!(features.len(), ids.len());
            for (f, &i) in features.iter().zip(&ids) {
                assert_eq!(
                    (f.fid, &f.geometry, &f.attributes),
                    (i as u64, &l.features[i].geometry, &l.features[i].attributes),
                    "bbox {bbox:?}"
                );
            }
            assert_eq!(ranges, roots(&["a", "b", "geometry"]), "bbox {bbox:?}");
            // No geometry: the fields' chunks alone count the rows, not the covering column; with
            // a filter the geometry's are read too, to test the rows, and the geometry dropped.
            let mut s = open();
            assert!(s.skip_geometry().unwrap());
            let (features, ranges, _) = announced(s);
            assert_eq!(features.iter().map(|f| f.fid).collect::<Vec<_>>(), ids.iter().map(|&i| i as u64).collect::<Vec<_>>());
            assert!(features.iter().all(|f| f.geometry.is_none()));
            assert_eq!(ranges, if bbox.is_some() { roots(&["a", "b", "geometry"]) } else { roots(&["a", "b"]) }, "bbox {bbox:?}");
            // A selection after the open.
            let mut s = open();
            assert!(s.select_columns(&[1]).unwrap());
            let (features, ranges, names) = announced(s);
            assert_eq!(names, ["b"]);
            assert_eq!(ranges, roots(&["b", "geometry"]), "bbox {bbox:?}");
            assert_eq!(features[0].attributes, [FieldValue::Integer(ids[0] as i64 * 10 + 1)]);
        }
        // A file without fields: the rows are counted by a chunk that is no geometry.
        let mut bare = Layer::new("t").with_epsg(4326);
        for i in 0..20 {
            bare.push(Feature { fid: i, geometry: Some(Geometry::point(i as f64, 0.0)), attributes: vec![] });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&bare, path).unwrap();
        let mut s = ParquetStream::open(|| open_file(path), "t", None, None, 64, None, None).unwrap();
        assert_eq!(
            s.next_batch().unwrap().unwrap().iter().map(|f| f.geometry.clone()).collect::<Vec<_>>(),
            bare.features.iter().map(|f| f.geometry.clone()).collect::<Vec<_>>()
        );
        let mut s = ParquetStream::open(|| open_file(path), "t", None, None, 64, None, None).unwrap();
        assert!(s.skip_geometry().unwrap());
        assert_eq!(s.next_batch().unwrap().unwrap().len(), 20);
    }

    /// Over a link whose round trip is `UNSPLIT_ROUNDS_FROM` or more, a remote file's read-ahead
    /// rounds are fetched a request a run, in as many requests as `TERRIO_HTTP_MULTIRANGE=SERIAL`
    /// sends; over a faster link they are split into pieces fetched in parallel; a
    /// `TERRIO_HTTP_MULTIRANGE` set to a value it knows decides on either link, another value is
    /// as unset.
    #[cfg(remote)]
    #[test]
    fn read_ahead_rounds_go_unsplit_over_a_slow_link() {
        // The reopen takes the first bytes and footer from the process-wide cache: other tests'
        // stores must not evict them.
        let _serial = crate::http::cache_test_guard();
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("payload", FieldType::Text));
        // Hex digits of a pseudo-random sequence: ~8 MB that compression cannot shrink much, a
        // round of several 1 MiB pieces when split.
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..100_000u64 {
            let payload: String = (0..4)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    format!("{x:016x}")
                })
                .collect();
            l.push(Feature { fid: i, geometry: Some(Geometry::point(i as f64, 0.0)), attributes: vec![FieldValue::Text(payload)] });
        }
        let bytes = to_bytes(&l).unwrap();
        let slow = UNSPLIT_ROUNDS_FROM + std::time::Duration::from_millis(20);
        // The requests a whole read sends over a link of round trip `delay`. The file is opened
        // once before, as Python's `read_arrow` does: the reader that reads it sends its first
        // request (the whole file, one round) without one of its own having measured the link.
        let requests = |delay: std::time::Duration, multirange: Option<&str>| -> usize {
            let (base, seen) = crate::http::test_server_delayed(bytes.clone(), delay);
            // A name of its own: the round trip measured is kept by URL, and another test's server
            // may have had this port.
            let url = format!("{base}/read-ahead-over-a-{}-ms-link.parquet", delay.as_millis());
            let options: Vec<(&str, &str)> = multirange.map(|m| ("TERRIO_HTTP_MULTIRANGE", m)).into_iter().collect();
            crate::config::with_options(&options, || {
                drop(open_remote(&url, None, 65536).unwrap().unwrap());
                let mut s = open_remote(&url, None, 65536).unwrap().unwrap();
                let mut rows = 0;
                while let Some(batch) = s.next_batch().unwrap() {
                    rows += batch.len();
                }
                assert_eq!(rows, 100_000);
            });
            seen.lock().unwrap().len()
        };
        let split = requests(std::time::Duration::ZERO, None);
        let serial = requests(std::time::Duration::ZERO, Some("SERIAL"));
        assert!(split > serial, "split rounds send more requests: {split} against {serial}");
        assert_eq!(requests(slow, None), serial, "a slow link fetches rounds whole");
        assert_eq!(requests(slow, Some("PARALLEL")), split, "a set TERRIO_HTTP_MULTIRANGE decides");
        assert_eq!(requests(slow, Some("yes")), serial, "a value it does not know is as unset");
    }

    /// Listing the layer of a file reads its footer only: its data may be unreadable.
    #[test]
    fn the_layer_is_listed_from_the_footer() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("a", FieldType::Integer));
        for i in 0..1000u64 {
            l.push(Feature {
                fid: i,
                geometry: Some(Geometry::point(i as f64 / 10.0, 0.0)),
                attributes: vec![FieldValue::Integer(i as i64)],
            });
        }
        let mut bytes = to_bytes(&l).unwrap();
        let footer = u32::from_le_bytes(bytes[bytes.len() - 8..][..4].try_into().unwrap()) as usize + 8;
        let data = bytes.len() - footer;
        bytes[4..data].fill(0xff);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my places.parquet");
        std::fs::write(&path, &bytes).unwrap();
        let path = path.to_str().unwrap();
        assert!(crate::open_vector(path, &Default::default()).is_err());
        assert_eq!(crate::list_layers(path).unwrap(), ["my places"]);
        #[cfg(remote)]
        {
            let (base, _) = crate::http::test_server(bytes);
            assert_eq!(crate::list_layers(&format!("{base}/listed-from-the-footer.parquet")).unwrap(), ["listed-from-the-footer"]);
        }
    }

    /// Over a slow link with a small cache, a read of some columns fetches its batches unsplit,
    /// the small chunks between the column chunks with them, and the cache holds each batch: no
    /// byte is requested again that the split read does not request again.
    #[cfg(remote)]
    #[test]
    fn unsplit_rounds_fit_a_small_cache() {
        // The reopen takes the first bytes and footer from the process-wide cache: other tests'
        // stores must not evict them.
        let _serial = crate::http::cache_test_guard();
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("a", FieldType::Text));
        l.add_field(FieldDef::new("tiny", FieldType::Integer));
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..150_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            l.push(Feature {
                fid: i,
                geometry: Some(Geometry::point(0.0, 0.0)),
                attributes: vec![
                    FieldValue::Text((0..8).map(|k| format!("{:016x}", x.rotate_left(8 * k))).collect()),
                    FieldValue::Integer((i % 3) as i64),
                ],
            });
        }
        let bytes = to_bytes(&l).unwrap();
        // The ranges a read of column `a` requests over a link of round trip `delay`, through an
        // 8 MiB cache, smaller than the ~9.5 MB file: batches of up to half the cache, split in
        // pieces over a fast link.
        let ranges = |delay: std::time::Duration| -> Vec<(u64, u64)> {
            let (base, seen) = crate::http::test_server_delayed(bytes.clone(), delay);
            let url = format!("{base}/unsplit-in-a-small-cache-{}.parquet", delay.as_millis());
            crate::config::with_options(&[("TERRIO_HTTP_CACHE_SIZE", "8388608")], || {
                let options = crate::arrow::GeoParquetReadOptions { columns: Some(vec!["a".into()]), ..Default::default() };
                let rows: usize = crate::arrow::open_geoparquet(&url, &options).unwrap().map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(rows, 150_000);
            });
            let seen = seen.lock().unwrap();
            let ranges = seen.iter().flatten().map(|r| r.trim_start_matches("bytes=").split_once('-').unwrap());
            ranges.map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())).collect()
        };
        // The bytes requested more than once.
        let again = |ranges: &[(u64, u64)]| -> u64 {
            let mut bytes: Vec<u64> = ranges.iter().flat_map(|&(a, b)| a..=b).collect();
            let n = bytes.len();
            bytes.sort_unstable();
            bytes.dedup();
            (n - bytes.len()) as u64
        };
        let split = ranges(std::time::Duration::ZERO);
        let unsplit = ranges(UNSPLIT_ROUNDS_FROM + std::time::Duration::from_millis(20));
        assert!(unsplit.len() < split.len(), "fewer requests unsplit: {unsplit:?} against {split:?}");
        assert_eq!(again(&unsplit), again(&split), "no byte fetched again for the unsplit batches: {unsplit:?} against {split:?}");
    }

    /// `-nlt NONE` on a remote GeoParquet file, in a conversion and in an SQL query, fetches no
    /// geometry column chunk, except bytes the open's footer read covers, and the outputs have no
    /// geometry. Without it, a query keeps the geometry it does not name, as GDAL's OGR SQL does,
    /// and fetches only the columns it names.
    #[cfg(remote)]
    #[test]
    fn dropped_geometry_is_not_fetched_remotely() {
        use crate::ops::vector_filter::{GeometryConversion, VectorTranslateOptions};
        let mut l = Layer::new("parcels").with_epsg(4326);
        for name in ["foglio", "particella", "tipo", "payload"] {
            l.add_field(FieldDef::new(name, FieldType::Text));
        }
        for i in 0..2000u64 {
            // Polygons of 200 vertices: the geometry column outweighs the fields.
            let ring: Vec<Coord> = (0..=200)
                .map(|k| {
                    let a = std::f64::consts::TAU * (k % 200) as f64 / 200.0;
                    Coord::xy(i as f64 + a.cos() * 0.4, a.sin() * 0.4)
                })
                .collect();
            let attributes = vec![
                FieldValue::Text(format!("{:04}", i / 100)),
                FieldValue::Text(format!("{:04}", i % 100)),
                FieldValue::Text("particella".into()),
                FieldValue::Text(format!("{i:0>40}")),
            ];
            l.push(Feature { fid: i, geometry: Some(Geometry::polygon(ring, vec![])), attributes });
        }
        let bytes = to_bytes(&l).unwrap();
        let size = bytes.len() as u64;
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let geometry: Vec<(u64, u64)> = meta
            .row_groups()
            .iter()
            .flat_map(|g| g.columns().iter().filter(|c| c.column_descr().path().parts()[0] == "geometry").map(|c| c.byte_range()))
            .collect();
        let geometry_bytes: u64 = geometry.iter().map(|r| r.1).sum();
        assert!(geometry_bytes * 2 > size, "the geometry is most of the file: {geometry_bytes} of {size}");
        let (base, seen) = crate::http::test_server(bytes);
        // The `TERRIO_HTTP_BLOCK_SIZE` the reads below set.
        let block = 4096;
        // The open fetches the whole blocks of the file's last 8 with its footer, whatever they
        // hold.
        let footer_read = size.saturating_sub(8 * block).div_ceil(block) * block;
        // The bytes requests since `before` read, and those of them in geometry column chunks
        // before the open's footer read.
        let fetched = |before: usize| -> (u64, u64) {
            let requests = seen.lock().unwrap();
            let ranges: Vec<(u64, u64)> = requests[before..]
                .iter()
                .map(|r| {
                    let (a, b) = r.as_deref().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                    (a.parse().unwrap(), b.parse::<u64>().unwrap().min(size - 1))
                })
                .collect();
            let total = ranges.iter().map(|&(a, b)| b - a + 1).sum();
            let in_geometry = ranges
                .iter()
                .flat_map(|&(a, b)| {
                    geometry.iter().map(move |&(start, len)| (b + 1).min(start + len).min(footer_read).saturating_sub(a.max(start)))
                })
                .sum();
            (total, in_geometry)
        };
        let dir = tempfile::tempdir().unwrap();
        let none = Some(GeometryConversion::NoGeometry);
        let where_clause = "foglio = '0007'";
        crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            // A conversion, with and without a selection of fields.
            for select in [Some(vec!["foglio".to_string(), "particella".to_string(), "tipo".to_string()]), None] {
                let before = seen.lock().unwrap().len();
                let output = dir.path().join("convert.csv");
                let options = crate::stream::ConvertOptions {
                    translate: VectorTranslateOptions {
                        where_clause: Some(where_clause.into()),
                        select: select.clone(),
                        geometry_type: none,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                crate::stream::convert(&format!("{base}/convert.parquet"), output.to_str().unwrap(), &options).unwrap();
                let csv = std::fs::read_to_string(&output).unwrap();
                let header = if select.is_some() { "foglio,particella,tipo" } else { "foglio,particella,tipo,payload" };
                assert_eq!(csv.lines().next(), Some(header));
                assert_eq!(csv.lines().count(), 101);
                assert!(csv.lines().nth(1).unwrap().starts_with("0007,0000,particella"), "{csv}");
                let (total, in_geometry) = fetched(before);
                // Blocks at the edges of the chunks read may overlap a geometry chunk.
                assert!(in_geometry <= 2 * block * geometry.len() as u64, "{in_geometry} geometry bytes fetched of {total}");
                assert!(total * 4 < geometry_bytes, "fetched {total} bytes, the geometry has {geometry_bytes}");
            }

            // An SQL query naming no geometry, with -nlt NONE.
            let before = seen.lock().unwrap().len();
            let sql = format!("SELECT foglio, particella FROM parcels WHERE {where_clause} ORDER BY particella DESC");
            let result = crate::ops::sql::query_path_with(&format!("{base}/sql/parcels.parquet"), &sql, &Default::default(), none).unwrap();
            assert_eq!(result.features.len(), 100);
            assert!(result.features.iter().all(|f| f.geometry.is_none()));
            assert!(result.geom_type.is_none() && result.crs.is_none());
            assert_eq!(result.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["foglio", "particella"]);
            assert_eq!(result.features[0].attributes, [FieldValue::Text("0007".into()), FieldValue::Text("0099".into())]);
            assert_eq!(result.features[0].fid, 799);
            let (total, in_geometry) = fetched(before);
            assert!(in_geometry <= 2 * block * geometry.len() as u64, "{in_geometry} geometry bytes fetched of {total}");
            assert!(total * 4 < geometry_bytes, "fetched {total} bytes, the geometry has {geometry_bytes}");

            // A count, which names no field, and `*`, with and without a WHERE clause, read no
            // geometry with -nlt NONE either.
            for (k, sql) in [
                "SELECT COUNT(*) AS n FROM parcels",
                "SELECT COUNT(*) AS n FROM parcels WHERE foglio = '0007'",
                "SELECT * FROM parcels",
                "SELECT * FROM parcels WHERE foglio = '0007'",
            ]
            .into_iter()
            .enumerate()
            {
                let before = seen.lock().unwrap().len();
                let result =
                    crate::ops::sql::query_path_with(&format!("{base}/q{k}/parcels.parquet"), sql, &Default::default(), none).unwrap();
                assert!(result.features.iter().all(|f| f.geometry.is_none()), "{sql}");
                if sql.starts_with("SELECT COUNT") {
                    assert!(matches!(result.features[0].attributes[0], FieldValue::Integer(2000 | 100)), "{sql}");
                } else {
                    assert_eq!(result.schema.len(), 4, "{sql}");
                }
                let (total, in_geometry) = fetched(before);
                assert!(in_geometry <= 2 * block * geometry.len() as u64, "{sql}: {in_geometry} geometry bytes fetched of {total}");
            }

            // A query that uses the geometry reads it, even when the result drops it.
            #[cfg(feature = "vector-ops")]
            {
                let sql = format!("SELECT foglio FROM parcels WHERE {where_clause} AND ST_Area(geometry) > 0");
                let result =
                    crate::ops::sql::query_path_with(&format!("{base}/area/parcels.parquet"), &sql, &Default::default(), none).unwrap();
                assert_eq!(result.features.len(), 100);
                assert!(result.features.iter().all(|f| f.geometry.is_none()));
            }

            // Without -nlt NONE, the query keeps the geometry, as OGR SQL does.
            let before = seen.lock().unwrap().len();
            let sql = format!("SELECT particella FROM parcels WHERE {where_clause}");
            let result = crate::ops::sql::query_path(&format!("{base}/keep/parcels.parquet"), &sql, &Default::default()).unwrap();
            assert_eq!(result.features.len(), 100);
            assert!(result.features.iter().all(|f| f.geometry.is_some()));
            assert_eq!(result.crs_epsg(), Some(4326));
            let (_, in_geometry) = fetched(before);
            assert!(in_geometry > 0);
        });
    }

    /// The reader WASI uses, as it has no `File::try_clone`, reads what a `File` does.
    #[test]
    fn shared_file_reads_like_a_file() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("name", FieldType::Text));
        for i in 0..50 {
            l.push(Feature {
                fid: i,
                geometry: Some(Geometry::point(i as f64, -(i as f64))),
                attributes: vec![FieldValue::Text(format!("feature {i}"))],
            });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let open = || SharedFile::new(std::fs::File::open(path).unwrap());
        let back = parse_source(open, "t", None, Some((10.0, -20.0, 20.0, -10.0)), None).unwrap();
        let expected = read_filtered(path, Some((10.0, -20.0, 20.0, -10.0))).unwrap();
        assert_eq!(back.len(), 11);
        let rows = |l: &Layer| l.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        assert_eq!(rows(&back), rows(&expected));
        assert_eq!(back.crs_epsg(), Some(4326));

        use parquet::file::reader::ChunkReader;
        let shared = open().unwrap();
        let len = parquet::file::reader::Length::len(&shared);
        assert_eq!(&shared.get_bytes(len - 4, 4).unwrap()[..], b"PAR1");
        assert!(shared.get_bytes(len - 4, 5).is_err(), "a read past the end is refused");
        assert!(shared.get_bytes(u64::MAX, 1).is_err());
    }

    #[test]
    fn write_preserves_m_and_zm_coordinates() {
        let mut layer = Layer::new("measured").with_epsg(4326);
        layer.push(Feature {
            fid: 1,
            geometry: Some(Geometry::LineString(vec![
                crate::vector::Coord { x: 0.0, y: 0.0, z: Some(1.0), m: Some(10.0) },
                crate::vector::Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(20.0) },
            ])),
            attributes: Vec::new(),
        });
        layer.push(Feature {
            fid: 2,
            geometry: Some(Geometry::Point(crate::vector::Coord { x: 5.0, y: 6.0, z: None, m: Some(42.5) })),
            attributes: Vec::new(),
        });
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&layer, path).unwrap();
        let back = read_filtered(path, None).unwrap();
        assert_eq!(back.len(), 2);
        match back.features[0].geometry.as_ref() {
            Some(Geometry::LineString(coords)) => {
                assert_eq!((coords[0].z, coords[0].m), (Some(1.0), Some(10.0)));
                assert_eq!((coords[1].z, coords[1].m), (Some(3.0), Some(20.0)));
            }
            other => panic!("expected LineString ZM, got {other:?}"),
        }
        match back.features[1].geometry.as_ref() {
            Some(Geometry::Point(c)) => assert_eq!((c.z, c.m), (None, Some(42.5))),
            other => panic!("expected Point M, got {other:?}"),
        }

        // Verify the GeoParquet 1.1 `geo` footer metadata matches the M/ZM WKB dimensions.
        use parquet::file::reader::FileReader;
        let reader = parquet::file::reader::SerializedFileReader::new(std::fs::File::open(path).unwrap()).unwrap();
        let kv = reader.metadata().file_metadata().key_value_metadata().unwrap();
        let geo_str = kv.iter().find(|entry| entry.key == "geo").and_then(|entry| entry.value.as_deref()).unwrap();
        let geo_json: serde_json::Value = serde_json::from_str(geo_str).unwrap();
        let gtypes: Vec<&str> =
            geo_json["columns"]["geometry"]["geometry_types"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(gtypes, vec!["LineString ZM", "Point M"]);
    }

    /// The covering column's chunks carry min/max statistics in every row group, and the footer
    /// declares the column order Arrow C++ (GDAL, pyarrow) understands for them: with the
    /// `parquet` crate's `IEEE_754_TOTAL_ORDER` those readers drop the statistics and cannot skip
    /// row groups by a bounding box. The footer's other columns keep their order.
    #[test]
    fn covering_columns_declare_the_type_defined_order_with_statistics() {
        use parquet::basic::ColumnOrder;
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        for i in 0..40u64 {
            let ring = vec![Coord::xy(i as f64, 0.0), Coord::xy(i as f64 + 1.0, 0.0), Coord::xy(i as f64, 1.0), Coord::xy(i as f64, 0.0)];
            l.push(Feature { fid: i, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![FieldValue::Integer(i as i64)] });
        }
        let mut options = ParquetOptions::default();
        options.set("ROW_GROUP_SIZE", "10").unwrap();
        let bytes = to_bytes_with(&l, &options).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        assert_eq!(meta.num_row_groups(), 4);
        let orders = meta.file_metadata().column_orders().unwrap();
        let descr = meta.file_metadata().schema_descr();
        let mut covering = 0;
        for (i, order) in orders.iter().enumerate() {
            assert!(!matches!(order, ColumnOrder::IEEE_754_TOTAL_ORDER), "column {}", descr.column(i).path());
            if descr.column(i).path().parts()[0] == "geometry_bbox" {
                covering += 1;
                for (g, rg) in meta.row_groups().iter().enumerate() {
                    let stats = rg.column(i).statistics().unwrap();
                    assert!(stats.min_bytes_opt().is_some() && stats.max_bytes_opt().is_some(), "row group {g}");
                }
            }
        }
        assert_eq!(covering, 4);
        // The row groups' bounds are still read from them.
        let bounds = group_bboxes(&meta, Some([2, 3, 4, 5]));
        assert_eq!(bounds[1], Some([10.0, 0.0, 20.0, 1.0]));
        let back = parse(bytes, "t").unwrap();
        assert_eq!(back.features.len(), 40);
    }

    /// A table of 130 Float columns (a list of 133 column orders, whose Thrift size takes two
    /// bytes) keeps every Float chunk's min/max and declares no `IEEE_754_TOTAL_ORDER`.
    #[test]
    fn wide_tables_keep_their_float_statistics() {
        use parquet::basic::ColumnOrder;
        let mut l = Layer::new("t").with_epsg(4326);
        for c in 0..130 {
            l.add_field(FieldDef::new(format!("f{c}"), if c == 7 { FieldType::Text } else { FieldType::Float }));
        }
        for i in 0..20u64 {
            let ring = vec![Coord::xy(i as f64, 0.0), Coord::xy(i as f64 + 1.0, 0.0), Coord::xy(i as f64, 1.0), Coord::xy(i as f64, 0.0)];
            let attributes = (0..130)
                .map(|c| if c == 7 { FieldValue::Text(format!("t{i}")) } else { FieldValue::Float(i as f64 + c as f64 / 8.0) })
                .collect();
            l.push(Feature { fid: i, geometry: Some(Geometry::polygon(ring, vec![])), attributes });
        }
        let bytes = to_bytes(&l).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let orders = meta.file_metadata().column_orders().unwrap();
        assert_eq!(orders.len(), 130 + 1 + 4);
        assert!(orders.iter().all(|o| !matches!(o, ColumnOrder::IEEE_754_TOTAL_ORDER)));
        let mut floats = 0;
        for (i, column) in meta.row_group(0).columns().iter().enumerate() {
            if matches!(column.column_type(), parquet::basic::Type::FLOAT | parquet::basic::Type::DOUBLE) {
                floats += 1;
                let stats = column.statistics().unwrap();
                assert!(stats.min_bytes_opt().is_some() && stats.max_bytes_opt().is_some(), "column {i}");
            }
        }
        assert_eq!(floats, 129 + 4);
        let back = parse(bytes, "t").unwrap();
        assert_eq!(back.features.len(), 20);
        for (a, b) in back.features.iter().zip(&l.features) {
            assert_eq!(a.attributes, b.attributes);
        }
    }

    /// The min/max written for Float columns: NaN is left out of the bounds of a chunk that has
    /// other values, -0.0 is a minimum and +0.0 a maximum, and a chunk of only NaN keeps NaN
    /// bounds (which Arrow C++ ignores). The bounds read back are what readers prune with.
    #[test]
    fn float_bounds_of_nan_and_signed_zero_are_pinned() {
        use parquet::file::statistics::Statistics;
        let nan = f64::NAN;
        let groups: [[f64; 4]; 5] = [[1.0, nan, -2.0, 3.0], [-0.0, 0.0, -0.0, 0.0], [nan; 4], [0.0; 4], [-0.0; 4]];
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("v", FieldType::Float));
        for (i, v) in groups.iter().flatten().enumerate() {
            let ring = vec![Coord::xy(i as f64, 0.0), Coord::xy(i as f64 + 1.0, 0.0), Coord::xy(i as f64, 1.0), Coord::xy(i as f64, 0.0)];
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![FieldValue::Float(*v)] });
        }
        let mut options = ParquetOptions::default();
        options.set("ROW_GROUP_SIZE", "4").unwrap();
        let bytes = to_bytes_with(&l, &options).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().metadata().clone();
        let bounds: Vec<(u64, u64)> = meta
            .row_groups()
            .iter()
            .map(|g| match g.column(0).statistics().unwrap() {
                Statistics::Double(s) => (s.min_opt().unwrap().to_bits(), s.max_opt().unwrap().to_bits()),
                other => panic!("{other:?}"),
            })
            .collect();
        let bits = |a: f64, b: f64| (a.to_bits(), b.to_bits());
        assert_eq!(bounds[0], bits(-2.0, 3.0));
        assert_eq!(bounds[1], bits(-0.0, 0.0));
        assert_eq!(bounds[3], bits(0.0, 0.0));
        assert_eq!(bounds[4], bits(-0.0, -0.0));
        assert!(f64::from_bits(bounds[2].0).is_nan() && f64::from_bits(bounds[2].1).is_nan());
    }

    /// `COMPRESSION` and `ROW_GROUP_SIZE` set the codec of every column chunk and the rows of the
    /// row groups (the footer keeps no level); whatever the codec the rows read back are those
    /// written, and the default is
    /// Snappy in groups of 65,536 rows.
    #[test]
    fn write_options_set_the_codec_and_the_row_group_size() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("n", FieldType::Text));
        for i in 0..25u64 {
            let (x, y) = (i as f64, (i * 2) as f64);
            l.push(Feature { fid: i, geometry: Some(Geometry::point(x, y)), attributes: vec![FieldValue::Text(format!("row {i}"))] });
        }
        let layout = |options: &ParquetOptions| {
            let bytes = to_bytes_with(&l, options).unwrap();
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap();
            let meta = builder.metadata().clone();
            let codecs: Vec<_> = meta.row_group(0).columns().iter().map(|c| c.compression()).collect();
            let rows: Vec<_> = meta.row_groups().iter().map(|g| g.num_rows()).collect();
            let back = parse(bytes, "t").unwrap();
            assert_eq!(back.features.len(), 25);
            for (a, b) in back.features.iter().zip(&l.features) {
                assert_eq!((&a.geometry, &a.attributes), (&b.geometry, &b.attributes));
            }
            (codecs, rows)
        };
        let (codecs, rows) = layout(&ParquetOptions::default());
        assert!(codecs.iter().all(|c| *c == Compression::SNAPPY), "{codecs:?}");
        assert_eq!(rows, [25]);
        let mut o = ParquetOptions::default();
        o.set("ROW_GROUP_SIZE", "10").unwrap();
        assert_eq!(layout(&o).1, [10, 10, 5]);
        for (name, level, expected) in [
            ("NONE", None, Compression::UNCOMPRESSED),
            ("GZIP", None, Compression::GZIP(GzipLevel::try_new(9).unwrap())),
            ("GZIP", Some("3"), Compression::GZIP(GzipLevel::try_new(3).unwrap())),
            ("BROTLI", None, Compression::BROTLI(BrotliLevel::try_new(8).unwrap())),
            ("LZ4_RAW", None, Compression::LZ4_RAW),
            ("LZ4_HADOOP", None, Compression::LZ4),
        ] {
            let mut o = ParquetOptions::default();
            o.set("COMPRESSION", name).unwrap();
            if let Some(level) = level {
                o.set("COMPRESSION_LEVEL", level).unwrap();
            }
            let (codecs, _) = layout(&o);
            // A footer does not keep the level.
            assert!(codecs.iter().all(|c| std::mem::discriminant(c) == std::mem::discriminant(&expected)), "{name}: {codecs:?}");
        }
        // ZSTD in every build: with the zstd C library (`libzstd`), else with `zrip`.
        for level in [None, Some("1"), Some("9")] {
            let mut o = ParquetOptions::default();
            o.set("COMPRESSION", "ZSTD").unwrap();
            o.set("ROW_GROUP_SIZE", "10").unwrap();
            if let Some(level) = level {
                o.set("COMPRESSION_LEVEL", level).unwrap();
            }
            let (codecs, rows) = layout(&o);
            assert!(codecs.iter().all(|c| matches!(c, Compression::ZSTD(_))), "{codecs:?}");
            assert_eq!(rows, [10, 10, 5]);
        }
    }

    /// A bounding-box read returns the features whose geometry meets the box: the covering, rounded
    /// outward to Float32 (0.5 at 5,000,000), may reach a box that its geometry does not.
    #[test]
    fn bbox_reads_are_exact_where_the_float32_step_is_coarse() {
        let c = |x: f64, y: f64| Coord { x, y, z: None, m: None };
        let mut l = Layer::new("t").with_epsg(32631);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        // Feature 0 ends at x = 5000000.1, y = 6000000.1; feature 1 is far away.
        for (i, (x, y)) in [(5_000_000.0, 6_000_000.0), (5_100_000.0, 6_100_000.0)].into_iter().enumerate() {
            let ring = vec![c(x, y), c(x + 0.1, y), c(x + 0.1, y + 0.1), c(x, y)];
            l.push(Feature {
                fid: i as u64,
                geometry: Some(Geometry::polygon(ring, vec![])),
                attributes: vec![FieldValue::Integer(i as i64)],
            });
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        // 0.3 beyond the feature's xmax, then beyond its ymax, then touching it, then overlapping it.
        for (rect, expected) in [
            ((5_000_000.4, 5_999_999.0, 5_000_001.0, 6_000_001.0), 0),
            ((4_999_999.0, 6_000_000.4, 5_000_001.0, 6_000_001.0), 0),
            ((5_000_000.1, 6_000_000.1, 5_000_001.0, 6_000_001.0), 1),
            ((5_000_000.05, 6_000_000.05, 5_000_001.0, 6_000_001.0), 1),
        ] {
            assert_eq!(read_filtered(path, Some(rect)).unwrap().len(), expected, "read_filtered {rect:?}");
            for columns in [None, Some(vec!["n".to_string()])] {
                let mut s = ParquetStream::open(|| open_file(path), "t", None, Some(rect), 64, None, columns.as_deref()).unwrap();
                if columns.is_some() {
                    s.skip_geometry().unwrap();
                }
                assert_eq!(s.read_all().unwrap().len(), expected, "stream {columns:?} {rect:?}");
                let options = crate::arrow::GeoParquetReadOptions { bbox: Some(rect), columns, ..Default::default() };
                let rows: usize = crate::arrow::open_geoparquet(path, &options).unwrap().map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(rows, expected, "arrow {:?} {rect:?}", options.columns);
            }
        }
    }

    /// The covering bbox is Float32 as GDAL writes it, and each box contains its geometry: the
    /// minimums round down and the maximums up (never to the nearest), so the row group statistics
    /// of the covering columns cannot prune a row group that holds a matching geometry.
    #[test]
    fn covering_bbox_is_float32_and_contains_its_geometry() {
        for v in [0.1, -0.1, 28624.14, -28624.14, 0.5, -3.0, 1e-30, 16777217.0, 3.4e38, -3.4e38] {
            let (lo, hi) = (f32_below(v), f32_above(v));
            assert!(f64::from(lo) <= v && v <= f64::from(hi), "{v}");
            assert!(f64::from(lo.next_up()) > v || f64::from(lo) == v, "{v} is not the tightest minimum");
            assert!(f64::from(hi.next_down()) < v || f64::from(hi) == v, "{v} is not the tightest maximum");
        }
        // Past the f32 range the bound is infinite or the largest float: it still contains the value.
        assert_eq!(f32_below(-1e39), f32::NEG_INFINITY);
        assert_eq!(f32_below(1e39), f32::MAX);
        assert_eq!(f32_above(1e39), f32::INFINITY);
        assert_eq!(f32_above(-1e39), f32::MIN);
        let c = |x: f64, y: f64| Coord { x, y, z: None, m: None };
        let mut l = Layer::new("t").with_epsg(4326);
        let mut extents = Vec::new();
        for i in 0..6u64 {
            // The last two features sit far from the others, in a row group of their own.
            let (x, y) = if i < 4 { (0.1 + i as f64 * 0.37, -0.3 - i as f64 * 0.11) } else { (100.7 + i as f64, 45.3) };
            let ring = vec![c(x, y), c(x + 0.123_456_7, y), c(x + 0.123_456_7, y + 0.234_567_8), c(x, y)];
            extents.push([x, y, x + 0.123_456_7, y + 0.234_567_8]);
            l.push(Feature { fid: i, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![] });
        }
        let mut o = ParquetOptions::default();
        o.set("ROW_GROUP_SIZE", "4").unwrap();
        let bytes = bytes::Bytes::from(to_bytes_with(&l, &o).unwrap());
        let builder = ParquetRecordBatchReaderBuilder::try_new(bytes.clone()).unwrap();
        let meta = builder.metadata().clone();
        let mut rows = 0;
        for batch in builder.build().unwrap() {
            let batch = batch.unwrap();
            let s = batch.column_by_name("geometry_bbox").unwrap().as_struct();
            let col = |n: &str| {
                let a = s.column_by_name(n).unwrap();
                assert_eq!(a.data_type(), &DataType::Float32, "{n}");
                a.as_primitive::<Float32Type>().values().to_vec()
            };
            let (x0, y0, x1, y1) = (col("xmin"), col("ymin"), col("xmax"), col("ymax"));
            for i in 0..batch.num_rows() {
                let e = extents[rows + i];
                assert!(f64::from(x0[i]) <= e[0] && f64::from(y0[i]) <= e[1], "row {}", rows + i);
                assert!(f64::from(x1[i]) >= e[2] && f64::from(y1[i]) >= e[3], "row {}", rows + i);
            }
            rows += batch.num_rows();
        }
        assert_eq!(rows, 6);
        // The row group bounds, read from the Float32 statistics, contain their geometries.
        let leaves = covering_leaves(&meta, &file_geo(&meta));
        let groups = group_bboxes(&meta, leaves);
        assert_eq!(groups.len(), 2);
        for (g, rows) in groups.iter().zip([0..4, 4..6]) {
            let g = g.expect("a covering bound");
            for e in &extents[rows] {
                assert!(g[0] <= e[0] && g[1] <= e[1] && g[2] >= e[2] && g[3] >= e[3], "group {g:?} does not contain {e:?}");
            }
        }
        // A box that touches a geometry's exact extent keeps it, and one past it does not.
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&l, path).unwrap();
        let [_, _, x1, y1] = extents[5];
        assert_eq!(read_filtered(path, Some((x1, y1, x1 + 1.0, y1 + 1.0))).unwrap().len(), 1);
        assert_eq!(read_filtered(path, Some((x1 + 1e-3, y1, x1 + 1.0, y1 + 1.0))).unwrap().len(), 0);
    }

    /// `GEOMETRY_ENCODING=GEOARROW` writes the geometries in GeoArrow's native encoding of their
    /// type (named in the `geo` metadata, with the covering column of WKB output): every type reads
    /// back as the WKB file's geometries do, and a bounding-box read selects the same rows.
    #[test]
    fn geoarrow_geometry_encoding_reads_back_as_wkb_does() {
        let c = |x: f64, y: f64| Coord::xy(x, y);
        let ring = |x: f64| vec![c(x, 0.0), c(x + 1.0, 0.0), c(x + 1.0, 1.0), c(x, 0.0)];
        let layers: [(&str, Vec<Option<Geometry>>); 6] = [
            ("point", vec![Some(Geometry::point(1.0, 2.0)), None, Some(Geometry::point(30.0, 4.0))]),
            (
                "linestring",
                vec![
                    Some(Geometry::LineString(vec![c(0.0, 0.0), c(5.0, 5.0)])),
                    None,
                    Some(Geometry::LineString(vec![c(30.0, 0.0), c(31.0, 2.0)])),
                ],
            ),
            ("polygon", vec![Some(Geometry::polygon(ring(0.0), vec![])), None, Some(Geometry::polygon(ring(30.0), vec![]))]),
            (
                "multipoint",
                vec![Some(Geometry::MultiPoint(vec![c(1.0, 1.0), c(2.0, 2.0)])), None, Some(Geometry::MultiPoint(vec![c(30.0, 1.0)]))],
            ),
            (
                "multilinestring",
                vec![
                    Some(Geometry::MultiLineString(vec![vec![c(0.0, 0.0), c(1.0, 1.0)], vec![c(2.0, 2.0), c(3.0, 3.0)]])),
                    None,
                    Some(Geometry::MultiLineString(vec![vec![c(30.0, 0.0), c(31.0, 1.0)]])),
                ],
            ),
            (
                "multipolygon",
                vec![
                    Some(Geometry::MultiPolygon(vec![(Ring(ring(0.0)), vec![]), (Ring(ring(5.0)), vec![])])),
                    None,
                    Some(Geometry::MultiPolygon(vec![(Ring(ring(30.0)), vec![])])),
                ],
            ),
        ];
        // GDAL names the interleaved layouts `geoarrow.point` and so on in the `geo` metadata.
        for (encoding, prefix) in [("GEOARROW", ""), ("GEOARROW_INTERLEAVED", "geoarrow.")] {
            let mut native = ParquetOptions::default();
            assert!(native.set("GEOMETRY_ENCODING", encoding).unwrap());
            native.set("ROW_GROUP_SIZE", "2").unwrap();
            let mut wkb = native.clone();
            wkb.set("GEOMETRY_ENCODING", "WKB").unwrap();
            for (name, geometries) in layers.clone() {
                let mut l = Layer::new("t").with_epsg(4326);
                l.add_field(FieldDef::new("n", FieldType::Integer));
                for (i, g) in geometries.into_iter().enumerate() {
                    l.push(Feature { fid: i as u64, geometry: g, attributes: vec![FieldValue::Integer(i as i64)] });
                }
                let (a, b) = (to_bytes_with(&l, &wkb).unwrap(), to_bytes_with(&l, &native).unwrap());
                let geo = |bytes: &[u8]| {
                    let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.to_vec())).unwrap().metadata().clone();
                    let kv = meta.file_metadata().key_value_metadata().unwrap().iter().find(|k| k.key == "geo").unwrap();
                    serde_json::from_str::<Value>(kv.value.as_deref().unwrap()).unwrap()["columns"]["geometry"].clone()
                };
                let (gw, gn) = (geo(&a), geo(&b));
                assert_eq!(gw["encoding"], "WKB");
                assert_eq!(gn["encoding"], format!("{prefix}{name}"));
                // The rest of the column's metadata is the WKB file's.
                let strip = |mut g: Value| {
                    g.as_object_mut().unwrap().remove("encoding");
                    g
                };
                assert_eq!(strip(gw), strip(gn), "{name}");
                let (back_wkb, back_native) = (parse(a.clone(), "t").unwrap(), parse(b.clone(), "t").unwrap());
                assert_eq!(back_native.features.len(), 3);
                for (x, y) in back_wkb.features.iter().zip(&back_native.features) {
                    assert_eq!((&x.geometry, &x.attributes), (&y.geometry, &y.attributes), "{name}");
                }
                assert_eq!(back_native.geom_type, back_wkb.geom_type, "{name}");
                let file = tempfile::NamedTempFile::new().unwrap();
                std::fs::write(file.path(), &b).unwrap();
                let path = file.path().to_str().unwrap();
                // Two row groups of two rows: the box keeps the last feature only.
                let filtered = read_filtered(path, Some((29.0, -1.0, 40.0, 10.0))).unwrap();
                assert_eq!(filtered.features.iter().map(|f| f.fid).collect::<Vec<_>>(), [2], "{name}");
            }
        }
    }

    /// `GEOMETRY_ENCODING=GEOARROW_INTERLEAVED` stores the coordinates of a vertex in a fixed-size list of
    /// 2, 3 or 4 doubles (x and y, then Z, then M) where `GEOARROW` has a struct, as GDAL 3.13.3 writes
    /// them; the `geo` metadata names `geoarrow.<type>`. The Arrow reader tags the column with the same
    /// extension name, and a null geometry stays null.
    #[test]
    fn geoarrow_interleaved_stores_each_vertex_in_a_fixed_size_list() {
        let c = |x: f64, y: f64, z: Option<f64>| Coord { x, y, z, m: None };
        let ring = |z: Option<f64>| Ring(vec![c(0.0, 0.0, z), c(1.0, 0.0, z), c(1.0, 1.0, z)]);
        let mut o = ParquetOptions::default();
        o.set("GEOMETRY_ENCODING", "GEOARROW_INTERLEAVED").unwrap();
        for (z, n) in [(None, 2), (Some(7.0), 3)] {
            let geometries = [
                (Geometry::Point(c(1.0, 2.0, z)), 0, "point"),
                (Geometry::LineString(vec![c(0.0, 0.0, z), c(1.0, 1.0, z)]), 1, "linestring"),
                (Geometry::Polygon { exterior: ring(z), interiors: vec![] }, 2, "polygon"),
                (Geometry::MultiPoint(vec![c(0.0, 0.0, z), c(1.0, 1.0, z)]), 1, "multipoint"),
                (Geometry::MultiLineString(vec![vec![c(0.0, 0.0, z), c(1.0, 1.0, z)]]), 2, "multilinestring"),
                (Geometry::MultiPolygon(vec![(ring(z), vec![])]), 3, "multipolygon"),
            ];
            for (g, depth, name) in geometries {
                let mut l = Layer::new("t").with_epsg(4326);
                l.push(Feature { fid: 0, geometry: Some(g.clone()), attributes: vec![] });
                l.push(Feature { fid: 1, geometry: None, attributes: vec![] });
                let bytes = to_bytes_with(&l, &o).unwrap();
                // The Arrow type: `depth` lists around fixed-size lists of `n` doubles.
                let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap();
                let mut t = builder.schema().field_with_name("geometry").unwrap().data_type().clone();
                for _ in 0..depth {
                    let DataType::List(f) = t else { panic!("{name}: {t:?}") };
                    t = f.data_type().clone();
                }
                assert!(matches!(&t, DataType::FixedSizeList(f, k) if *k == n && f.data_type() == &DataType::Float64), "{name}: {t:?}");
                let geo = builder.metadata().file_metadata().key_value_metadata().unwrap().iter().find(|k| k.key == "geo").unwrap();
                let geo: Value = serde_json::from_str(geo.value.as_deref().unwrap()).unwrap();
                assert_eq!(geo["columns"]["geometry"]["encoding"], format!("geoarrow.{name}"));
                // Read back through the layer reader and the Arrow reader.
                let back = parse(bytes.clone(), "t").unwrap();
                assert_eq!((&back.features[0].geometry, &back.features[1].geometry), (&Some(g), &None), "{name} {n}");
                let batches =
                    super::super::geoparquet_arrow::GeoParquetBatches::open(bytes::Bytes::from(bytes), &Default::default(), None).unwrap();
                let field = arrow_array::RecordBatchReader::schema(&batches).field_with_name("geometry").unwrap().clone();
                assert_eq!(field.metadata()[crate::arrow::EXTENSION_NAME], format!("geoarrow.{name}"));
            }
        }
    }

    /// Z values are kept by a GeoArrow column, the geometry type of the features comes from the
    /// features (a type and its multi-part form make the multi-part type), and mixed types or
    /// collections are refused before an existing output is replaced.
    #[test]
    fn geoarrow_geometry_encoding_takes_its_type_from_the_features() {
        let mut native = ParquetOptions::default();
        native.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        let mut l = Layer::new("t").with_epsg(4326);
        l.push(Feature { fid: 0, geometry: Some(Geometry::point_z(1.0, 2.0, 3.0)), attributes: vec![] });
        l.push(Feature { fid: 1, geometry: Some(Geometry::point_z(4.0, 5.0, 6.0)), attributes: vec![] });
        let back = parse(to_bytes_with(&l, &native).unwrap(), "t").unwrap();
        assert_eq!(back.features[1].geometry, Some(Geometry::point_z(4.0, 5.0, 6.0)));
        let ring = vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0)];
        let mut m = Layer::new("t").with_epsg(4326);
        m.push(Feature { fid: 0, geometry: Some(Geometry::polygon(ring.clone(), vec![])), attributes: vec![] });
        m.push(Feature { fid: 1, geometry: Some(Geometry::MultiPolygon(vec![(Ring(ring.clone()), vec![])])), attributes: vec![] });
        let back = parse(to_bytes_with(&m, &native).unwrap(), "t").unwrap();
        assert_eq!(back.features[0].geometry, Some(Geometry::MultiPolygon(vec![(Ring(ring.clone()), vec![])])));
        m.push(Feature { fid: 2, geometry: Some(Geometry::point(1.0, 1.0)), attributes: vec![] });
        assert!(matches!(to_bytes_with(&m, &native), Err(Error::Unsupported(_))));
        // Refused before the file is created: an existing output keeps its bytes.
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"kept").unwrap();
        let options =
            crate::VectorWriteOptions { parquet: native, driver: Some(crate::formats::VectorDriver::Parquet), ..Default::default() };
        assert!(crate::stream::FeatureWriter::create(file.path().to_str().unwrap(), &m, Some(&LayerProfile::of(&m)), &options).is_err());
        assert_eq!(std::fs::read(file.path()).unwrap(), b"kept");
    }

    /// The `geometry_types` of a GeoArrow file name the type its column stores (a polygon beside a
    /// multipolygon is stored as a multipolygon), where WKB output lists each feature's own.
    #[test]
    fn geoarrow_geometry_types_name_the_stored_type() {
        let mut native = ParquetOptions::default();
        native.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        let types = |l: &Layer, o: &ParquetOptions| {
            let bytes = to_bytes_with(l, o).unwrap();
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().metadata().clone();
            let kv = meta.file_metadata().key_value_metadata().unwrap().iter().find(|k| k.key == "geo").unwrap();
            serde_json::from_str::<Value>(kv.value.as_deref().unwrap()).unwrap()["columns"]["geometry"]["geometry_types"].clone()
        };
        let ring = vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0)];
        let mut m = Layer::new("t").with_epsg(4326);
        m.push(Feature { fid: 0, geometry: Some(Geometry::polygon(ring.clone(), vec![])), attributes: vec![] });
        m.push(Feature { fid: 1, geometry: Some(Geometry::MultiPolygon(vec![(Ring(ring), vec![])])), attributes: vec![] });
        assert_eq!(types(&m, &ParquetOptions::default()), json!(["Polygon", "MultiPolygon"]));
        assert_eq!(types(&m, &native), json!(["MultiPolygon"]));
        let mut z = Layer::new("t").with_epsg(4326);
        z.push(Feature { fid: 0, geometry: Some(Geometry::point_z(1.0, 2.0, 3.0)), attributes: vec![] });
        z.push(Feature { fid: 1, geometry: None, attributes: vec![] });
        assert_eq!(types(&z, &native), json!(["Point Z"]));
    }

    /// Features that differ in Z or in M cannot share a GeoArrow column (the 2D ones would read back
    /// with NaN coordinates): the write is refused before the output is created. WKB keeps each
    /// feature's dimensions.
    #[test]
    fn geoarrow_geometry_encoding_refuses_features_that_differ_in_z_or_m() {
        let mut native = ParquetOptions::default();
        native.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        let with_m = Coord { x: 1.0, y: 2.0, z: None, m: Some(3.0) };
        for (a, b) in [(Geometry::point(1.0, 2.0), Geometry::point_z(3.0, 4.0, 5.0)), (Geometry::point(1.0, 2.0), Geometry::Point(with_m))]
        {
            let mut l = Layer::new("t").with_epsg(4326);
            l.push(Feature { fid: 0, geometry: Some(a.clone()), attributes: vec![] });
            l.push(Feature { fid: 1, geometry: Some(b.clone()), attributes: vec![] });
            let wkb = parse(to_bytes_with(&l, &ParquetOptions::default()).unwrap(), "t").unwrap();
            assert_eq!((&wkb.features[0].geometry, &wkb.features[1].geometry), (&Some(a), &Some(b)));
            assert!(matches!(to_bytes_with(&l, &native), Err(Error::Unsupported(_))));
        }
    }

    /// Empty geometries (no bounds), which are written as null, do not take part in choosing the
    /// column's type or its dimensions: a Z layer with an empty 2D polygon, or a polygon layer with
    /// an empty linestring, is written with nulls, and a layer of only empty geometries keeps its
    /// declared type in `geometry_types`.
    #[test]
    fn geoarrow_geometry_encoding_ignores_empty_geometries_in_the_type_and_dimensions() {
        let mut native = ParquetOptions::default();
        native.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        let ring = |z: Option<f64>| {
            vec![Coord { x: 0.0, y: 0.0, z, m: None }, Coord { x: 1.0, y: 0.0, z, m: None }, Coord { x: 1.0, y: 1.0, z, m: None }]
        };
        // Enough features for the profile to be merged from parts.
        let many: Vec<Geometry> = (0..9000)
            .map(|i| if i % 4097 == 4096 { Geometry::polygon(vec![], vec![]) } else { Geometry::polygon(ring(Some(1.0)), vec![]) })
            .collect();
        let layers: [(&str, Vec<Geometry>); 3] = [
            ("empty 2D polygon in a Z layer", vec![Geometry::polygon(ring(Some(1.0)), vec![]), Geometry::polygon(vec![], vec![])]),
            ("empty polygons among many Z polygons", many),
            ("empty linestring in a polygon layer", vec![Geometry::polygon(ring(None), vec![]), Geometry::LineString(vec![])]),
        ];
        for (what, geometries) in layers {
            let mut l = Layer::new("t").with_epsg(4326);
            for (i, g) in geometries.iter().enumerate() {
                l.push(Feature { fid: i as u64, geometry: Some(g.clone()), attributes: vec![] });
            }
            let back = parse(to_bytes_with(&l, &native).unwrap_or_else(|e| panic!("{what}: {e}")), "t").unwrap();
            assert!(back.features[0].geometry.is_some() && back.features.iter().skip(1).any(|f| f.geometry.is_none()), "{what}");
        }
        let mut only_empty = Layer::new("t").with_epsg(4326);
        only_empty.geom_type = Some(GeometryType::Polygon);
        only_empty.push(Feature { fid: 0, geometry: Some(Geometry::polygon(vec![], vec![])), attributes: vec![] });
        let back = parse(to_bytes_with(&only_empty, &native).unwrap(), "t").unwrap();
        assert_eq!((back.features[0].geometry.clone(), back.geom_type), (None, Some(GeometryType::Polygon)));
        // Without a declared type, the empty geometries' own type is the column's.
        only_empty.geom_type = None;
        let back = parse(to_bytes_with(&only_empty, &native).unwrap(), "t").unwrap();
        assert_eq!((back.features[0].geometry.clone(), back.geom_type), (None, Some(GeometryType::Polygon)));
    }

    /// An empty geometry (no bounds) is null in WKB output; a GeoArrow column holds it as null too,
    /// so both read back the same.
    #[test]
    fn geoarrow_geometry_encoding_writes_empty_geometries_as_null_like_wkb() {
        let c = |x: f64, y: f64| Coord::xy(x, y);
        let empty: [(&str, Geometry, Geometry); 3] = [
            ("polygon", Geometry::polygon(vec![], vec![]), Geometry::polygon(vec![c(0.0, 0.0), c(1.0, 0.0), c(1.0, 1.0)], vec![])),
            ("linestring", Geometry::LineString(vec![]), Geometry::LineString(vec![c(0.0, 0.0), c(1.0, 1.0)])),
            ("multipoint", Geometry::MultiPoint(vec![]), Geometry::MultiPoint(vec![c(1.0, 1.0)])),
        ];
        let mut native = ParquetOptions::default();
        native.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        for (name, empty, full) in empty {
            let mut l = Layer::new("t").with_epsg(4326);
            for (i, g) in [full.clone(), empty, full].into_iter().enumerate() {
                l.push(Feature { fid: i as u64, geometry: Some(g), attributes: vec![] });
            }
            let wkb = parse(to_bytes_with(&l, &ParquetOptions::default()).unwrap(), "t").unwrap();
            let nat = parse(to_bytes_with(&l, &native).unwrap(), "t").unwrap();
            assert_eq!(wkb.features[1].geometry, None, "{name}: WKB");
            assert_eq!(nat.features[1].geometry, None, "{name}: GeoArrow");
            assert_eq!(nat.features[0].geometry, wkb.features[0].geometry, "{name}");
        }
    }

    /// M values are kept by a GeoArrow column (x, y and m, or x, y, z and m coordinates).
    #[test]
    fn geoarrow_geometry_encoding_keeps_m_values() {
        let points = [Coord { x: 1.0, y: 2.0, z: None, m: Some(3.0) }, Coord { x: 1.0, y: 2.0, z: Some(5.0), m: Some(3.0) }];
        for (c, encoding) in points.into_iter().flat_map(|c| ["GEOARROW", "GEOARROW_INTERLEAVED"].map(|e| (c.clone(), e))) {
            let mut native = ParquetOptions::default();
            native.set("GEOMETRY_ENCODING", encoding).unwrap();
            let mut l = Layer::new("t").with_epsg(4326);
            l.push(Feature { fid: 0, geometry: Some(Geometry::Point(c.clone())), attributes: vec![] });
            l.push(Feature { fid: 1, geometry: Some(Geometry::Point(c.clone())), attributes: vec![] });
            let wkb = parse(to_bytes_with(&l, &ParquetOptions::default()).unwrap(), "t").unwrap();
            assert_eq!(wkb.features[0].geometry, Some(Geometry::Point(c.clone())), "WKB {c:?}");
            let back = parse(to_bytes_with(&l, &native).unwrap(), "t").unwrap();
            assert_eq!(back.features[0].geometry, Some(Geometry::Point(c.clone())), "{encoding} {c:?}");
        }
    }

    /// `FeatureWriter::create` without a profile, as a public caller may call it, still writes the
    /// Z values and the type of a GeoArrow column: the writer takes the features whole.
    #[test]
    fn a_geoarrow_feature_writer_without_a_profile_keeps_z() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.push(Feature { fid: 0, geometry: Some(Geometry::point_z(1.0, 2.0, 3.0)), attributes: vec![] });
        let mut options = crate::VectorWriteOptions { driver: Some(crate::formats::VectorDriver::Parquet), ..Default::default() };
        options.parquet.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let mut w = crate::stream::FeatureWriter::create(path, &Layer::new("t").with_epsg(4326), None, &options).unwrap();
        w.write(&l).unwrap();
        w.finish().unwrap();
        let back = read_filtered(path, None).unwrap();
        assert_eq!(back.features[0].geometry, Some(Geometry::point_z(1.0, 2.0, 3.0)));
    }

    /// A streamed conversion with `GEOMETRY_ENCODING=GEOARROW` profiles its input for the geometry
    /// type, and writes what the whole-layer write does.
    #[test]
    fn streamed_conversion_writes_a_geoarrow_column() {
        let mut l = Layer::new("t").with_epsg(4326);
        for i in 0..25u64 {
            l.push(Feature {
                fid: i,
                geometry: Some(Geometry::LineString(vec![Coord::xy(i as f64, 0.0), Coord::xy(i as f64, 1.0)])),
                attributes: vec![],
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("out.parquet"));
        write(&l, src.to_str().unwrap()).unwrap();
        let mut options = crate::stream::ConvertOptions::default();
        options.write.set_creation_options("out.parquet", [("GEOMETRY_ENCODING", "geoarrow"), ("ROW_GROUP_SIZE", "10")]).unwrap();
        crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options).unwrap();
        let bytes = std::fs::read(&dst).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let geo = meta.file_metadata().key_value_metadata().unwrap().iter().find(|k| k.key == "geo").unwrap();
        assert_eq!(serde_json::from_str::<Value>(geo.value.as_deref().unwrap()).unwrap()["columns"]["geometry"]["encoding"], "linestring");
        assert_eq!(meta.num_row_groups(), 3);
        let back = parse(bytes, "t").unwrap();
        assert_eq!(back.features.len(), 25);
        for (a, b) in back.features.iter().zip(&l.features) {
            assert_eq!(a.geometry, b.geometry);
        }
    }

    /// `terrio convert` and the Python and JavaScript writers stream a layer to GeoParquet with the
    /// same options as the whole-layer write: the row groups and codec follow them.
    #[test]
    fn streamed_conversion_takes_the_write_options() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        for i in 0..25u64 {
            l.push(Feature { fid: i, geometry: Some(Geometry::point(i as f64, 0.0)), attributes: vec![FieldValue::Integer(i as i64)] });
        }
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("out.parquet"));
        write(&l, src.to_str().unwrap()).unwrap();
        let mut options = crate::stream::ConvertOptions::default();
        options
            .write
            .set_creation_options("out.parquet", [("ROW_GROUP_SIZE", "10"), ("COMPRESSION", "GZIP"), ("COMPRESSION_LEVEL", "4")])
            .unwrap();
        crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(&dst).unwrap()).unwrap();
        let meta = builder.metadata();
        let rows: Vec<_> = meta.row_groups().iter().map(|g| g.num_rows()).collect();
        assert_eq!(rows, [10, 10, 5]);
        assert!(meta.row_group(0).columns().iter().all(|c| matches!(c.compression(), Compression::GZIP(_))));
        assert_eq!(read_filtered(dst.to_str().unwrap(), None).unwrap().features.len(), 25);
    }

    /// 64 polygons of a square grid in a scrambled order, an integer field, and a feature with no
    /// geometry, written to GeoParquet in row groups of 8.
    fn scrambled_grid() -> Layer {
        let mut l = Layer::new("t").with_epsg(32631);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        for k in 0..64u64 {
            let i = (k * 37) % 64;
            let (x, y) = ((i % 8) as f64 * 10.0, (i / 8) as f64 * 10.0);
            let ring = vec![Coord::xy(x, y), Coord::xy(x + 4.0, y), Coord::xy(x + 4.0, y + 4.0), Coord::xy(x, y)];
            l.push(Feature { fid: i, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![FieldValue::Integer(i as i64)] });
        }
        l.push(Feature { fid: 64, geometry: None, attributes: vec![FieldValue::Integer(64)] });
        l
    }

    /// `SORT_BY_BBOX=YES` writes the same features, CRS and `geo` metadata in the Hilbert order of
    /// their bounding boxes: a row group covers a compact area, a bounding-box read meets fewer of
    /// them, and a feature with no geometry goes last.
    #[test]
    fn sort_by_bbox_orders_rows_along_the_hilbert_curve_and_changes_nothing_else() {
        let l = scrambled_grid();
        let write_to = |sorted: bool| {
            let mut o = ParquetOptions::default();
            o.set("ROW_GROUP_SIZE", "8").unwrap();
            o.set("SORT_BY_BBOX", if sorted { "YES" } else { "NO" }).unwrap();
            to_bytes_with(&l, &o).unwrap()
        };
        let (plain, sorted) = (write_to(false), write_to(true));
        let (plain_back, sorted_back) = (parse(plain.clone(), "t").unwrap(), parse(sorted.clone(), "t").unwrap());
        // The field `n` identifies a feature: GeoParquet stores no feature IDs.
        let ids = |layer: &Layer| layer.features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>();
        let n = |i: i64| FieldValue::Integer(i);
        // Without the option the order is the input's.
        assert_eq!(ids(&plain_back), ids(&l));
        let by_id = |layer: &Layer| {
            let mut v: Vec<_> = layer.features.iter().map(|f| (format!("{:?}", f.attributes), f.geometry.clone())).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        assert_eq!(by_id(&plain_back), by_id(&sorted_back));
        assert_ne!(ids(&plain_back), ids(&sorted_back));
        assert_eq!(sorted_back.features.last().unwrap().attributes[0], n(64), "no geometry goes last");
        assert_eq!(format!("{:?}", sorted_back.crs), format!("{:?}", plain_back.crs));
        let footer = |bytes: &[u8]| {
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.to_vec())).unwrap().metadata().clone();
            (file_geo(&meta), meta.file_metadata().schema_descr().root_schema().clone(), meta.num_row_groups())
        };
        assert_eq!(footer(&plain), footer(&sorted));
        // The row groups cover a compact area: the boxes of the sorted groups are a fraction of
        // the scrambled ones, and a read of one cell meets one of them.
        let boxes = |bytes: Vec<u8>| -> Vec<[f64; 4]> {
            row_groups(bytes::Bytes::from(bytes)).unwrap().into_iter().filter_map(|g| g.bbox).collect()
        };
        let area = |b: &[[f64; 4]]| b.iter().map(|b| (b[2] - b[0]) * (b[3] - b[1])).sum::<f64>();
        let (plain_boxes, sorted_boxes) = (boxes(plain), boxes(sorted));
        assert!(area(&sorted_boxes) * 3.0 < area(&plain_boxes), "{} vs {}", area(&sorted_boxes), area(&plain_boxes));
        let meeting = |b: &[[f64; 4]]| b.iter().filter(|b| b[0] <= 31.0 && b[2] >= 30.0 && b[1] <= 31.0 && b[3] >= 30.0).count();
        assert_eq!(meeting(&sorted_boxes), 1);
        assert!(meeting(&plain_boxes) > 1);
    }

    /// `GEOMETRY_NAME`, `COVERING_BBOX_NAME` and `WRITE_COVERING_BBOX=NO` name or drop the columns as
    /// GDAL 3.13.3 does (`<geometry>_bbox` by default), and the `geo` metadata follows. The reader
    /// finds the geometry and the covering column by the metadata: the features are those of a
    /// default file, a bounding-box read returns the same ones, and the row groups' boxes come from
    /// the renamed covering column (and from nothing without one).
    #[test]
    fn geometry_and_covering_names_follow_gdal_and_read_back() {
        let l = scrambled_grid();
        type Lco = &'static [(&'static str, &'static str)];
        let cases: [(Lco, &str, Option<&str>); 6] = [
            (&[], "geometry", Some("geometry_bbox")),
            (&[("GEOMETRY_NAME", "geom")], "geom", Some("geom_bbox")),
            (&[("COVERING_BBOX_NAME", "bb")], "geometry", Some("bb")),
            (&[("GEOMETRY_NAME", "geom"), ("COVERING_BBOX_NAME", "bb")], "geom", Some("bb")),
            (&[("WRITE_COVERING_BBOX", "NO"), ("COVERING_BBOX_NAME", "bb")], "geometry", None),
            (&[("GEOMETRY_NAME", "geom"), ("WRITE_COVERING_BBOX", "NO")], "geom", None),
        ];
        let rows = |l: &Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        let dir = tempfile::tempdir().unwrap();
        let reference = parse(to_bytes_with(&l, &ParquetOptions::default()).unwrap(), "t").unwrap();
        for (k, (lco, geometry, covering)) in cases.into_iter().enumerate() {
            let mut o = ParquetOptions::default();
            o.set("ROW_GROUP_SIZE", "8").unwrap();
            o.set("SORT_BY_BBOX", "YES").unwrap();
            for (key, value) in lco {
                o.set(key, value).unwrap();
            }
            let bytes = to_bytes_with(&l, &o).unwrap();
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
            let geo = file_geo(&meta);
            // The columns, in GDAL's order: the fields, the geometry, the covering.
            let leaves: Vec<String> = meta.row_group(0).columns().iter().map(|c| c.column_path().string()).collect();
            let mut expected = vec!["n".to_string(), geometry.to_string()];
            if let Some(c) = covering {
                expected.extend(["xmin", "ymin", "xmax", "ymax"].map(|m| format!("{c}.{m}")));
            }
            assert_eq!(leaves, expected, "{lco:?}");
            assert_eq!(geo["primary_column"], geometry, "{lco:?}");
            let column = &geo["columns"][geometry];
            assert_eq!(geo["columns"].as_object().unwrap().len(), 1, "{lco:?}");
            match covering {
                Some(c) => assert_eq!(
                    column["covering"]["bbox"],
                    json!({"xmin": [c, "xmin"], "ymin": [c, "ymin"], "xmax": [c, "xmax"], "ymax": [c, "ymax"]}),
                    "{lco:?}"
                ),
                None => assert!(column.get("covering").is_none(), "{lco:?}"),
            }
            assert_eq!(column["bbox"], json!([0.0, 0.0, 74.0, 74.0]), "{lco:?}");
            // The features, with and without a bounding-box read.
            let path = dir.path().join(format!("case{k}.parquet"));
            std::fs::write(&path, &bytes).unwrap();
            let path = path.to_str().unwrap();
            let back = read_filtered(path, None).unwrap();
            // Sorted rows: compare as sets of (attributes, geometry).
            let sorted_rows = |l: &Layer| {
                let mut r: Vec<_> = rows(l).into_iter().map(|r| format!("{r:?}")).collect();
                r.sort();
                r
            };
            assert_eq!(sorted_rows(&back), sorted_rows(&reference), "{lco:?}");
            assert_eq!(back.schema.fields().len(), 1, "{lco:?}: the geometry and covering columns are no fields");
            let window = (29.0, 29.0, 31.0, 31.0);
            let hit = read_filtered(path, Some(window)).unwrap();
            assert_eq!(hit.features.len(), 1, "{lco:?}");
            assert_eq!(hit.features[0].attributes, [FieldValue::Integer(27)], "{lco:?}");
            // The row groups' boxes are the covering column's statistics, found by the metadata.
            let boxes = row_groups(bytes::Bytes::from(bytes)).unwrap().iter().filter(|g| g.bbox.is_some()).count();
            assert_eq!(boxes, if covering.is_some() { 8 } else { 0 }, "{lco:?}");
        }
    }

    /// A column name given twice, or the name of a field, is refused before an output is created
    /// (GDAL writes a file with two columns of one name); `WRITE_COVERING_BBOX=NO` leaves the
    /// covering name unchecked, as it is not written.
    #[test]
    fn repeated_column_names_are_refused() {
        let l = scrambled_grid();
        let write_with_lco = |lco: &[(&str, &str)]| {
            let mut o = ParquetOptions::default();
            for (k, v) in lco {
                o.set(k, v).unwrap();
            }
            to_bytes_with(&l, &o)
        };
        for lco in [
            vec![("GEOMETRY_NAME", "n")],
            vec![("COVERING_BBOX_NAME", "n")],
            vec![("COVERING_BBOX_NAME", "geometry")],
            vec![("GEOMETRY_NAME", "n_bbox"), ("COVERING_BBOX_NAME", "n_bbox")],
            vec![("GEOMETRY_NAME", "g"), ("COVERING_BBOX_NAME", "g")],
        ] {
            assert!(matches!(write_with_lco(&lco), Err(Error::InvalidArgument(_))), "{lco:?}");
        }
        write_with_lco(&[("WRITE_COVERING_BBOX", "NO"), ("COVERING_BBOX_NAME", "n")]).unwrap();
        // A GeoArrow column takes the names too.
        let points = {
            let mut p = Layer::new("t").with_epsg(4326);
            p.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
            p
        };
        let mut o = ParquetOptions::default();
        o.set("GEOMETRY_ENCODING", "GEOARROW").unwrap();
        o.set("GEOMETRY_NAME", "geom").unwrap();
        o.set("COVERING_BBOX_NAME", "bb").unwrap();
        let bytes = to_bytes_with(&points, &o).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
        let geo = file_geo(&meta);
        assert_eq!((&geo["primary_column"], &geo["columns"]["geom"]["encoding"]), (&json!("geom"), &json!("point")));
        assert_eq!(geo["columns"]["geom"]["covering"]["bbox"]["xmin"], json!(["bb", "xmin"]));
        assert_eq!(parse(bytes, "t").unwrap().features[0].geometry, Some(Geometry::point(1.0, 2.0)));
    }

    /// `terrio convert --lco` (the streamed writer) names the columns as the direct writer does,
    /// and refuses a name taken by a field before it creates its output.
    #[test]
    fn streamed_conversion_takes_the_column_names() {
        let l = scrambled_grid();
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("out.parquet"));
        write(&l, src.to_str().unwrap()).unwrap();
        let convert = |lco: [(&str, &str); 2]| {
            let mut options = crate::stream::ConvertOptions::default();
            options.write.set_creation_options("out.parquet", lco).unwrap();
            crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options)
        };
        convert([("GEOMETRY_NAME", "geom"), ("COVERING_BBOX_NAME", "bb")]).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(dst.to_str().unwrap()).unwrap()).unwrap().metadata().clone();
        let leaves: Vec<String> = meta.row_group(0).columns().iter().map(|c| c.column_path().string()).collect();
        assert_eq!(leaves, ["n", "geom", "bb.xmin", "bb.ymin", "bb.xmax", "bb.ymax"]);
        assert_eq!(file_geo(&meta)["primary_column"], "geom");
        convert([("GEOMETRY_NAME", "geom"), ("WRITE_COVERING_BBOX", "NO")]).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(open_file(dst.to_str().unwrap()).unwrap()).unwrap().metadata().clone();
        assert_eq!(meta.file_metadata().schema_descr().num_columns(), 2);
        std::fs::write(&dst, b"existing output").unwrap();
        assert!(convert([("GEOMETRY_NAME", "n"), ("WRITE_COVERING_BBOX", "NO")]).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing output");
    }

    /// The `geo` metadata lists the geometry types in the order of the input, sorted or not.
    #[test]
    fn sort_by_bbox_keeps_the_geometry_types_in_input_order() {
        let square = |x: f64| vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x + 1.0, 1.0), Coord::xy(x, 0.0)];
        let mut l = Layer::new("t").with_epsg(32631);
        // A multipolygon far from the origin comes first: sorted, it comes after the polygon.
        l.push(Feature { fid: 0, geometry: Some(Geometry::MultiPolygon(vec![(Ring(square(900.0)), vec![])])), attributes: vec![] });
        l.push(Feature { fid: 1, geometry: Some(Geometry::polygon(square(0.0), vec![])), attributes: vec![] });
        let types = |sorted: bool| {
            let o = ParquetOptions { sort_by_bbox: sorted, ..Default::default() };
            let bytes = to_bytes_with(&l, &o).unwrap();
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap().metadata().clone();
            file_geo(&meta)["columns"]["geometry"]["geometry_types"].clone()
        };
        assert_eq!(types(false), json!(["MultiPolygon", "Polygon"]));
        assert_eq!(types(true), types(false));
    }

    /// `terrio convert` and the Python and JavaScript writers take the option too: the features
    /// are collected and written sorted, whichever way they are streamed in.
    #[test]
    fn streamed_conversion_sorts_by_bbox() {
        let l = scrambled_grid();
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("out.parquet"));
        write(&l, src.to_str().unwrap()).unwrap();
        let mut options = crate::stream::ConvertOptions::default();
        options.write.set_creation_options("out.parquet", [("SORT_BY_BBOX", "YES"), ("ROW_GROUP_SIZE", "8")]).unwrap();
        crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options).unwrap();
        let direct = {
            let mut o = ParquetOptions::default();
            o.set("SORT_BY_BBOX", "YES").unwrap();
            o.set("ROW_GROUP_SIZE", "8").unwrap();
            parse(to_bytes_with(&l, &o).unwrap(), "t").unwrap()
        };
        let streamed = read_filtered(dst.to_str().unwrap(), None).unwrap();
        let rows = |l: &Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        assert_eq!(rows(&streamed), rows(&direct));
    }

    /// Options set as fields, not through `set`, are checked too: an empty row group size is
    /// refused (it would panic or never finish). ZSTD set as a field is written in every build,
    /// compressed with `zrip` without `libzstd`.
    #[test]
    fn options_set_as_fields_are_checked_and_applied() {
        let mut l = Layer::new("t").with_epsg(4326);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        let empty = ParquetOptions { row_group_size: 0, ..Default::default() };
        assert!(matches!(to_bytes_with(&l, &empty), Err(Error::InvalidArgument(_))));
        {
            let dir = tempfile::tempdir().unwrap();
            let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("out.parquet"));
            write(&l, src.to_str().unwrap()).unwrap();
            let mut options = crate::stream::ConvertOptions::default();
            options.write.parquet.compression = ParquetCompression::Zstd;
            crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options).unwrap();
            let file = parquet::file::reader::SerializedFileReader::new(std::fs::File::open(&dst).unwrap()).unwrap();
            use parquet::file::reader::FileReader;
            let codecs = file.metadata().row_group(0).columns().iter().map(|c| c.compression()).collect::<Vec<_>>();
            assert!(codecs.iter().all(|c| matches!(c, Compression::ZSTD(_))), "{codecs:?}");
            let back = read_filtered(dst.to_str().unwrap(), None).unwrap();
            let rows = |l: &Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
            assert_eq!(rows(&back), rows(&l));
        }
    }

    #[test]
    fn curved_geometries_roundtrip_in_geoparquet_wkb() {
        use crate::drivers::vector::wkt;
        let mut layer = Layer::new("curves").with_geom_type(GeometryType::CurvePolygon).with_epsg(25832);
        let g = wkt::parse("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 4 0), CIRCULARSTRING (4 0, 5 1, 4 2), (4 2, 0 2, 0 0)))").unwrap();
        layer.add_feature(Some(g.clone()), &[]).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        write(&layer, path).unwrap();
        let back = read_filtered(path, None).unwrap();
        assert_eq!(back.geom_type, Some(GeometryType::CurvePolygon));
        assert_eq!(back.features[0].geometry, Some(g));
    }

    #[test]
    fn a_rectangle_keeps_the_curves_it_meets() {
        use crate::drivers::vector::wkt;
        // The arc's top, at (1, 1), is on none of its three points.
        let shapes = [
            ("CIRCULARSTRING (0 0, 0.2928932188 0.7071067812, 2 0)", true),
            ("COMPOUNDCURVE (CIRCULARSTRING (0 0, 1 1, 2 0), (2 0, 3 0))", true),
            ("CURVEPOLYGON (CIRCULARSTRING (0 0, 2 2, 4 0, 2 -2, 0 0))", true),
            ("MULTICURVE (CIRCULARSTRING (0 0, 1 1, 2 0))", true),
            ("MULTISURFACE (CURVEPOLYGON (CIRCULARSTRING (0 0, 2 2, 4 0, 2 -2, 0 0)))", true),
            ("GEOMETRYCOLLECTION (POINT (50 50), CIRCULARSTRING (0 0, 1 1, 2 0))", true),
            ("LINESTRING (0 0, 2 2)", true),
            // Its box meets the rectangle, the arc does not.
            ("CIRCULARSTRING (-9 0, 1 10, 11 0)", false),
            ("CIRCULARSTRING (20 0, 21 1, 22 0)", false),
        ];
        let mut layer = Layer::new("curves").with_epsg(25832);
        for (text, _) in shapes {
            layer.add_feature(Some(wkt::parse(text).unwrap()), &[]).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        for covering in [true, false] {
            let path = dir.path().join(format!("{covering}.parquet"));
            let path = path.to_str().unwrap();
            let options = crate::VectorWriteOptions {
                parquet: ParquetOptions { write_covering_bbox: Some(covering), ..Default::default() },
                ..Default::default()
            };
            crate::write_vector(std::slice::from_ref(&layer), path, &options).unwrap();
            let kept = read_filtered(path, Some((0.9, 0.9, 1.1, 1.1))).unwrap();
            let kept: Vec<_> = kept.features.iter().map(|f| f.geometry.clone()).collect();
            let expected: Vec<_> = shapes.iter().filter(|(_, meets)| *meets).map(|(text, _)| Some(wkt::parse(text).unwrap())).collect();
            assert_eq!(kept, expected, "covering {covering}");
        }
    }

    /// `GEOPARQUET_VERSION=2.0` writes what version 2.0.0 of the specification asks: WKB in a column of
    /// the `Geometry` logical type, `geo` metadata of that version, whose geometry types are those of
    /// the statistics and whose CRS is that of the logical type (PROJJSON, or `null` beside `srid:0`),
    /// and a covering column only when asked.
    #[test]
    fn geoparquet_2_files_follow_the_specification() {
        let mixed = [
            Some(Geometry::Point(Coord { x: 7.0, y: 46.0, z: Some(3.0), m: Some(1.0) })),
            Some(Geometry::polygon(vec![Coord::xy(7.0, 46.0), Coord::xy(8.0, 46.0), Coord::xy(8.0, 47.0)], vec![])),
            None,
            Some(Geometry::Point(Coord { x: 7.5, y: 46.5, z: None, m: Some(2.0) })),
        ];
        for (epsg, native) in [(Some(4326), None), (Some(2056), Some("{")), (None, Some("srid:0"))] {
            let mut layer = Layer::new("t");
            layer.set_crs_epsg(epsg);
            for (fid, geometry) in mixed.iter().enumerate() {
                layer.push(Feature { fid: fid as u64, geometry: geometry.clone(), attributes: vec![] });
            }
            for covering in [false, true] {
                let mut o = ParquetOptions::default();
                o.set("GEOPARQUET_VERSION", "2.0").unwrap();
                if covering {
                    o.set("WRITE_COVERING_BBOX", "YES").unwrap();
                }
                let bytes = to_bytes_with(&layer, &o).unwrap();
                let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
                let geo = file_geo(&meta);
                assert_eq!((geo["version"].as_str(), geo["primary_column"].as_str()), (Some("2.0.0"), Some("geometry")));
                let column = &geo["columns"]["geometry"];
                assert_eq!(column["encoding"], "WKB");
                assert_eq!(column.get("covering").is_some(), covering);
                assert_eq!(meta.file_metadata().schema_descr().num_columns(), if covering { 5 } else { 1 });
                let descr = meta.file_metadata().schema_descr().column(0);
                let Some(LogicalType::Geometry(g)) = descr.logical_type_ref() else { panic!("no Geometry logical type") };
                assert_eq!(g.crs.is_some(), native.is_some());
                assert!(g.crs.as_deref().unwrap_or_default().starts_with(native.unwrap_or_default()), "{:?}", g.crs);
                match (epsg, column.get("crs")) {
                    (Some(4326), None) | (None, Some(Value::Null)) => {}
                    (Some(2056), Some(crs)) => assert_eq!(Some(crs), serde_json::from_str(g.crs.as_deref().unwrap()).ok().as_ref()),
                    other => panic!("crs {other:?}"),
                }
                let codes = meta.row_group(0).column(0).geo_statistics().unwrap().geospatial_types().unwrap().clone();
                let mut types: Vec<String> = codes.into_iter().map(|c| wkb_type_code_name(c).unwrap()).collect();
                let mut listed: Vec<String> = serde_json::from_value(column["geometry_types"].clone()).unwrap();
                types.sort_unstable();
                listed.sort_unstable();
                assert_eq!(listed, types);
                assert_eq!(listed, ["Point M", "Point ZM", "Polygon"]);
                assert_eq!(column["bbox"], json!([7.0, 46.0, 3.0, 1.0, 8.0, 47.0, 3.0, 2.0]));
                let back = parse(bytes, "t").unwrap();
                assert_eq!(back.crs_epsg(), epsg);
                assert!(back.features.iter().map(|f| &f.geometry).eq(&mixed));
            }
        }
    }

    /// A GeoParquet 2.0 file holds the linear form of curves, does not list the type of an empty
    /// geometry, and gives the range of Z beside those of X and Y, in the input's order and sorted.
    #[test]
    fn geoparquet_2_lists_the_types_and_ranges_of_its_statistics() {
        let z = |x: f64, y: f64, z: f64| Coord { x, y, z: Some(z), m: None };
        let arc = Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)]);
        let empty = Geometry::polygon(vec![], vec![]);
        let layer = |geometries: &[Geometry]| {
            let mut layer = Layer::new("t");
            layer.set_crs_epsg(Some(4326));
            for (fid, g) in geometries.iter().enumerate() {
                layer.push(Feature { fid: fid as u64, geometry: Some(g.clone()), attributes: vec![] });
            }
            layer
        };
        let column = |geometries: &[Geometry], version: &str, sort: &str| {
            let mut o = ParquetOptions::default();
            o.set("GEOPARQUET_VERSION", version).unwrap();
            o.set("SORT_BY_BBOX", sort).unwrap();
            let bytes = to_bytes_with(&layer(geometries), &o).unwrap();
            let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes.clone())).unwrap().metadata().clone();
            (file_geo(&meta)["columns"]["geometry"].clone(), parse(bytes, "t").unwrap())
        };
        for sort in ["NO", "YES"] {
            let mixed = [arc.clone(), Geometry::GeometryCollection(vec![arc.clone()]), empty.clone(), Geometry::Point(Coord::xy(1.0, 0.5))];
            let (geo, back) = column(&mixed, "2.0", sort);
            assert_eq!(geo["geometry_types"], json!(["LineString", "GeometryCollection", "Point"]), "{sort}");
            assert!(back.features.iter().filter_map(|f| f.geometry.as_ref()).all(|g| !g.is_curved()), "{sort}");
            assert!(back.features.iter().any(|f| f.geometry == Some(arc.to_linear())), "{sort}");
            let (geo, back) = column(&mixed, "1.1", sort);
            assert_eq!(geo["geometry_types"], json!(["CircularString", "GeometryCollection", "Polygon", "Point"]), "{sort}");
            assert!(back.features.iter().any(|f| f.geometry.as_ref() == Some(&arc)), "{sort}");
            let points = [Geometry::Point(z(1.0, 2.0, 3.0)), Geometry::Point(z(4.0, 5.0, -6.0)), Geometry::Point(Coord::xy(0.0, 9.0))];
            assert_eq!(column(&points, "2.0", sort).0["bbox"], json!([0.0, 2.0, -6.0, 4.0, 9.0, 3.0]), "{sort}");
            assert_eq!(column(&points, "1.1", sort).0["bbox"], json!([0.0, 2.0, 4.0, 9.0]), "{sort}");
            let measured = [Geometry::Point(Coord { x: 1.0, y: 2.0, z: None, m: Some(3.0) })];
            assert_eq!(column(&measured, "2.0", sort).0["bbox"], json!([1.0, 2.0, 1.0, 2.0]), "{sort}");
            let unbounded = [Geometry::Point(z(1.0, 2.0, f64::NAN)), Geometry::Point(z(1.0, 2.0, 3.0))];
            assert!(column(&unbounded, "2.0", sort).0.get("bbox").is_none(), "{sort}");
        }
    }

    /// A CRS that has no PROJJSON form is written as WKT in a GeoParquet 1.1 file, and refused in a
    /// 2.0 file, which takes PROJJSON only.
    #[test]
    fn geoparquet_2_refuses_a_crs_without_projjson() {
        let mut layer = Layer::new("t");
        layer.push(Feature { fid: 0, geometry: Some(Geometry::Point(Coord::xy(7.0, 46.0))), attributes: vec![] });
        let geographic = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#;
        layer.set_crs_wkt(Some(format!(r#"PROJCS["custom",{geographic},PROJECTION["Not_A_Projection"],UNIT["metre",1]]"#)));
        let write = |version: &str| {
            let mut o = ParquetOptions::default();
            o.set("GEOPARQUET_VERSION", version).unwrap();
            to_bytes_with(&layer, &o)
        };
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(write("1.1").unwrap())).unwrap().metadata().clone();
        assert!(file_geo(&meta)["columns"]["geometry"]["crs"].is_string());
        let refused = write("2.0").unwrap_err();
        assert!(matches!(&refused, Error::Unsupported(m) if m.contains("PROJJSON")), "{refused}");
    }

    /// `USE_PARQUET_GEO_TYPES=NO|YES|ONLY` writes Parquet `Geometry` logical types and per-row-group
    /// geospatial statistics matching GDAL 3.13.3, omits `geo` metadata and the default covering
    /// bbox under `ONLY`, and preserves statistics across ZSTD compression and row-group boundaries.
    #[test]
    fn parquet_geo_types_write_logical_type_statistics_and_roundtrip() {
        use arrow_array::RecordBatchReader;
        let mut layer = Layer::new("t").with_epsg(32632);
        layer.add_field(FieldDef::new("id", FieldType::Integer));
        layer.push(Feature {
            fid: 0,
            geometry: Some(Geometry::Point(Coord { x: 10.0, y: 20.0, z: Some(3.0), m: Some(100.0) })),
            attributes: vec![FieldValue::Integer(0)],
        });
        layer.push(Feature {
            fid: 1,
            geometry: Some(Geometry::LineString(vec![
                Coord { x: 12.0, y: 25.0, z: None, m: Some(200.0) },
                Coord { x: 15.0, y: 30.0, z: None, m: Some(250.0) },
            ])),
            attributes: vec![FieldValue::Integer(1)],
        });
        // Row group 1: all nulls -> no geospatial statistics attached.
        layer.push(Feature { fid: 2, geometry: None, attributes: vec![FieldValue::Integer(2)] });
        layer.push(Feature { fid: 3, geometry: None, attributes: vec![FieldValue::Integer(3)] });
        // Row group 2: far away polygon (open ring, matching WKB readback).
        layer.push(Feature {
            fid: 4,
            geometry: Some(Geometry::polygon(
                vec![Coord::xy(500.0, 600.0), Coord::xy(510.0, 600.0), Coord::xy(510.0, 610.0), Coord::xy(500.0, 610.0)],
                vec![],
            )),
            attributes: vec![FieldValue::Integer(4)],
        });

        let write_opts = |pairs: &[(&str, &str)]| {
            let mut o = ParquetOptions::default();
            for (k, v) in pairs {
                o.set(k, v).unwrap();
            }
            bytes::Bytes::from(to_bytes_with(&layer, &o).unwrap())
        };

        // NO (default): plain BYTE_ARRAY, no geospatial statistics, geo metadata and covering bbox present.
        let no_bytes = write_opts(&[("ROW_GROUP_SIZE", "2"), ("USE_PARQUET_GEO_TYPES", "NO")]);
        let no_meta = ParquetRecordBatchReaderBuilder::try_new(no_bytes).unwrap().metadata().clone();
        let no_cols: Vec<&str> = no_meta.file_metadata().schema_descr().columns().iter().map(|c| c.name()).collect();
        assert_eq!(no_cols, ["id", "geometry", "xmin", "ymin", "xmax", "ymax"]);
        assert!(no_meta.file_metadata().schema_descr().column(1).logical_type_ref().is_none());
        assert!(no_meta.row_group(0).column(1).geo_statistics().is_none());
        assert_eq!(file_geo(&no_meta)["version"], "1.1.0");

        // YES: Geometry logical type with PROJJSON CRS, per-row-group geo_statistics, geo metadata and covering bbox.
        let yes_bytes = write_opts(&[("ROW_GROUP_SIZE", "2"), ("USE_PARQUET_GEO_TYPES", "YES")]);
        let yes_meta = ParquetRecordBatchReaderBuilder::try_new(yes_bytes).unwrap().metadata().clone();
        let yes_cols: Vec<&str> = yes_meta.file_metadata().schema_descr().columns().iter().map(|c| c.name()).collect();
        assert_eq!(yes_cols, ["id", "geometry", "xmin", "ymin", "xmax", "ymax"]);
        match yes_meta.file_metadata().schema_descr().column(1).logical_type_ref() {
            Some(LogicalType::Geometry(g)) => {
                let crs_json: Value = serde_json::from_str(g.crs.as_deref().expect("EPSG:32632 writes PROJJSON crs")).unwrap();
                assert_eq!(projjson_epsg(&crs_json), Some(32632));
            }
            other => panic!("expected LogicalType::Geometry, got {other:?}"),
        }
        assert_eq!(file_geo(&yes_meta)["version"], "1.1.0");
        // Row group 0: Point ZM (3001) + LineString M (2002).
        let gs0 = yes_meta.row_group(0).column(1).geo_statistics().expect("row group 0 stats");
        assert_eq!(gs0.geospatial_types().map(Vec::as_slice), Some(&[2002, 3001][..]));
        let bb0 = gs0.bounding_box().expect("row group 0 bbox");
        assert_eq!((bb0.get_xmin(), bb0.get_xmax(), bb0.get_ymin(), bb0.get_ymax()), (10.0, 15.0, 20.0, 30.0));
        assert_eq!((bb0.get_zmin(), bb0.get_zmax()), (Some(3.0), Some(3.0)));
        assert_eq!((bb0.get_mmin(), bb0.get_mmax()), (Some(100.0), Some(250.0)));
        // Row group 1: all null -> no stats.
        assert!(yes_meta.row_group(1).column(1).geo_statistics().is_none());
        // Row group 2: Polygon (3).
        let gs2 = yes_meta.row_group(2).column(1).geo_statistics().expect("row group 2 stats");
        assert_eq!(gs2.geospatial_types().map(Vec::as_slice), Some(&[3][..]));
        let bb2 = gs2.bounding_box().expect("row group 2 bbox");
        assert_eq!((bb2.get_xmin(), bb2.get_xmax(), bb2.get_ymin(), bb2.get_ymax()), (500.0, 510.0, 600.0, 610.0));
        assert_eq!((bb2.get_zmin(), bb2.get_mmin()), (None, None));
        // Standard byte min/max statistics are suppressed on Geometry columns per the Parquet spec.
        if let Some(s) = yes_meta.row_group(0).column(1).statistics() {
            assert!(!s.min_bytes_opt().is_some() && !s.max_bytes_opt().is_some());
        }

        // ONLY + custom GEOMETRY_NAME + ZSTD: no geo metadata, no covering bbox, Geometry logical type and stats kept.
        let only_bytes =
            write_opts(&[("ROW_GROUP_SIZE", "2"), ("USE_PARQUET_GEO_TYPES", "ONLY"), ("GEOMETRY_NAME", "geom"), ("COMPRESSION", "ZSTD")]);
        let only_meta = ParquetRecordBatchReaderBuilder::try_new(only_bytes.clone()).unwrap().metadata().clone();
        let only_cols: Vec<&str> = only_meta.file_metadata().schema_descr().columns().iter().map(|c| c.name()).collect();
        assert_eq!(only_cols, ["id", "geom"]);
        assert!(file_geo(&only_meta).is_null(), "ONLY omits geo metadata");
        assert!(matches!(only_meta.file_metadata().schema_descr().column(1).logical_type_ref(), Some(LogicalType::Geometry(_))));
        assert!(only_meta.row_group(0).column(1).geo_statistics().is_some());
        assert!(only_meta.row_group(2).column(1).geo_statistics().is_some());

        // Row groups expose native bounds without a covering column.
        let rgs = row_groups(only_bytes.clone()).unwrap();
        assert_eq!(rgs.len(), 3);
        assert_eq!(rgs[0].bbox, Some([10.0, 20.0, 15.0, 30.0]));
        assert_eq!(rgs[1].bbox, None);
        assert_eq!(rgs[2].bbox, Some([500.0, 600.0, 510.0, 610.0]));

        // Feature reader and spatial filter round-trip an ONLY file (CRS, geometries, attributes).
        let back = parse(only_bytes.to_vec(), "t").unwrap();
        assert_eq!(back.crs_epsg(), Some(32632));
        assert_eq!(back.features.len(), 5);
        assert_eq!(back.features[0].geometry, layer.features[0].geometry);
        assert_eq!(back.features[4].geometry, layer.features[4].geometry);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only.parquet");
        std::fs::write(&path, &only_bytes).unwrap();
        let filtered = read_filtered(path.to_str().unwrap(), Some((499.0, 599.0, 511.0, 611.0))).unwrap();
        assert_eq!(filtered.features.len(), 1);
        assert_eq!(filtered.features[0].fid, 4);

        // Arrow reader recognizes the native Geometry column, GeoArrow extension, CRS, and spatial filter.
        let batches = crate::arrow::open_geoparquet(
            path.to_str().unwrap(),
            &crate::arrow::GeoParquetReadOptions { bbox: Some((499.0, 599.0, 511.0, 611.0)), ..Default::default() },
        )
        .unwrap();
        let schema = batches.schema();
        let gfield = schema.field_with_name("geom").unwrap();
        assert_eq!(gfield.metadata().get("ARROW:extension:name").map(String::as_str), Some("geoarrow.wkb"));
        let rows: usize = batches.map(|b| b.unwrap().num_rows()).sum();
        assert_eq!(rows, 1);

        // WGS 84 (EPSG:4326) omits crs in Geometry logical type (Parquet spec default = OGC:CRS84).
        let mut wgs = Layer::new("wgs").with_epsg(4326);
        wgs.push(Feature { fid: 0, geometry: Some(Geometry::point(12.2, 44.4)), attributes: vec![] });
        let mut o = ParquetOptions::default();
        o.set("USE_PARQUET_GEO_TYPES", "ONLY").unwrap();
        let wgs_bytes = bytes::Bytes::from(to_bytes_with(&wgs, &o).unwrap());
        let wgs_meta = ParquetRecordBatchReaderBuilder::try_new(wgs_bytes.clone()).unwrap().metadata().clone();
        match wgs_meta.file_metadata().schema_descr().column(0).logical_type_ref() {
            Some(LogicalType::Geometry(g)) => assert_eq!(g.crs, None),
            other => panic!("expected Geometry(crs=None), got {other:?}"),
        }
        let wgs_back = parse(wgs_bytes.to_vec(), "wgs").unwrap();
        assert_eq!(wgs_back.crs_epsg(), Some(4326));
        assert_eq!(wgs_back.geom_type, Some(GeometryType::Point));

        // Mixed-dimension geometry: write_iso_wkb fills missing Z with 0.0, so zmin includes 0.0.
        let mut mixed_z = Layer::new("mixed_z").with_epsg(4326);
        mixed_z.push(Feature {
            fid: 0,
            geometry: Some(Geometry::LineString(vec![Coord::xyz(1.0, 2.0, 5.0), Coord::xy(3.0, 4.0)])),
            attributes: vec![],
        });
        let mixed_bytes = bytes::Bytes::from(to_bytes_with(&mixed_z, &o).unwrap());
        let mixed_meta = ParquetRecordBatchReaderBuilder::try_new(mixed_bytes).unwrap().metadata().clone();
        let mixed_bb = mixed_meta.row_group(0).column(0).geo_statistics().unwrap().bounding_box().unwrap();
        assert_eq!((mixed_bb.get_zmin(), mixed_bb.get_zmax()), (Some(0.0), Some(5.0)));

        // A row group with a non-finite XY vertex omits its native bbox (so readers cannot prune it)
        // while still recording geospatial_types.
        let mut unbounded = Layer::new("unbounded").with_epsg(4326);
        unbounded.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
        unbounded.push(Feature { fid: 1, geometry: Some(Geometry::point(f64::INFINITY, 2.0)), attributes: vec![] });
        let unb_bytes = bytes::Bytes::from(to_bytes_with(&unbounded, &o).unwrap());
        let unb_meta = ParquetRecordBatchReaderBuilder::try_new(unb_bytes).unwrap().metadata().clone();
        let unb_gs = unb_meta.row_group(0).column(0).geo_statistics().expect("types still recorded");
        assert!(unb_gs.bounding_box().is_none(), "non-finite XY must omit native bbox");
        assert_eq!(unb_gs.geospatial_types().map(Vec::as_slice), Some(&[1][..]));

        // Unknown CRS encodes as "srid:0" in Parquet Geometry logical type and round-trips as unknown.
        let mut unknown_crs = Layer::new("nocrs");
        unknown_crs.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
        let nocrs_bytes = bytes::Bytes::from(to_bytes_with(&unknown_crs, &o).unwrap());
        let nocrs_meta = ParquetRecordBatchReaderBuilder::try_new(nocrs_bytes.clone()).unwrap().metadata().clone();
        match nocrs_meta.file_metadata().schema_descr().column(0).logical_type_ref() {
            Some(LogicalType::Geometry(g)) => assert_eq!(g.crs.as_deref(), Some("srid:0")),
            other => panic!("expected Geometry(crs=Some(\"srid:0\")), got {other:?}"),
        }
        let nocrs_back = parse(nocrs_bytes.to_vec(), "nocrs").unwrap();
        assert!(nocrs_back.crs_epsg().is_none() && nocrs_back.crs_wkt().is_none());

        // Native Geography column with spherical/karney edges (e.g. LINESTRING(-45 60, 45 60)
        // bowing to ~67.8 deg) is not dropped by planar row-group pruning or row filtering, even
        // when a planar covering bbox column with ymax=60 is present, and preserves KARNEY edges.
        {
            use arrow_array::{Float64Array, StructArray};
            use parquet::arrow::arrow_writer::ArrowWriterOptions;
            let bbox_fields = arrow_schema::Fields::from(vec![
                Field::new("xmin", DataType::Float64, false),
                Field::new("ymin", DataType::Float64, false),
                Field::new("xmax", DataType::Float64, false),
                Field::new("ymax", DataType::Float64, false),
            ]);
            let schema = Arc::new(Schema::new(vec![
                Field::new("geometry", DataType::Binary, true),
                Field::new("bbox", DataType::Struct(bbox_fields.clone()), true),
            ]));
            let pschema = parquet::schema::types::SchemaDescriptor::new(Arc::new(
                parquet::schema::types::Type::group_type_builder("schema")
                    .with_fields(vec![
                        Arc::new(
                            parquet::schema::types::Type::primitive_type_builder("geometry", parquet::basic::Type::BYTE_ARRAY)
                                .with_repetition(parquet::basic::Repetition::OPTIONAL)
                                .with_logical_type(Some(LogicalType::geography(None, Some(EdgeInterpolationAlgorithm::KARNEY))))
                                .build()
                                .unwrap(),
                        ),
                        Arc::new(
                            parquet::schema::types::Type::group_type_builder("bbox")
                                .with_repetition(parquet::basic::Repetition::OPTIONAL)
                                .with_fields(vec![
                                    Arc::new(
                                        parquet::schema::types::Type::primitive_type_builder("xmin", parquet::basic::Type::DOUBLE)
                                            .with_repetition(parquet::basic::Repetition::REQUIRED)
                                            .build()
                                            .unwrap(),
                                    ),
                                    Arc::new(
                                        parquet::schema::types::Type::primitive_type_builder("ymin", parquet::basic::Type::DOUBLE)
                                            .with_repetition(parquet::basic::Repetition::REQUIRED)
                                            .build()
                                            .unwrap(),
                                    ),
                                    Arc::new(
                                        parquet::schema::types::Type::primitive_type_builder("xmax", parquet::basic::Type::DOUBLE)
                                            .with_repetition(parquet::basic::Repetition::REQUIRED)
                                            .build()
                                            .unwrap(),
                                    ),
                                    Arc::new(
                                        parquet::schema::types::Type::primitive_type_builder("ymax", parquet::basic::Type::DOUBLE)
                                            .with_repetition(parquet::basic::Repetition::REQUIRED)
                                            .build()
                                            .unwrap(),
                                    ),
                                ])
                                .build()
                                .unwrap(),
                        ),
                    ])
                    .build()
                    .unwrap(),
            ));
            let line = Geometry::LineString(vec![Coord::xy(-45.0, 60.0), Coord::xy(45.0, 60.0)]);
            let bbox_arr = StructArray::new(
                bbox_fields,
                vec![
                    Arc::new(Float64Array::from(vec![-45.0])),
                    Arc::new(Float64Array::from(vec![60.0])),
                    Arc::new(Float64Array::from(vec![45.0])),
                    Arc::new(Float64Array::from(vec![60.0])),
                ],
                None,
            );
            let batch = RecordBatch::try_new(
                schema.clone(),
                vec![Arc::new(arrow_array::BinaryArray::from_iter_values([line.to_wkb()])), Arc::new(bbox_arr)],
            )
            .unwrap();
            let mut buf = Vec::new();
            let mut w =
                ArrowWriter::try_new_with_options(&mut buf, schema, ArrowWriterOptions::new().with_parquet_schema(pschema)).unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            let geog_path = dir.path().join("geog.parquet");
            std::fs::write(&geog_path, &buf).unwrap();
            let filtered = read_filtered(geog_path.to_str().unwrap(), Some((-1.0, 67.0, 1.0, 69.0))).unwrap();
            assert_eq!(filtered.features.len(), 1, "spherical edge must not be dropped by planar filter");
            let arrow_batches = crate::arrow::open_geoparquet(
                geog_path.to_str().unwrap(),
                &crate::arrow::GeoParquetReadOptions { bbox: Some((-1.0, 67.0, 1.0, 69.0)), ..Default::default() },
            )
            .unwrap();
            let geo_meta: Value = serde_json::from_str(arrow_batches.schema().metadata().get("geo").unwrap()).unwrap();
            assert_eq!(geo_meta["version"], "1.1.0");
            let ext_meta: Value =
                serde_json::from_str(arrow_batches.schema().field(0).metadata().get("ARROW:extension:metadata").unwrap()).unwrap();
            assert_eq!(ext_meta["edges"], "karney");
            let arrow_rows: usize = arrow_batches.map(|b| b.unwrap().num_rows()).sum();
            assert_eq!(arrow_rows, 1);

            // Also verify GeoParquet 1.1 with edges="spherical" and a covering bbox column (ymax=60)
            // does not prune the row group on either ParquetStream or GeoParquetBatches.
            let geo_kv = json!({
                "version": "1.1.0",
                "primary_column": "geometry",
                "columns": {
                    "geometry": {
                        "encoding": "WKB",
                        "geometry_types": ["LineString"],
                        "edges": "spherical",
                        "covering": {
                            "bbox": {
                                "xmin": ["bbox", "xmin"],
                                "ymin": ["bbox", "ymin"],
                                "xmax": ["bbox", "xmax"],
                                "ymax": ["bbox", "ymax"]
                            }
                        }
                    }
                }
            });
            let cov_schema = Arc::new(Schema::new_with_metadata(
                vec![
                    Field::new("geometry", DataType::Binary, true),
                    Field::new(
                        "bbox",
                        DataType::Struct(arrow_schema::Fields::from(vec![
                            Field::new("xmin", DataType::Float64, false),
                            Field::new("ymin", DataType::Float64, false),
                            Field::new("xmax", DataType::Float64, false),
                            Field::new("ymax", DataType::Float64, false),
                        ])),
                        true,
                    ),
                ],
                std::collections::HashMap::from([("geo".to_string(), geo_kv.to_string())]),
            ));
            let cov_batch = RecordBatch::try_new(cov_schema.clone(), batch.columns().to_vec()).unwrap();
            let mut cov_buf = Vec::new();
            let mut cw = ArrowWriter::try_new(&mut cov_buf, cov_schema, None).unwrap();
            cw.write(&cov_batch).unwrap();
            cw.close().unwrap();
            let cov_path = dir.path().join("geog_covering.parquet");
            std::fs::write(&cov_path, &cov_buf).unwrap();
            let cov_filtered = read_filtered(cov_path.to_str().unwrap(), Some((-1.0, 67.0, 1.0, 69.0))).unwrap();
            assert_eq!(cov_filtered.features.len(), 1);
            let cov_arrow = crate::arrow::open_geoparquet(
                cov_path.to_str().unwrap(),
                &crate::arrow::GeoParquetReadOptions { bbox: Some((-1.0, 67.0, 1.0, 69.0)), ..Default::default() },
            )
            .unwrap();
            assert_eq!(cov_arrow.map(|b| b.unwrap().num_rows()).sum::<usize>(), 1);
        }

        // ONLY with explicit WRITE_COVERING_BBOX=YES keeps the covering column while omitting geo metadata.
        let only_bbox = write_opts(&[("USE_PARQUET_GEO_TYPES", "ONLY"), ("WRITE_COVERING_BBOX", "YES")]);
        let only_bbox_meta = ParquetRecordBatchReaderBuilder::try_new(only_bbox).unwrap().metadata().clone();
        let cols: Vec<&str> = only_bbox_meta.file_metadata().schema_descr().columns().iter().map(|c| c.name()).collect();
        assert_eq!(cols, ["id", "geometry", "xmin", "ymin", "xmax", "ymax"]);
        assert!(file_geo(&only_bbox_meta).is_null());
    }

    /// Streaming conversion with `USE_PARQUET_GEO_TYPES=ONLY`, `SORT_BY_BBOX=YES` and small
    /// `ROW_GROUP_SIZE` prunes row groups on sparse reads without a covering bbox column.
    #[test]
    fn parquet_geo_types_only_prunes_row_groups_without_covering_bbox() {
        let l = scrambled_grid();
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("in.parquet"), dir.path().join("only.parquet"));
        write(&l, src.to_str().unwrap()).unwrap();
        let mut options = crate::stream::ConvertOptions::default();
        options
            .write
            .set_creation_options("only.parquet", [("USE_PARQUET_GEO_TYPES", "ONLY"), ("SORT_BY_BBOX", "YES"), ("ROW_GROUP_SIZE", "8")])
            .unwrap();
        crate::stream::convert(src.to_str().unwrap(), dst.to_str().unwrap(), &options).unwrap();
        let raw = std::fs::read(&dst).unwrap();
        let meta = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(raw.clone())).unwrap().metadata().clone();
        assert!(file_geo(&meta).is_null());
        assert_eq!(meta.file_metadata().schema_descr().num_columns(), 2);
        let rgs = row_groups(bytes::Bytes::from(raw)).unwrap();
        // 64 bounded polygons (8 row groups of 8) + 1 trailing null geometry row group.
        assert_eq!(rgs.len(), 9);
        assert!(rgs[..8].iter().all(|g| g.bbox.is_some()));
        assert_eq!(rgs[8].bbox, None);
        // Most bounded row groups do not overlap (-0.1..1.1, -0.1..1.1) and are pruned by native stats.
        let matching_rgs =
            rgs[..8].iter().filter(|g| g.bbox.is_some_and(|b| b[0] <= 1.1 && b[2] >= -0.1 && b[1] <= 1.1 && b[3] >= -0.1)).count();
        assert_eq!(matching_rgs, 1);
        let inside = read_filtered(dst.to_str().unwrap(), Some((-0.1, -0.1, 1.1, 1.1))).unwrap();
        let reference = read_filtered(src.to_str().unwrap(), Some((-0.1, -0.1, 1.1, 1.1))).unwrap();
        assert_eq!(inside.features.len(), reference.features.len());
        assert!(inside.features.len() < l.features.len());
    }

    /// A layer of many polygons with one hole each would otherwise hold room for others.
    #[test]
    fn geoarrow_polygons_take_no_more_room_than_their_rings() {
        let square = |side: f64| vec![Coord::xy(0.0, 0.0), Coord::xy(side, 0.0), Coord::xy(side, side), Coord::xy(0.0, side)];
        for holes in 0..4 {
            let polygon = Geometry::polygon(square(9.0), (0..holes).map(|i| square(f64::from(i) + 1.0)).collect());
            for layout in [CoordinateLayout::Separated, CoordinateLayout::Interleaved] {
                let column = native_column_of(std::iter::once(Some(&polygon)), Native::Polygon, false, false, layout).unwrap();
                let read = geometry(column.as_ref(), 0, "polygon");
                assert_eq!(read.as_ref(), Some(&polygon), "{holes} holes");
                let Some(Geometry::Polygon { interiors, .. }) = read else { unreachable!() };
                assert_eq!(interiors.capacity(), interiors.len(), "{holes} holes");
            }
        }
    }

    #[test]
    fn decodes_non_null_empty_native_geoarrow_polygons_and_scalar_infinities() {
        use crate::arrow::{ArrowWriteOptions, CoordinateLayout, GeometryEncoding, layer_from_arrow, layer_to_arrow};
        use parquet::arrow::ArrowWriter;
        use parquet::file::metadata::KeyValue;
        use parquet::file::properties::WriterProperties;

        let square = Geometry::polygon(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0), Coord::xy(0.0, 2.0)], vec![]);
        let empty_poly = Geometry::polygon(vec![], vec![]);

        let mut layer = Layer::new("polys").with_epsg(4326);
        layer.add_field(FieldDef::new("val", FieldType::Float));
        layer.push(Feature { fid: 0, geometry: Some(square.clone()), attributes: vec![FieldValue::Float(1.5)] });
        layer.push(Feature { fid: 1, geometry: Some(empty_poly.clone()), attributes: vec![FieldValue::Float(f64::INFINITY)] });
        layer.push(Feature { fid: 2, geometry: None, attributes: vec![FieldValue::Float(f64::NEG_INFINITY)] });
        layer.push(Feature { fid: 3, geometry: Some(empty_poly.clone()), attributes: vec![FieldValue::Null] });

        for (coordinates, geo_encoding) in [(CoordinateLayout::Separated, "polygon"), (CoordinateLayout::Interleaved, "geoarrow.polygon")] {
            let table = layer_to_arrow(
                &layer,
                &ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, coordinates, ..Default::default() },
            )
            .unwrap();
            let geo_json = serde_json::json!({
                "version": "1.1.0",
                "primary_column": "geometry",
                "columns": {
                    "geometry": {
                        "encoding": geo_encoding,
                        "geometry_types": ["Polygon"]
                    }
                }
            })
            .to_string();
            let props = WriterProperties::builder().set_key_value_metadata(Some(vec![KeyValue::new("geo".to_string(), geo_json)])).build();
            let mut buf = Vec::new();
            {
                let mut writer = ArrowWriter::try_new(&mut buf, table.schema.clone(), Some(props)).unwrap();
                for b in &table.batches {
                    writer.write(b).unwrap();
                }
                writer.close().unwrap();
            }

            let parsed = parse(buf.clone(), "polys").unwrap();
            assert_eq!(parsed.features[0].geometry, Some(square.clone()));
            assert_eq!(parsed.features[1].geometry, Some(empty_poly.clone()));
            assert_eq!(parsed.features[2].geometry, None);
            assert_eq!(parsed.features[3].geometry, Some(empty_poly.clone()));
            assert_eq!(parsed.features[0].attributes[0], FieldValue::Float(1.5));
            assert_eq!(parsed.features[1].attributes[0], FieldValue::Float(f64::INFINITY));
            assert_eq!(parsed.features[2].attributes[0], FieldValue::Float(f64::NEG_INFINITY));
            assert_eq!(parsed.features[3].attributes[0], FieldValue::Null);

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("polys.parquet");
            std::fs::write(&path, &buf).unwrap();
            let filtered = read_filtered(path.to_str().unwrap(), Some((0.0, 0.0, 10.0, 10.0))).unwrap();
            assert_eq!(filtered.features.len(), 1);
            assert_eq!(filtered.features[0].geometry, Some(square.clone()));

            let batches: Vec<_> = crate::arrow::open_geoparquet(path.to_str().unwrap(), &Default::default())
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            let from_batches = layer_from_arrow(&batches[0].schema(), &batches, "polys").unwrap();
            assert_eq!(from_batches.features[1].geometry, Some(empty_poly.clone()));
            assert_eq!(from_batches.features[2].geometry, None);
        }

        // Malformed storage in a "polygon" column (both non-empty and zero-length List<Float64>,
        // and nested scalar List<List<Float64>>) must return None, not POLYGON EMPTY.
        let malformed =
            arrow_array::ListArray::from_iter_primitive::<Float64Type, _, _>(vec![Some(vec![Some(1.0)]), Some(Vec::<Option<f64>>::new())]);
        assert_eq!(geometry(&malformed, 0, "polygon"), None);
        assert_eq!(geometry(&malformed, 1, "polygon"), None);

        let flat_vals = Arc::new(arrow_array::Float64Array::from(vec![1.0])) as ArrayRef;
        let flat_field = Arc::new(Field::new("item", DataType::Float64, false));
        let inner_list = arrow_array::ListArray::new(flat_field, arrow_buffer::OffsetBuffer::from_lengths([1]), flat_vals, None);
        let malformed_2d = arrow_array::ListArray::new(
            Arc::new(Field::new("rings", inner_list.data_type().clone(), false)),
            arrow_buffer::OffsetBuffer::from_lengths([1]),
            Arc::new(inner_list),
            None,
        );
        assert_eq!(geometry(&malformed_2d, 0, "polygon"), None);

        // A zero-ring Struct missing `y` must return None, not POLYGON EMPTY.
        let bad_fields = Fields::from(vec![Field::new("x", DataType::Float64, false)]);
        let bad_coords =
            Arc::new(StructArray::new(bad_fields.clone(), vec![Arc::new(Float64Array::from(Vec::<f64>::new()))], None)) as ArrayRef;
        let bad_ring_list = arrow_array::ListArray::new(
            Arc::new(Field::new("vertices", DataType::Struct(bad_fields), false)),
            arrow_buffer::OffsetBuffer::from_lengths([0]),
            bad_coords,
            None,
        );
        let bad_poly_col = arrow_array::ListArray::new(
            Arc::new(Field::new("rings", bad_ring_list.data_type().clone(), false)),
            arrow_buffer::OffsetBuffer::from_lengths([0]),
            Arc::new(bad_ring_list),
            None,
        );
        assert_eq!(geometry(&bad_poly_col, 0, "polygon"), None);

        // MultiPolygon containing an empty polygon part filters out the empty part cleanly.
        let mut mp_layer = Layer::new("mpolys").with_epsg(4326);
        let tri = (Ring::new(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(2.0, 2.0)]), vec![]);
        mp_layer.push(Feature { fid: 0, geometry: Some(Geometry::MultiPolygon(vec![])), attributes: vec![] });
        mp_layer.push(Feature {
            fid: 1,
            geometry: Some(Geometry::MultiPolygon(vec![(Ring::default(), vec![]), tri.clone()])),
            attributes: vec![],
        });
        let mp_table =
            layer_to_arrow(&mp_layer, &ArrowWriteOptions { geometry_encoding: GeometryEncoding::GeoArrow, ..Default::default() }).unwrap();
        let mp_geo = serde_json::json!({
            "version": "1.1.0",
            "primary_column": "geometry",
            "columns": { "geometry": { "encoding": "multipolygon", "geometry_types": ["MultiPolygon"] } }
        })
        .to_string();
        let mp_props = WriterProperties::builder().set_key_value_metadata(Some(vec![KeyValue::new("geo".to_string(), mp_geo)])).build();
        let mut mp_buf = Vec::new();
        {
            let mut writer = ArrowWriter::try_new(&mut mp_buf, mp_table.schema.clone(), Some(mp_props)).unwrap();
            for b in &mp_table.batches {
                writer.write(b).unwrap();
            }
            writer.close().unwrap();
        }
        let mp_parsed = parse(mp_buf, "mpolys").unwrap();
        assert_eq!(mp_parsed.features[0].geometry, Some(Geometry::MultiPolygon(vec![])));
        assert_eq!(mp_parsed.features[1].geometry, Some(Geometry::MultiPolygon(vec![tri])));
    }

    /// The raw footer key-value list carries a single `ARROW:schema` entry whose metadata holds
    /// the same `geo` value as the footer (or none under `USE_PARQUET_GEO_TYPES=ONLY`).
    #[test]
    fn footer_arrow_schema_is_unique_and_carries_geo_metadata() {
        let mut l = Layer::new("t").with_epsg(3857);
        l.add_field(FieldDef::new("n", FieldType::Integer));
        l.push(Feature { fid: 1, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        for (mode, expect_geo) in [("NO", true), ("YES", true), ("ONLY", false)] {
            let mut options = ParquetOptions::default();
            options.set("USE_PARQUET_GEO_TYPES", mode).unwrap();
            let bytes = to_bytes_with(&l, &options).unwrap();
            let builder = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
            let file_meta = builder.metadata().file_metadata();
            let kv = file_meta.key_value_metadata().unwrap();
            let arrow_schemas: Vec<_> = kv.iter().filter(|k| k.key == "ARROW:schema").cloned().collect();
            assert_eq!(arrow_schemas.len(), 1, "mode={mode}");
            let footer_geo: Vec<_> = kv.iter().filter(|k| k.key == "geo").collect();
            assert_eq!(footer_geo.len(), usize::from(expect_geo), "mode={mode}");
            let embedded = parquet::arrow::parquet_to_arrow_schema(file_meta.schema_descr(), Some(&arrow_schemas)).unwrap();
            let schema_geo = embedded.metadata().get("geo").map(String::as_str);
            let expected = footer_geo.first().and_then(|k| k.value.as_deref());
            assert_eq!(schema_geo, expected, "mode={mode}");
        }
    }
}
