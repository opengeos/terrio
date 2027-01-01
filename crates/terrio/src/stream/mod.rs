//! Vector layers read and written as streams of features, for layers larger than memory.
//!
//! [`open_layers`] opens the layers of a dataset as [`FeatureReader`]s, which read the features a
//! chunk at a time: GeoPackage (a leaf page of the table at a time, through the R-tree with a
//! spatial filter), FlatGeobuf, GeoParquet (a record batch at a time, skipping row groups outside
//! a spatial filter), Shapefile, GeoJSON and GeoJSON text sequences, CSV, and GML (a feature at
//! a time, one layer per feature type), and INTERLIS XTF (in one pass that spools each class to a
//! temporary file). GeoJSON, CSV and GML files are read twice: once to infer
//! the fields, as GDAL does, then for the features (each GML layer reads the document again).
//! Other formats are read whole and handed out in chunks.
//!
//! [`FeatureWriter`] writes a layer chunk by chunk: GeoJSON, GeoJSON text sequences, CSV,
//! Shapefile, FlatGeobuf (its features spooled to a temporary file, then sorted along the
//! Hilbert curve behind the spatial index, as GDAL does) and GeoParquet (a row group at a time).
//! The column types and headers of CSV, Shapefile, GeoPackage and GeoParquet files depend on the
//! values (the widths of Shapefile fields, 32 or 64-bit integers...): those writers take a
//! [`LayerProfile`] of the features, which a first pass over them computes, so that a streamed
//! file is identical to the one [`crate::write_vector`] writes. FlatGeobuf needs no first pass:
//! its types are decided as the features come, and the features spooled before they widen are
//! re-encoded. Other formats are written whole when the writer finishes.
//!
//! [`convert`] combines them, as `terrio convert` does for vector layers: the features flow from
//! the reader through the `ogr2ogr`-style options ([`crate::ops::vector_filter::Translator`]) to
//! the writer. An indexed FlatGeobuf also keeps per-feature index data in memory.
//!
//! ```no_run
//! let mut readers = terrio::stream::open_layers("buildings.gpkg", &Default::default(), 65536)?;
//! let reader = &mut readers[0];
//! while let Some(chunk) = reader.read_chunk(10_000)? {
//!     println!("{} features", chunk.features.len());
//! }
//! # Ok::<(), terrio::Error>(())
//! ```

mod flatgeobuf;
mod json;

pub use flatgeobuf::{FlatGeobufIndex, FlatGeobufWriteLimits, FlatGeobufWriteOptions};

#[cfg(feature = "flatgeobuf")]
use flatgeobuf::FgbSink;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite;

pub use crate::drivers::vector::profile::{FieldProfile, GeometryProfile, LayerProfile};

use crate::dataset::{VectorOpenOptions, VectorWriteOptions};
use crate::drivers::gtiff_update::{Staged, replace_failed, stage_existing};
#[cfg(feature = "flatgeobuf")]
use crate::drivers::vector::flatgeobuf as fgb;
#[cfg(feature = "sqlite")]
use crate::drivers::vector::gpkg_read;
use crate::drivers::vector::{csv, geojson, gml, interlis, shapefile};
#[cfg(feature = "parquet")]
use crate::drivers::vector::{geoparquet, geoparquet_stored::StoredColumns, parquet_options::ParquetOptions};
use crate::formats::VectorDriver;
use crate::ops::vector_filter::{Translator, VectorTranslateOptions, WriteMode, overwrite_replaces_file, write_vector_with_mode};
use crate::ops::vector_schema::OgrType;
use crate::vector::{Feature, FieldValue, Layer};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};

/// The default number of features in a chunk.
pub const DEFAULT_CHUNK: usize = 65536;

/// The most a chunk holds, about, in bytes: a chunk stops there even short of the number of
/// features asked for, so that layers of large geometries are read in bounded memory.
pub const CHUNK_BYTES: usize = 64 << 20;

/// The chunks of conversions to GeoPackage and FlatGeobuf, whose rows are written one after
/// another while the next chunk is read (see [`write_ahead`]): smaller chunks hold less, and cost
/// no time there.
pub(crate) const AHEAD_CHUNK_BYTES: usize = 16 << 20;

/// The raw bytes (WKB and record payloads) a source reads into a batch, at most about, for
/// chunks of `chunk_bytes`: an eighth, as a coordinate of 16 bytes in WKB takes 48 decoded, and
/// batches small next to a chunk keep the features buffered beyond it few.
fn source_bytes(chunk_bytes: usize) -> usize {
    chunk_bytes / 8
}

/// The memory a feature takes, about: its coordinates and its values (without their text, which
/// large geometries outweigh).
fn feature_size(f: &Feature) -> usize {
    let coords = f.geometry.as_ref().map_or(0, crate::vector::coord_count);
    std::mem::size_of::<Feature>()
        + coords * std::mem::size_of::<crate::vector::Coord>()
        + f.attributes.len() * std::mem::size_of::<FieldValue>()
}

/// Layer bounds recorded in format headers or metadata (matching GDAL's `OGRLayer::GetExtent`),
/// when unfiltered and available without scanning features.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum StoredExtent {
    /// The format stores no extent, or a filter/range subsets the features.
    Unknown,
    /// Header metadata indicates the layer has zero geometries.
    Empty,
    /// Finite bounds `(min_x, min_y, max_x, max_y)` with `min_x <= max_x` and `min_y <= max_y`.
    Bounds((f64, f64, f64, f64)),
}

type ReopenSource = std::sync::Arc<dyn Fn() -> Result<Box<dyn FeatureSource>> + Send + Sync>;
#[cfg(feature = "parquet")]
type ReopenParquet = std::sync::Arc<dyn Fn() -> Result<geoparquet::ParquetStream> + Send + Sync>;
#[cfg(feature = "sqlite")]
type OpenGpkgDb = std::sync::Arc<dyn Fn() -> Result<sqlite::FileDb> + Send + Sync>;

/// A source of features, read a batch at a time.
trait FeatureSource: Send {
    /// Pushes an attribute predicate into a source before its first batch, when supported.
    fn filter_attributes(&mut self, _expression: &crate::ops::sql::Expression) -> Result<()> {
        Ok(())
    }
    /// Stored layer bounds from format headers/metadata when known and unfiltered.
    fn stored_extent(&self) -> Result<StoredExtent> {
        Ok(StoredExtent::Unknown)
    }
    /// The next batch of features; `None` at the end.
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>>;
    /// Sets the raw bytes a batch holds, at most about (see [`source_bytes`]), for sources that
    /// count them.
    fn set_batch_bytes(&mut self, _bytes: usize) {}
    /// Reads only the fields `keep` (indices into the layer's fields) from now on, when the source
    /// can skip the others before decoding them (a GeoParquet file's columns); `false` otherwise.
    fn select_columns(&mut self, _keep: &[usize]) -> Result<bool> {
        Ok(false)
    }
    /// Reads no geometry from now on, when the source can skip it before decoding it (a
    /// GeoParquet file's geometry column); `false` otherwise.
    fn skip_geometry(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// The next features as a record batch of `enc`, of at most `max` rows, for a source that
    /// decodes its features into Arrow columns without a [`Feature`] each: `Some(Ok(None))` at the
    /// end, and `None` when it cannot for this encoder, always or never from its first batch on.
    #[cfg(feature = "parquet")]
    fn next_record_batch(&mut self, _enc: &crate::arrow::ArrowEncoder, _max: usize) -> Option<Result<Option<arrow_array::RecordBatch>>> {
        None
    }

    /// Keeps the fields' columns for a GeoParquet writer to write as the source file stores them
    /// (see [`geoparquet::ParquetStream::store_columns`]); `None` when the source has none.
    #[cfg(feature = "parquet")]
    fn store_columns(
        &mut self,
        _used: &[usize],
        _written: &[(usize, String)],
        _whole_structs: Option<&[crate::vector::FieldDef]>,
        _options: &ParquetOptions,
    ) -> Option<StoredColumns> {
        None
    }

    /// The type of the Arrow column that holds a field, when the source has one.
    #[cfg(feature = "parquet")]
    fn column_type(&self, _field: usize) -> Option<&arrow_schema::DataType> {
        None
    }

    /// The bytes kept beside each feature of the last batch.
    fn stored_bytes(&self) -> usize {
        0
    }

    /// The same source from its first feature, with the fields selected so far, when it can start
    /// over without opening the dataset again.
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        None
    }

    /// The features not yet read, when the source holds them in memory.
    fn unread(&self) -> Option<&[Feature]> {
        None
    }
}

/// The features of a source that reads every feature, kept when their geometry's envelope
/// intersects `rect` (corners in any order), as [`crate::drivers::vector::read`] keeps them: what
/// a stream of a format without its own spatial filter yields under one.
struct EnvelopeSource {
    inner: Box<dyn FeatureSource>,
    rect: (f64, f64, f64, f64),
}

impl FeatureSource for EnvelopeSource {
    fn filter_attributes(&mut self, expression: &crate::ops::sql::Expression) -> Result<()> {
        self.inner.filter_attributes(expression)
    }
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        while let Some(mut batch) = self.inner.next_batch()? {
            batch.retain(|f| f.geometry.as_ref().is_some_and(|g| crate::ops::vector_filter::bbox_intersects(g, self.rect)));
            if !batch.is_empty() {
                return Ok(Some(batch));
            }
        }
        Ok(None)
    }
    fn set_batch_bytes(&mut self, bytes: usize) {
        self.inner.set_batch_bytes(bytes);
    }
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let rect = self.rect;
        Some(self.inner.reopen()?.map(|inner| Box::new(EnvelopeSource { inner, rect }) as Box<dyn FeatureSource>))
    }
}

/// The features of a source that reads a local copy of a remote file, which lives as long as the
/// source does.
struct UrlSource {
    inner: Box<dyn FeatureSource>,
    /// `None` for a remote file read in place.
    copy: Option<std::sync::Arc<crate::vfs::LocalPath>>,
    /// The URL the copy was made from, which errors name in place of the copy.
    url: std::sync::Arc<str>,
}

impl UrlSource {
    /// An error of the source, naming the URL.
    fn naming(&self, e: Error) -> Error {
        match &self.copy {
            Some(copy) => crate::dataset::naming_resolved_dataset(e, &self.url, copy),
            None => crate::dataset::naming_remote_dataset(e, &self.url),
        }
    }
}

impl FeatureSource for UrlSource {
    fn filter_attributes(&mut self, expression: &crate::ops::sql::Expression) -> Result<()> {
        self.inner.filter_attributes(expression)
    }

    fn stored_extent(&self) -> Result<StoredExtent> {
        self.inner.stored_extent().map_err(|e| self.naming(e))
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        self.inner.next_batch().map_err(|e| self.naming(e))
    }

    #[cfg(feature = "parquet")]
    fn next_record_batch(&mut self, enc: &crate::arrow::ArrowEncoder, max: usize) -> Option<Result<Option<arrow_array::RecordBatch>>> {
        Some(self.inner.next_record_batch(enc, max)?.map_err(|e| self.naming(e)))
    }

    #[cfg(feature = "parquet")]
    fn store_columns(
        &mut self,
        used: &[usize],
        written: &[(usize, String)],
        whole_structs: Option<&[crate::vector::FieldDef]>,
        options: &ParquetOptions,
    ) -> Option<StoredColumns> {
        self.inner.store_columns(used, written, whole_structs, options)
    }

    fn stored_bytes(&self) -> usize {
        self.inner.stored_bytes()
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.inner.set_batch_bytes(bytes);
    }

    fn select_columns(&mut self, keep: &[usize]) -> Result<bool> {
        self.inner.select_columns(keep)
    }

    fn skip_geometry(&mut self) -> Result<bool> {
        self.inner.skip_geometry()
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (copy, url) = (self.copy.clone(), self.url.clone());
        Some(self.inner.reopen()?.map(|inner| Box::new(UrlSource { inner, copy, url }) as Box<dyn FeatureSource>))
    }
}

/// A range over live features emitted by a source, after its candidate filtering.
struct RangedSource {
    inner: Box<dyn FeatureSource>,
    initial_skip: usize,
    initial_remaining: Option<usize>,
    skip: usize,
    remaining: Option<usize>,
    /// The columns kept beside the features, those of the skipped ones too until they are dropped.
    #[cfg(feature = "parquet")]
    stored: Option<StoredColumns>,
}

impl FeatureSource for RangedSource {
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        if self.remaining == Some(0) {
            return Ok(None);
        }
        loop {
            let Some(mut features) = self.inner.next_batch()? else { return Ok(None) };
            let skipped = self.skip.min(features.len());
            #[cfg(feature = "parquet")]
            if let (Some(stored), Some(last)) = (&self.stored, features[..skipped].last()) {
                stored.drop_before(last.fid + 1);
            }
            features.drain(..skipped);
            self.skip -= skipped;
            if let Some(remaining) = &mut self.remaining {
                features.truncate(*remaining);
                *remaining -= features.len();
            }
            if !features.is_empty() {
                return Ok(Some(features));
            }
        }
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.inner.set_batch_bytes(bytes);
    }

    fn select_columns(&mut self, keep: &[usize]) -> Result<bool> {
        self.inner.select_columns(keep)
    }

    fn skip_geometry(&mut self) -> Result<bool> {
        self.inner.skip_geometry()
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (skip, remaining) = (self.initial_skip, self.initial_remaining);
        Some(self.inner.reopen()?.map(|inner| {
            Box::new(RangedSource {
                inner,
                initial_skip: skip,
                initial_remaining: remaining,
                skip,
                remaining,
                #[cfg(feature = "parquet")]
                stored: None,
            }) as Box<dyn FeatureSource>
        }))
    }

    #[cfg(feature = "parquet")]
    fn store_columns(
        &mut self,
        used: &[usize],
        written: &[(usize, String)],
        whole_structs: Option<&[crate::vector::FieldDef]>,
        options: &ParquetOptions,
    ) -> Option<StoredColumns> {
        self.stored = self.inner.store_columns(used, written, whole_structs, options);
        self.stored.clone()
    }

    #[cfg(feature = "parquet")]
    fn column_type(&self, field: usize) -> Option<&arrow_schema::DataType> {
        self.inner.column_type(field)
    }

    fn stored_bytes(&self) -> usize {
        self.inner.stored_bytes()
    }

    /// Not forwarded: `skip` and `max` count the source's rows before any WHERE clause, so a
    /// ranged source must see every row and leave the filtering to the query.
    fn filter_attributes(&mut self, _expression: &crate::ops::sql::Expression) -> Result<()> {
        Ok(())
    }
}

/// The features of a reader with some of their fields (see [`FeatureReader::select_fields`]).
struct SelectedFields {
    inner: FeatureReader,
    keep: Vec<usize>,
    /// The most features read from `inner` at a time.
    batch: usize,
}

impl FeatureSource for SelectedFields {
    fn stored_extent(&self) -> Result<StoredExtent> {
        if self.inner.started || !self.inner.buffer.is_empty() || self.inner.done {
            return Ok(StoredExtent::Unknown);
        }
        self.inner.source.stored_extent()
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (keep, batch) = (self.keep.clone(), self.batch);
        Some(self.inner.reopen()?.map(|inner| Box::new(SelectedFields { inner, keep, batch }) as Box<dyn FeatureSource>))
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let Some(mut chunk) = self.inner.read_chunk(self.batch)? else { return Ok(None) };
        keep_fields(&mut chunk.features, &self.keep);
        Ok(Some(chunk.features))
    }
}

/// Keeps only the attributes `keep` (indices into the features' fields) of features.
fn keep_fields(features: &mut [Feature], keep: &[usize]) {
    for f in features {
        f.attributes =
            keep.iter().map(|&i| f.attributes.get_mut(i).map_or(FieldValue::Null, |v| std::mem::replace(v, FieldValue::Null))).collect();
    }
}

/// Whether `path` is `parent`, or one of its members (`parent.member`), matched without case: a
/// flattened field `bbox.xmin` is a member of the column `bbox`, and a column `bbox.xmin` of the
/// struct `bbox`.
pub(crate) fn is_or_under(path: &str, parent: &str) -> bool {
    path.get(..parent.len()).is_some_and(|head| head.eq_ignore_ascii_case(parent))
        && path.get(parent.len()..).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The indices of the fields of `schema` that `columns` names, in the schema's order (see
/// [`FeatureReader::select_fields`]).
pub(crate) fn field_indices(schema: &crate::vector::Schema, columns: &[String]) -> Result<Vec<usize>> {
    let fields = schema.fields();
    if let Some(c) = columns.iter().find(|c| !fields.iter().any(|f| is_or_under(&f.name, c))) {
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        return Err(Error::InvalidArgument(format!("no field named {c:?} (fields: {})", names.join(", "))));
    }
    Ok((0..fields.len()).filter(|&i| columns.iter().any(|c| is_or_under(&fields[i].name, c))).collect())
}

/// A layer without its features: its name, fields, geometry type and CRS.
pub fn schema_of(layer: &Layer) -> Layer {
    Layer {
        name: layer.name.clone(),
        geom_type: layer.geom_type,
        crs: layer.crs.clone(),
        schema: layer.schema.clone(),
        features: Vec::new(),
        extent: None,
    }
}

/// A vector layer read as a stream of features.
pub struct FeatureReader {
    layer: Layer,
    source: Box<dyn FeatureSource>,
    /// The features read ahead, with their sizes (see [`feature_size`]), and the sum of those.
    buffer: VecDeque<(Feature, usize)>,
    buffered: usize,
    started: bool,
    /// The source hands columns out by the fields selected so far: no others can be selected.
    #[cfg(feature = "parquet")]
    batched: bool,
    done: bool,
    /// The most a chunk holds, about, in bytes, and the most read ahead.
    chunk_bytes: usize,
    /// The OGR types of the fields that hold lists, by name.
    list_types: BTreeMap<String, OgrType>,
    /// The `Integer` fields whose values, read whole before the stream, go beyond 32 bits.
    int64_fields: BTreeSet<String>,
    /// The driver that opened the source, when known.
    driver: Option<VectorDriver>,
}

impl FeatureReader {
    fn new(layer: Layer, source: Box<dyn FeatureSource>) -> Self {
        Self {
            layer: schema_of(&layer),
            source,
            buffer: VecDeque::new(),
            buffered: 0,
            started: false,
            #[cfg(feature = "parquet")]
            batched: false,
            done: false,
            chunk_bytes: CHUNK_BYTES,
            list_types: BTreeMap::new(),
            int64_fields: BTreeSet::new(),
            driver: None,
        }
    }

    fn with_driver(mut self, driver: VectorDriver) -> Self {
        self.driver = Some(driver);
        self
    }

    /// The driver that opened this stream, when known.
    pub(crate) fn driver(&self) -> Option<VectorDriver> {
        self.driver
    }

    /// A stream of the features of a layer read whole, whose `Integer` fields are typed from
    /// those features (see [`Self::ogr_type`]).
    fn whole(mut layer: Layer, batch: usize) -> Self {
        let int64_fields = (0..layer.schema.len())
            .filter(|&i| crate::ops::vector_schema::ogr_type(&layer, i).field_type == crate::ops::vector_schema::OgrFieldType::Integer64)
            .map(|i| layer.schema.fields()[i].name.clone())
            .collect();
        let features = std::mem::take(&mut layer.features);
        Self { int64_fields, ..Self::new(layer, Box::new(MemorySource { features: features.into_iter(), batch })) }
    }

    /// The OGR types of the fields that hold lists, by name, as
    /// [`crate::VectorDataset::list_types`] records them for the layer.
    pub fn list_types(&self) -> &BTreeMap<String, OgrType> {
        &self.list_types
    }

    /// The OGR type of field `i`, as [`crate::VectorDataset::ogr_type`] gives it (an `Integer`
    /// field holding values beyond 32 bits is told apart from its features, which a stream has
    /// not read: it is `Integer64` only when it declares a width of 10 or more, or when the
    /// format is read whole before it is streamed and its features hold such values).
    pub fn ogr_type(&self, i: usize) -> OgrType {
        use crate::ops::vector_schema::{OgrFieldSubType, OgrFieldType};
        let t = crate::dataset::typed_field(Some(&self.list_types), &self.layer, i);
        let wide = self.layer.schema.fields().get(i).is_some_and(|f| self.int64_fields.contains(&f.name));
        if wide && t == OgrType::new(OgrFieldType::Integer) {
            return OgrType { field_type: OgrFieldType::Integer64, subtype: OgrFieldSubType::None };
        }
        t
    }

    /// The layer read again from its first feature, without opening the dataset again, when its
    /// source can (see `FeatureSource::reopen`).
    pub fn reopen(&self) -> Option<Result<Self>> {
        let source = self.source.reopen()?;
        Some(source.map(|source| Self {
            list_types: self.list_types.clone(),
            int64_fields: self.int64_fields.clone(),
            ..Self::new(self.layer.clone(), source)
        }))
    }

    /// The profile of all the features this reader gives, for a writer whose types depend on the
    /// values (see [`crate::arrow::ArrowEncoder::needs_profile`]), read before any feature is.
    /// A layer read whole is profiled where it is. Otherwise the layer is read again, from the
    /// copy of a remote file the reader reads too (downloaded once) when it can start over (see
    /// `FeatureSource::reopen`), else from the reader `open_again` opens, `batch` features at a time.
    /// A reader wrapped to select fields or to give a feature range holds its layer in its source,
    /// not as the reader itself: it is read again.
    ///
    /// # Errors
    ///
    /// If reading the layer again fails.
    pub fn profile(&self, batch: usize, open_again: impl FnOnce() -> Result<Self>) -> Result<LayerProfile> {
        // A layer read whole (a remote FlatGeobuf file read through its index, for a bbox) is not
        // read again, which would fetch its features again once they pass the block cache. A
        // wrapped reader (selected fields, a feature range) does not show them, and is read again.
        if self.buffer.is_empty()
            && let Some(features) = self.source.unread()
        {
            let mut p = LayerProfile::new(&self.layer);
            p.add(features);
            return Ok(p);
        }
        let mut first = match self.reopen() {
            Some(first) => first?,
            None => open_again()?,
        };
        let mut p = LayerProfile::new(first.layer());
        while let Some(c) = first.read_chunk(batch)? {
            p.add(&c.features);
        }
        Ok(p)
    }

    /// Keeps the local copy of a remote file this reader reads until the reader is dropped; its
    /// errors name `url`.
    fn keeping(mut self, copy: &std::sync::Arc<crate::vfs::LocalPath>, url: &std::sync::Arc<str>) -> Self {
        self.source = Box::new(UrlSource { inner: self.source, copy: Some(copy.clone()), url: url.clone() });
        self
    }

    /// Names `url` in this reader's errors, of a remote file read in place.
    #[cfg(remote)]
    fn naming(mut self, url: &str) -> Self {
        self.source = Box::new(UrlSource { inner: self.source, copy: None, url: url.into() });
        self
    }

    /// Limits raw streamed sources once; whole-read fallbacks already kept their range.
    fn with_range(mut self, options: &VectorOpenOptions) -> Self {
        if options.has_range() {
            self.source = Box::new(RangedSource {
                inner: self.source,
                initial_skip: options.skip_features,
                initial_remaining: options.max_features,
                skip: options.skip_features,
                remaining: options.max_features,
                #[cfg(feature = "parquet")]
                stored: None,
            });
        }
        self
    }

    /// Reads chunks of about `bytes` at most rather than [`CHUNK_BYTES`].
    pub(crate) fn set_chunk_bytes(&mut self, bytes: usize) {
        self.chunk_bytes = bytes;
        self.source.set_batch_bytes(source_bytes(bytes));
    }

    /// Computes the layer's bounding box `(min_x, min_y, max_x, max_y)`, or `None` when it has
    /// no geometries, using stored format header/metadata bounds when available (matching GDAL's
    /// `OGRLayer::GetExtent`) or a streamed geometry scan of at most `batch` features per chunk.
    ///
    /// Call before pushing attribute filters or reading features.
    ///
    /// # Errors
    ///
    /// If features have already been read from the stream, or reopening/reading fails.
    pub fn extent(&self, batch: usize) -> Result<Option<(f64, f64, f64, f64)>> {
        if self.started || !self.buffer.is_empty() || self.done {
            return Err(Error::InvalidArgument("cannot compute extent of a partially read stream".into()));
        }
        match self.source.stored_extent()? {
            StoredExtent::Bounds(e) => return Ok(Some(e)),
            StoredExtent::Empty => return Ok(None),
            StoredExtent::Unknown => {}
        }
        if let Some(features) = self.source.unread() {
            return Ok(crate::vector::extent_of(
                features.iter().filter_map(|f| f.geometry.as_ref()?.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)),
            ));
        }
        let mut first =
            self.reopen().ok_or_else(|| Error::Unsupported("the vector stream cannot be reopened to compute its extent".into()))??;
        first.narrow(&[])?;
        let mut extent = None;
        while let Some(c) = first.read_chunk(batch.max(1))? {
            let boxes = c.features.iter().filter_map(|f| f.geometry.as_ref()?.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y));
            extent = crate::vector::extent_of(extent.into_iter().chain(boxes));
        }
        Ok(extent)
    }

    /// The layer, without its features: its name, fields, geometry type and CRS.
    pub fn layer(&self) -> &Layer {
        &self.layer
    }

    /// Keeps only the fields `columns` names, in the layer's order: the field of that name
    /// (matched without case), or the members of a struct column of that name, which the
    /// GeoParquet and Arrow readers flatten into `name.member` fields. Called before reading.
    /// `batch` is the most features read at a time from the source, as [`open_layers`] takes it.
    ///
    /// # Errors
    ///
    /// If a name matches no field.
    pub fn select_fields(mut self, columns: &[String], batch: usize) -> Result<Self> {
        #[cfg(feature = "parquet")]
        if self.batched {
            return Err(Error::InvalidArgument("cannot select fields after reading record batches or taking the lists".into()));
        }
        let keep = self.field_indices(columns)?;
        if self.narrow(&keep)? {
            return Ok(self);
        }
        let fields = self.layer.schema.fields();
        let mut layer = self.layer.clone();
        layer.schema = crate::vector::Schema::new();
        for &i in &keep {
            layer.schema.add_field(fields[i].clone());
        }
        let chunk_bytes = self.chunk_bytes;
        let driver = self.driver;
        let (list_types, int64_fields) = (self.list_types.clone(), self.int64_fields.clone());
        let mut reader = FeatureReader::new(layer, Box::new(SelectedFields { inner: self, keep, batch }));
        reader.chunk_bytes = chunk_bytes;
        reader.driver = driver;
        (reader.list_types, reader.int64_fields) = (list_types, int64_fields);
        Ok(reader)
    }

    /// The indices of the fields `columns` names (see [`Self::select_fields`]).
    fn field_indices(&self, columns: &[String]) -> Result<Vec<usize>> {
        field_indices(&self.layer.schema, columns)
    }

    /// Reads features without their geometry from now on, when the source can leave it unread (a
    /// GeoParquet file) and no feature is read yet; `false` otherwise, and the features keep their
    /// geometries. A bounding-box filter still tests the geometries.
    ///
    /// # Errors
    ///
    /// If the source cannot be read.
    pub fn skip_geometry(&mut self) -> Result<bool> {
        if self.started || !self.buffer.is_empty() || self.done {
            return Ok(false);
        }
        self.source.skip_geometry()
    }

    /// Keeps only the fields `keep` when the source reads only those from now on (see
    /// [`FeatureSource::select_columns`]) and no feature is read yet; `false` otherwise.
    pub(crate) fn narrow(&mut self, keep: &[usize]) -> Result<bool> {
        if self.started || !self.buffer.is_empty() || self.done || !self.source.select_columns(keep)? {
            return Ok(false);
        }
        let fields = std::mem::replace(&mut self.layer.schema, crate::vector::Schema::new());
        for &i in keep {
            self.layer.schema.add_field(fields.fields()[i].clone());
        }
        Ok(true)
    }

    fn fill(&mut self, n: usize) -> Result<()> {
        while !self.done && self.buffer.len() < n && self.buffered < self.chunk_bytes {
            self.started = true;
            match self.source.next_batch()? {
                Some(batch) => {
                    let beside = self.source.stored_bytes();
                    let sizes = crate::par::map_range(batch.len(), |i| feature_size(&batch[i]).saturating_add(beside));
                    self.buffered += sizes.iter().sum::<usize>();
                    if self.buffer.len() + batch.len() >= n || self.buffered >= self.chunk_bytes {
                        // The last batch of this chunk: no room for others, which doubling would leave.
                        self.buffer.reserve_exact(batch.len());
                    }
                    self.buffer.extend(batch.into_iter().zip(sizes));
                }
                None => self.done = true,
            }
        }
        Ok(())
    }

    /// The next chunk of at most `max` features, and of about [`CHUNK_BYTES`] at most (at least
    /// one feature; conversions to GeoPackage and FlatGeobuf read smaller chunks), as a layer
    /// with this layer's fields; `None` once every feature has been read.
    pub fn read_chunk(&mut self, max: usize) -> Result<Option<Layer>> {
        let max = max.max(1);
        self.fill(max)?;
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let (mut n, mut size) = (0, 0);
        while n < max.min(self.buffer.len()) && (n == 0 || size < self.chunk_bytes) {
            size += self.buffer[n].1;
            n += 1;
        }
        self.buffered -= size;
        self.started = true;
        let mut chunk = schema_of(&self.layer);
        chunk.features = self.buffer.drain(..n).map(|(f, _)| f).collect();
        Ok(Some(chunk))
    }

    /// The next features as a record batch, when the source decodes them into Arrow columns
    /// itself (see [`FeatureSource::next_record_batch`]) and no feature is read yet.
    #[cfg(feature = "parquet")]
    pub(crate) fn next_record_batch(
        &mut self,
        enc: &crate::arrow::ArrowEncoder,
        max: usize,
    ) -> Option<Result<Option<arrow_array::RecordBatch>>> {
        if !self.buffer.is_empty() || self.done {
            return None;
        }
        let batch = self.source.next_record_batch(enc, max)?;
        self.started = true;
        self.batched = true;
        Some(batch)
    }

    /// Pushes an attribute predicate into the source before the first batch: a GeoParquet file
    /// reads only the rows it may match, a GeoPackage decodes the geometries of matching rows
    /// only. Other sources ignore it.
    pub(crate) fn filter_attributes(&mut self, expression: &crate::ops::sql::Expression) -> Result<()> {
        self.source.filter_attributes(expression)
    }

    /// Reads the lists of reals of a GeoParquet file (embeddings, say) as the Arrow arrays it holds, and
    /// not as the JSON text a feature holds them in: the features read from now on have null there.
    /// Called before reading, once the fields are selected. The fields `except` names are left as text.
    ///
    /// `None`, changing nothing, when there are no such fields, for another source, or after a feature
    /// or the lists were taken.
    #[cfg(feature = "parquet")]
    #[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
    pub fn take_real_lists(&mut self, except: &[String]) -> Option<RealLists> {
        if self.started || self.batched || !self.buffer.is_empty() || self.done {
            return None;
        }
        let fields = self.layer.schema.fields();
        let (lists, others): (Vec<usize>, Vec<usize>) = (0..fields.len()).partition(|&i| {
            self.source.column_type(i).is_some_and(holds_reals) && !except.iter().any(|e| e.eq_ignore_ascii_case(&fields[i].name))
        });
        if lists.is_empty() {
            return None;
        }
        let kept: Vec<(usize, String)> = lists.iter().map(|&i| (i, fields[i].name.clone())).collect();
        let stored = self.source.store_columns(&others, &kept, None, &ParquetOptions::default())?;
        self.batched = true;
        Some(RealLists { stored, fields: lists })
    }

    /// Reads the remaining features into a layer.
    pub fn read_all(mut self) -> Result<Layer> {
        let mut layer = schema_of(&self.layer);
        while let Some(chunk) = self.read_chunk(DEFAULT_CHUNK)? {
            layer.features.extend(chunk.features);
        }
        Ok(layer)
    }
}

impl Iterator for FeatureReader {
    type Item = Result<Feature>;

    fn next(&mut self) -> Option<Result<Feature>> {
        if let Err(e) = self.fill(1) {
            self.done = true;
            self.buffer.clear();
            self.buffered = 0;
            return Some(Err(e));
        }
        let (f, size) = self.buffer.pop_front()?;
        self.buffered -= size;
        self.started = true;
        Some(Ok(f))
    }
}

/// Features held in memory, handed out in batches.
struct MemorySource {
    features: std::vec::IntoIter<Feature>,
    batch: usize,
}

impl FeatureSource for MemorySource {
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let batch: Vec<Feature> = self.features.by_ref().take(self.batch).collect();
        Ok((!batch.is_empty()).then_some(batch))
    }

    fn unread(&self) -> Option<&[Feature]> {
        Some(self.features.as_slice())
    }
}

/// The drivers whose files [`open_layers`] reads as streams.
pub fn can_read_stream(driver: VectorDriver) -> bool {
    driver.missing_feature().is_none()
        && matches!(
            driver,
            VectorDriver::GPKG
                | VectorDriver::FlatGeobuf
                | VectorDriver::Parquet
                | VectorDriver::Shapefile
                | VectorDriver::GeoJSON
                | VectorDriver::GeoJSONSeq
                | VectorDriver::CSV
                | VectorDriver::GML
                | VectorDriver::Interlis
        )
}

/// Opens the layers of a vector dataset (those `options.layers` names, or all) as streams of
/// features, read in batches of about `batch` features. Formats terrio cannot read as streams
/// are read whole. Remote files are downloaded first (except as their drivers read them in
/// place, a FlatGeobuf file's features as they arrive).
pub fn open_layers(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Vec<FeatureReader>> {
    let (readers, lists) = geojson::with_list_types(|| open_untyped_layers(path, options, batch));
    let mut readers = readers?;
    let layers: Vec<Layer> = readers.iter().map(|r| r.layer.clone()).collect();
    let typed = crate::VectorDataset::new(layers, VectorDriver::GeoJSON).with_list_types(lists);
    for r in &mut readers {
        r.list_types = typed.list_types.get(&r.layer.name).cloned().unwrap_or_default();
    }
    Ok(readers)
}

/// Warns of the open options `driver` does not read, once it opened a stream itself: a dataset read
/// whole instead is warned of by `open_vector`, for the driver it finds.
fn streamed_by<T>(driver: VectorDriver, options: &VectorOpenOptions, opened: T) -> T {
    options.warn_unsupported_for_driver(driver);
    opened
}

/// [`open_layers`] without the types of the list fields.
fn open_untyped_layers(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Vec<FeatureReader>> {
    options.oapif.validate_source(path)?;
    let batch = batch.max(1);
    // A remote FlatGeobuf is read in place, its features as they arrive; a GeoJSON, GeoJSON text
    // sequence or CSV file at a URL is read as a stream from a local copy.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    if remote_flatgeobuf(path, options) {
        return Ok(streamed_by(VectorDriver::FlatGeobuf, options, vec![open_remote_flatgeobuf(path, options, batch)?]));
    }
    let copy = remote_text_copy(path)?;
    if let Some(copy) = copy {
        let (copy, url) = (std::sync::Arc::new(copy), std::sync::Arc::<str>::from(path));
        return open_untyped_layers(copy.as_str(), options, batch)
            .map(|readers| readers.into_iter().map(|r| r.keeping(&copy, &url)).collect())
            .map_err(|e| crate::dataset::naming_resolved_dataset(e, path, &copy));
    }
    // `.json` files may be STAC items or collections, which the dataset reader recognizes.
    let driver = VectorDriver::for_extension(path).filter(|_| crate::formats::extension(path).as_deref() != Some("json"));
    let local = crate::vfs::Location::parse(path).is_local() && std::path::Path::new(path).is_file();
    // A remote GeoParquet file is read in place, its row groups decoded a window at a time.
    #[cfg(all(remote, feature = "parquet"))]
    if !local
        && crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector)).is_ok()
        && let Some(s) = geoparquet::open_remote(path, options.spatial_filter, batch)?
    {
        let layer = crate::dataset::fix_layer(s.layer.clone(), path, VectorDriver::Parquet);
        crate::dataset::layer_selection(&options.layers, &[layer.name.as_str()], Some(path), false)?;
        let (path_owned, bbox) = (path.to_string(), options.spatial_filter);
        let reopen: ReopenParquet = std::sync::Arc::new(move || {
            geoparquet::open_remote(&path_owned, bbox, batch)?
                .ok_or_else(|| Error::InvalidData("remote GeoParquet source is no longer available".into()))
        });
        let reader = FeatureReader::new(layer, Box::new(ParquetSource::new(s, reopen))).with_range(options);
        return Ok(streamed_by(VectorDriver::Parquet, options, vec![reader]));
    }
    // A remote GeoPackage (named so by its URL's file name, a query string aside) is read in
    // place, its pages by range requests.
    #[cfg(all(remote, feature = "sqlite"))]
    if !local
        && let location = crate::vfs::Location::parse(path)
        && let Some(remote) = location.remote()
        && VectorDriver::for_extension(&location.file_name()) == Some(VectorDriver::GPKG)
    {
        // As the download it replaces checked it: by name and by content.
        crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
        let (reader, http) = open_remote_gpkg(&remote)?;
        // Pinned, as the download rejects a file that changes while it is read.
        let open: OpenGpkgDb = std::sync::Arc::new(move || sqlite::FileDb::open_remote_with(reader.clone(), &http, None, true));
        return open_gpkg(path, options, batch, open);
    }
    // A remote shapefile read without a box streams its `.shp` and `.dbf`; with one, its `.qix`
    // comes first (see `open_vector`).
    #[cfg(remote)]
    if !local && options.spatial_filter.is_none() && crate::drivers::vector::shapefile_remote::is_remote_shapefile(path) {
        // As `open_vector` checks the read it replaces.
        let _scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
        crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
        match open_remote_shapefile(path, options, batch) {
            Ok(Some(reader)) => return Ok(streamed_by(VectorDriver::Shapefile, options, vec![reader])),
            Ok(None) => {}
            // A shapefile the native reader refuses is read by `open_vector`, which may hand it to
            // GDAL, as before.
            #[cfg(feature = "gdal")]
            Err(_) => {}
            #[cfg(not(feature = "gdal"))]
            Err(e) => return Err(e),
        }
    }
    #[cfg(all(feature = "osm", not(target_family = "wasm")))]
    if local && let Some(reader) = open_osm_relations(path, options, batch)? {
        return Ok(streamed_by(VectorDriver::OSM, options, vec![reader]));
    }
    let Some(driver) = driver.filter(|d| local && can_read_stream(*d)) else {
        return open_layers_whole(path, options, batch);
    };
    // Read by the driver its extension names, as `open_vector` would read it: judged as that open
    // judges a dataset, by its name and its first bytes.
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    #[cfg(feature = "sqlite")]
    if driver == VectorDriver::GPKG {
        let path_owned = path.to_string();
        let open: OpenGpkgDb = std::sync::Arc::new(move || sqlite::FileDb::open(&path_owned));
        return open_gpkg(path, options, batch, open);
    }
    if driver == VectorDriver::GML {
        return open_gml(path, options, batch);
    }
    if driver == VectorDriver::Interlis {
        return open_interlis(path, options, batch);
    }
    let stem = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    if driver == VectorDriver::GeoJSON {
        let Some((layer, source)) = open_geojson(path, stem, batch)? else {
            return open_layers_whole(path, options, batch);
        };
        let source = match options.spatial_filter {
            Some(rect) => Box::new(EnvelopeSource { inner: source, rect }) as Box<dyn FeatureSource>,
            None => source,
        };
        crate::dataset::layer_selection(&options.layers, &[layer.name.as_str()], Some(path), false)?;
        let layer = crate::dataset::fix_layer(layer, path, driver);
        let reader = FeatureReader::new(layer, source).with_range(options).with_driver(driver);
        return Ok(streamed_by(driver, options, vec![reader]));
    }
    let mut has_geometry_field = true;
    let (layer, source): (Layer, Box<dyn FeatureSource>) = match driver {
        VectorDriver::GeoJSONSeq => open_geojson_seq(path, stem, batch)?,
        VectorDriver::CSV => {
            let s = csv::CsvStream::open(path, &options.csv)?;
            has_geometry_field = s.has_geometry_field();
            (s.layer.clone(), Box::new(CsvSource { s, path: path.to_string(), options: options.csv.clone(), batch }))
        }
        VectorDriver::Shapefile => open_shapefile(path, options, batch)?,
        #[cfg(feature = "flatgeobuf")]
        VectorDriver::FlatGeobuf => open_fgb(path, batch, options.spatial_filter)?,
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => {
            let s = geoparquet::ParquetStream::open(|| geoparquet::open_file(path), stem, None, options.spatial_filter, batch, None, None)?;
            let (path_owned, stem_owned, bbox) = (path.to_string(), stem.to_string(), options.spatial_filter);
            let reopen: ReopenParquet = std::sync::Arc::new(move || {
                geoparquet::ParquetStream::open(|| geoparquet::open_file(&path_owned), &stem_owned, None, bbox, batch, None, None)
            });
            (s.layer.clone(), Box::new(ParquetSource::new(s, reopen)))
        }
        d => return Err(Error::Unsupported(format!("the {} driver is not read as a stream", d.name()))),
    };
    // GeoJSON and CSV streams have no spatial filter of their own; a CSV without coordinates has
    // no geometry field and keeps its rows, as `open_vector` reads it.
    let source = match options.spatial_filter {
        Some(rect) if has_geometry_field && matches!(driver, VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq | VectorDriver::CSV) => {
            Box::new(EnvelopeSource { inner: source, rect }) as Box<dyn FeatureSource>
        }
        _ => source,
    };
    // Selected by the name the file gives, before a placeholder takes the file's stem, as
    // `open_vector` selects it (the stem selects a single layer either way).
    crate::dataset::layer_selection(&options.layers, &[layer.name.as_str()], Some(path), false)?;
    let layer = crate::dataset::fix_layer(layer, path, driver);
    Ok(streamed_by(driver, options, vec![FeatureReader::new(layer, source).with_range(options).with_driver(driver)]))
}

// OpenStreetMap

/// What the thread reading a PBF file sends: features, then how the read ended.
#[cfg(all(feature = "osm", not(target_family = "wasm")))]
enum OsmMessage {
    Features(Vec<Feature>),
    End(Result<bool>),
}

#[cfg(all(feature = "osm", not(target_family = "wasm")))]
enum OsmState {
    /// Not started: the thread starts with the first batch.
    Idle,
    Running(std::sync::mpsc::Receiver<OsmMessage>),
    /// The file was read whole (it is not sorted as its header says).
    Whole(std::vec::IntoIter<Feature>),
    Done,
}

/// The features of a layer of a sorted OpenStreetMap PBF file built from its relations
/// (`multilinestrings`, `multipolygons`, `other_relations`), handed out as a thread reading the
/// file produces them, a chunk of relations at a time: the layer is not held whole.
#[cfg(all(feature = "osm", not(target_family = "wasm")))]
struct OsmSource {
    path: String,
    layer: usize,
    state: OsmState,
    /// The most features a batch holds.
    batch: usize,
    /// The features of the last chunk received, not yet handed out.
    pending: std::vec::IntoIter<Feature>,
    /// Whether a feature was handed out (a file found unsorted after that is an error).
    sent: bool,
    /// Set when the source is dropped: the thread stops reading at its next block.
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(all(feature = "osm", not(target_family = "wasm")))]
impl Drop for OsmSource {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(all(feature = "osm", not(target_family = "wasm")))]
impl FeatureSource for OsmSource {
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        Some(Ok(Box::new(OsmSource {
            path: self.path.clone(),
            layer: self.layer,
            state: OsmState::Idle,
            batch: self.batch,
            pending: Vec::new().into_iter(),
            sent: false,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })))
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        use crate::drivers::vector::osm;
        loop {
            let batch: Vec<Feature> = self.pending.by_ref().take(self.batch).collect();
            if !batch.is_empty() {
                self.sent = true;
                return Ok(Some(batch));
            }
            match &mut self.state {
                OsmState::Idle => {
                    // Bounded: the thread reads on while one chunk is converted, not further.
                    let (tx, rx) = std::sync::mpsc::sync_channel(1);
                    let (path, mut wanted) = (self.path.clone(), [false; 5]);
                    wanted[self.layer] = true;
                    let cancel = self.cancel.clone();
                    // The thread reads blocks on the pool: it takes the caller's thread limit and options.
                    let settings = crate::par::CallerSettings::capture();
                    std::thread::spawn(move || {
                        let read = settings.run(|| {
                            #[cfg(test)]
                            crate::par::note_helper("TERRIO_TEST_HELPER");
                            File::open(&path).map_err(Error::from).and_then(|mut file| {
                                osm::read_sorted_pbf_until(&mut file, wanted, &cancel, &mut |_, features| {
                                    // The reader is gone: the stream was dropped.
                                    tx.send(OsmMessage::Features(features)).map_err(|_| Error::InvalidData("the stream was closed".into()))
                                })
                            })
                        });
                        let _ = tx.send(OsmMessage::End(read));
                    });
                    self.state = OsmState::Running(rx);
                }
                OsmState::Running(rx) => match rx.recv() {
                    Ok(OsmMessage::Features(features)) => self.pending = features.into_iter(),
                    Ok(OsmMessage::End(Ok(true))) => self.state = OsmState::Done,
                    // A file not sorted as its header says, found before its first relation is
                    // built, is read whole.
                    Ok(OsmMessage::End(Ok(false))) => self.state = OsmState::Whole(self.read_whole()?),
                    Ok(OsmMessage::End(Err(e))) if osm::is_unsorted(&e) && !self.sent => self.state = OsmState::Whole(self.read_whole()?),
                    Ok(OsmMessage::End(Err(e))) => {
                        self.state = OsmState::Done;
                        return Err(e);
                    }
                    Err(_) => {
                        self.state = OsmState::Done;
                        return Err(Error::InvalidData("OSM PBF: the reading thread stopped".into()));
                    }
                },
                OsmState::Whole(features) => {
                    let batch: Vec<Feature> = features.by_ref().take(self.batch).collect();
                    return Ok((!batch.is_empty()).then_some(batch));
                }
                OsmState::Done => return Ok(None),
            }
        }
    }
}

#[cfg(all(feature = "osm", not(target_family = "wasm")))]
impl OsmSource {
    fn read_whole(&self) -> Result<std::vec::IntoIter<Feature>> {
        let layers =
            crate::drivers::vector::osm::read(&self.path, &[crate::drivers::vector::osm::layer_schemas()[self.layer].name.clone()])?;
        Ok(layers.into_iter().nth(self.layer).map(|l| l.features).unwrap_or_default().into_iter())
    }
}

/// The reader of the one layer `options` selects of a local OpenStreetMap PBF file sorted by type
/// then id, when it is built from relations; `None` for other files and layers, which are read
/// whole (the layers of nodes and ways emit features before the file is known to be sorted).
#[cfg(all(feature = "osm", not(target_family = "wasm")))]
fn open_osm_relations(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Option<FeatureReader>> {
    use crate::drivers::vector::osm;
    if !path.to_ascii_lowercase().ends_with(".osm.pbf") || options.layers.len() != 1 {
        return Ok(None);
    }
    // As `open_vector` judges the file, before it is read.
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    if !File::open(path).is_ok_and(|mut f| osm::is_sorted_pbf(&mut f)) {
        return Ok(None);
    }
    let schemas = osm::layer_schemas();
    let names: Vec<&str> = schemas.iter().map(|l| l.name.as_str()).collect();
    let selected = crate::dataset::layer_selection(&options.layers, &names, None, false)?;
    let Some(layer) = selected.iter().position(|&s| s) else { return Ok(None) };
    if layer < 2 {
        return Ok(None);
    }
    let source = OsmSource {
        path: path.to_string(),
        layer,
        state: OsmState::Idle,
        batch,
        pending: Vec::new().into_iter(),
        sent: false,
        cancel: std::sync::Arc::default(),
    };
    let schema = crate::dataset::fix_layer(schemas[layer].clone(), path, VectorDriver::OSM);
    Ok(Some(FeatureReader::new(schema, Box::new(source)).with_range(options)))
}

// GML

/// The features of a layer of a GML document, read a feature at a time.
struct GmlSource {
    features: gml::GmlFeatures,
    batch: usize,
    bytes: usize,
}

impl FeatureSource for GmlSource {
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let features = self.features.next_features(self.batch, self.bytes as u64)?;
        Ok((!features.is_empty()).then_some(features))
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.bytes = bytes;
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (batch, bytes) = (self.batch, self.bytes);
        Some(self.features.reopen().map(|features| Box::new(GmlSource { features, batch, bytes }) as Box<dyn FeatureSource>))
    }
}

/// Opens the layers of a local GML file, one per feature type, as streams: each reads the
/// document again for its features. Documents the stream does not take are read whole (see
/// [`gml::open_stream`]).
fn open_gml(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Vec<FeatureReader>> {
    let Some(streams) = crate::dataset::gml_streams(path, options)? else { return open_layers_whole(path, options, batch) };
    options.warn_unsupported_for_driver(VectorDriver::GML);
    Ok(streams
        .into_iter()
        .map(|stream| {
            let layer = crate::dataset::fix_layer(stream.layer, path, VectorDriver::GML);
            let source: Box<dyn FeatureSource> = Box::new(GmlSource { features: stream.features, batch, bytes: source_bytes(CHUNK_BYTES) });
            // Filtered before the range, as `open_vector` reads a local GML file.
            let source = match options.spatial_filter {
                Some(rect) => Box::new(EnvelopeSource { inner: source, rect }),
                None => source,
            };
            let mut reader = FeatureReader::new(layer, source).with_range(options);
            reader.int64_fields = stream.wide_fields.into_iter().collect();
            reader
        })
        .collect())
}

// INTERLIS

/// The features of a layer of an XTF file, read back from the temporary file of its class.
struct InterlisSource {
    features: interlis::Features,
    batch: usize,
    bytes: usize,
}

impl FeatureSource for InterlisSource {
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let features = self.features.next_features(self.batch, self.bytes)?;
        Ok((!features.is_empty()).then_some(features))
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.bytes = bytes;
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (features, batch, bytes) = (self.features.reopen(), self.batch, self.bytes);
        Some(Ok(Box::new(InterlisSource { features, batch, bytes })))
    }
}

/// Whether the file starts as an XTF. One that does not (a sonar raster named `.xtf`) is left to the
/// whole reading, with its GDAL fallback.
fn starts_as_transfer(path: &str) -> bool {
    let mut head = Vec::new();
    File::open(path).is_ok_and(|f| f.take(1 << 16).read_to_end(&mut head).is_ok()) && interlis::looks_like(&head)
}

/// Opens the layers of a local XTF file as streams: the file is read once, and each class is served
/// from a temporary file. Non-resource refusals fall back to GDAL when the `gdal` feature is
/// enabled; resource refusals remain terminal.
fn open_interlis(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Vec<FeatureReader>> {
    if !starts_as_transfer(path) {
        return open_layers_whole(path, options, batch);
    }
    let result = interlis::open_stream(path).and_then(|streams| {
        let names: Vec<&str> = streams.iter().map(|s| s.layer.name.as_str()).collect();
        let selected = crate::dataset::layer_selection(&options.layers, &names, Some(path), false)?;
        options.warn_unsupported_for_driver(VectorDriver::Interlis);
        Ok(streams
            .into_iter()
            .zip(selected)
            .filter(|(_, keep)| *keep)
            .map(|(stream, _)| {
                let layer = crate::dataset::fix_layer(stream.layer, path, VectorDriver::Interlis);
                let source = InterlisSource { features: stream.features, batch, bytes: source_bytes(CHUNK_BYTES) };
                FeatureReader::new(layer, Box::new(source)).with_range(options)
            })
            .collect())
    });
    #[cfg(feature = "gdal")]
    let result = crate::dataset::gdal_fallback(path, result, |p| {
        let ds = crate::gdal_backend::open_vector(p, options)?;
        Ok(ds.into_resolved_layers().into_iter().map(|l| FeatureReader::whole(l, batch)).collect())
    });
    result
}

// GeoJSON

/// The features of a GeoJSON document: a FeatureCollection read feature by feature.
struct GeoJsonSource<R: Read> {
    collection: json::Collection<R>,
    decoder: std::sync::Arc<geojson::FeatureDecoder>,
    n: u64,
    batch: usize,
    reopen: Option<ReopenSource>,
}

impl<R: Read + Send> FeatureSource for GeoJsonSource<R> {
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        Some((self.reopen.as_ref()?)())
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let mut raw = Vec::new();
        let mut buf = Vec::new();
        while raw.len() < self.batch && self.collection.next_feature(&mut buf)? {
            raw.push(std::mem::take(&mut buf));
        }
        if raw.is_empty() {
            return Ok(None);
        }
        let features = self.decoder.features_raw(self.n, &raw)?;
        self.n += raw.len() as u64;
        Ok(Some(features))
    }
}

/// Infers the fields of a batch of features in parallel, then merges them in order.
fn observe_batch(scan: &mut geojson::SchemaScan, raw: &mut Vec<Vec<u8>>, sequence: bool) -> Result<()> {
    let observe: fn(&mut geojson::SchemaScan, &[u8]) -> Result<()> =
        if sequence { geojson::SchemaScan::observe_seq_raw } else { geojson::SchemaScan::observe_raw };
    if raw.is_empty() {
        return Ok(());
    }
    // The first feature decides whether the features are STAC items.
    let mut start = 0;
    if !scan.started() {
        observe(scan, &raw[0])?;
        start = 1;
    }
    let base = scan.empty_like();
    // Read once: on a worker, `threads()` may differ from the caller's.
    let threads = crate::par::threads().max(1);
    let parts = crate::par::map_range(threads, |t| -> Result<geojson::SchemaScan> {
        let n = raw.len() - start;
        let (a, b) = (start + n * t / threads, start + n * (t + 1) / threads);
        let mut s = base.clone();
        for r in &raw[a..b] {
            observe(&mut s, r)?;
        }
        Ok(s)
    });
    for p in parts {
        scan.merge(p?);
    }
    raw.clear();
    Ok(())
}

/// Scans a GeoJSON FeatureCollection, in one pass over its features, for the layer they make (its
/// fields, geometry type and CRS) and the scan that found them, with the reader of its features.
/// `open` gives the document from its start, as often as needed. `None` when the document is not a
/// FeatureCollection that has a `features` array, or is one that [`geojson::parse`] reads
/// otherwise than feature by feature: one with a member of `features` that is not a feature, an
/// integer past the 64-bit range (which it refuses), a second `features` member (it keeps the
/// last) or text after the document (which it refuses).
fn scan_geojson<R: Read>(
    open: impl Fn() -> Result<R>,
    stem: &str,
    batch: usize,
) -> Result<Option<(Layer, geojson::SchemaScan, GeoJsonSource<R>)>> {
    let mut c = json::Collection::new(open()?)?;
    let mut scan = geojson::SchemaScan::default();
    let mut raw = Vec::new();
    let mut buf = Vec::new();
    while c.next_feature(&mut buf)? {
        if buf.first() != Some(&b'{') || wide_integer(&buf) {
            return Ok(None);
        }
        raw.push(std::mem::take(&mut buf));
        if raw.len() >= 16384 {
            observe_batch(&mut scan, &mut raw, false)?;
        }
    }
    observe_batch(&mut scan, &mut raw, false)?;
    if !c.has_features
        || c.repeated
        || scan.non_feature
        || c.members.get("type").and_then(|t| t.as_str()) != Some("FeatureCollection")
        || c.members.values().any(|v| geojson::check_integers(v).is_err())
        || !c.at_end()?
    {
        return Ok(None);
    }
    let name = c.members.get("name").and_then(|n| n.as_str()).unwrap_or(stem).to_string();
    let crs = geojson::read_crs_member(c.members.get("crs"), "GeoJSON")?;
    let layer = scan.geojson_layer(&name, crs);
    let decoder = std::sync::Arc::new(geojson::FeatureDecoder::new(&layer, &scan));
    let collection = json::Collection::new(open()?)?;
    Ok(Some((layer, scan, GeoJsonSource { collection, decoder, n: 0, batch, reopen: None })))
}

/// Whether a feature's text holds an integer past the 64-bit signed range, which
/// [`geojson::parse`] refuses: only a run of 19 digits can be one, so only text with one is decoded.
fn wide_integer(raw: &[u8]) -> bool {
    raw.split(|b| !b.is_ascii_digit()).any(|run| run.len() >= 19)
        && serde_json::from_slice::<serde_json::Value>(raw).is_ok_and(|v| geojson::check_integers(&v).is_err())
}

fn reopen_geojson(path: String, decoder: std::sync::Arc<geojson::FeatureDecoder>, batch: usize) -> Result<Box<dyn FeatureSource>> {
    let collection = json::Collection::new(File::open(&path)?)?;
    let path_next = path.clone();
    let dec_next = decoder.clone();
    Ok(Box::new(GeoJsonSource {
        collection,
        decoder,
        n: 0,
        batch,
        reopen: Some(std::sync::Arc::new(move || reopen_geojson(path_next.clone(), dec_next.clone(), batch))),
    }))
}

fn open_geojson(path: &str, stem: &str, batch: usize) -> Result<Option<(Layer, Box<dyn FeatureSource>)>> {
    let Some((layer, scan, mut source)) = scan_geojson(|| Ok(File::open(path)?), stem, batch)? else {
        return Ok(None);
    };
    geojson::declare_lists(&layer, &scan);
    let path_owned = path.to_string();
    let decoder = source.decoder.clone();
    source.reopen = Some(std::sync::Arc::new(move || reopen_geojson(path_owned.clone(), decoder.clone(), batch)));
    Ok(Some((layer, Box::new(source))))
}

/// The layer of a GeoJSON FeatureCollection, read feature by feature as [`open_geojson`] streams
/// it, so that memory holds the layer and a batch of features, not the document's parsed tree
/// (many times its size). `open` gives the document from its start, as often as needed. `None`
/// when [`scan_geojson`] gives none, or when the document is no longer `unchanged` once read: the
/// caller then parses the document whole.
pub(crate) fn read_geojson_collection<R: Read + Send>(
    open: impl Fn() -> Result<R>,
    stem: &str,
    unchanged: impl Fn() -> bool,
) -> Result<Option<Layer>> {
    let Some((mut layer, scan, mut source)) = scan_geojson(open, stem, 16384)? else { return Ok(None) };
    while let Some(batch) = source.next_batch()? {
        layer.features.extend(batch);
    }
    if !unchanged() {
        return Ok(None);
    }
    geojson::declare_read(&layer, &scan);
    Ok(Some(layer))
}

/// The features of a GeoJSON text sequence, a line each.
struct SeqSource {
    path: String,
    r: BufReader<File>,
    decoder: std::sync::Arc<geojson::FeatureDecoder>,
    n: u64,
    batch: usize,
}

/// The next non-empty record of a text sequence, without its separators.
fn next_seq_record(r: &mut BufReader<File>, line: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    loop {
        line.clear();
        if std::io::BufRead::read_until(r, b'\n', line)? == 0 {
            return Ok(None);
        }
        let rec = geojson::seq_record(line);
        if !rec.is_empty() {
            return Ok(Some(rec.to_vec()));
        }
    }
}

impl FeatureSource for SeqSource {
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (path, decoder, batch) = (self.path.clone(), self.decoder.clone(), self.batch);
        Some(
            File::open(&path).map_err(Error::from).map(|f| {
                Box::new(SeqSource { path, r: BufReader::with_capacity(1 << 20, f), decoder, n: 0, batch }) as Box<dyn FeatureSource>
            }),
        )
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let mut raw = Vec::new();
        let mut line = Vec::new();
        while raw.len() < self.batch {
            match next_seq_record(&mut self.r, &mut line)? {
                Some(rec) => raw.push(rec),
                None => break,
            }
        }
        if raw.is_empty() {
            return Ok(None);
        }
        let features = self.decoder.features_raw(self.n, &raw)?;
        self.n += raw.len() as u64;
        Ok(Some(features))
    }
}

fn open_geojson_seq(path: &str, stem: &str, batch: usize) -> Result<(Layer, Box<dyn FeatureSource>)> {
    let mut r = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut scan = geojson::SchemaScan::default();
    let mut raw = Vec::new();
    let mut line = Vec::new();
    while let Some(rec) = next_seq_record(&mut r, &mut line)? {
        raw.push(rec);
        if raw.len() >= 16384 {
            observe_batch(&mut scan, &mut raw, true)?;
        }
    }
    observe_batch(&mut scan, &mut raw, true)?;
    let layer = scan.layer(stem, None);
    geojson::declare_lists(&layer, &scan);
    let decoder = std::sync::Arc::new(geojson::FeatureDecoder::new(&layer, &scan));
    let r = BufReader::with_capacity(1 << 20, File::open(path)?);
    Ok((layer, Box::new(SeqSource { path: path.to_string(), r, decoder, n: 0, batch })))
}

// CSV

struct CsvSource {
    s: csv::CsvStream,
    path: String,
    options: crate::CsvOptions,
    batch: usize,
}

impl FeatureSource for CsvSource {
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        let (path, options, batch) = (self.path.clone(), self.options.clone(), self.batch);
        Some(csv::CsvStream::open(&path, &options).map(|s| Box::new(CsvSource { s, path, options, batch }) as Box<dyn FeatureSource>))
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        self.s.next_rows(self.batch)
    }
}

// Shapefile

/// A shapefile's `.shp` or `.dbf`: a local file, or a file at a URL read as it arrives (seeking
/// forward only, see [`crate::drivers::vector::shapefile_remote::Streamed`]): a streamed `.dbf`
/// is read by ascending record, as a scan finds them, and a seek back fails rather than misreads.
type ShpFile = Box<dyn ReadSeek>;
trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

struct ShpSource {
    shp: BufReader<ShpFile>,
    dbf: Option<(BufReader<ShpFile>, shapefile::DbfLayout, usize)>,
    fields: usize,
    fid: u64,
    shp_done: bool,
    batch_bytes: usize,
    organize: shapefile::OrganizePolygons,
    extent: StoredExtent,
    reopen: Option<ReopenSource>,
}

impl ShpSource {
    /// The next shape record's bytes: `None` at the end of the file.
    fn next_shape(&mut self) -> Result<Option<Vec<u8>>> {
        if self.shp_done {
            return Ok(None);
        }
        let mut head = [0u8; 8];
        if read_full(&mut self.shp, &mut head)? < 8 {
            self.shp_done = true;
            return Ok(None);
        }
        let words = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        // Read as it comes rather than allocated from the (untrusted) length.
        let mut rec = Vec::new();
        (&mut self.shp).take(2 * u64::from(words)).read_to_end(&mut rec)?;
        Ok(Some(rec))
    }

    /// Up to `n` attribute records' bytes, one after another: how many were read.
    fn next_records(&mut self, n: usize, out: &mut Vec<u8>) -> Result<usize> {
        let Some((r, layout, remaining)) = &mut self.dbf else { return Ok(0) };
        let n = n.min(*remaining);
        let len = layout.record_len;
        out.resize(n * len, 0);
        let got = read_full(r, out)? / len.max(1);
        out.truncate(got * len);
        // A file cut short ends the records.
        *remaining = if got < n { 0 } else { *remaining - got };
        Ok(got)
    }
}

/// Reads as many bytes as the buffer holds or the stream has: the number read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(n)
}

impl FeatureSource for ShpSource {
    fn stored_extent(&self) -> Result<StoredExtent> {
        Ok(if self.fid == 0 { self.extent } else { StoredExtent::Unknown })
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        Some((self.reopen.as_ref()?)())
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.batch_bytes = bytes;
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        const BATCH: usize = 8192;
        // The bytes are read in turn, then decoded in parallel; large shapes or records end a
        // batch sooner, the records read as many as the shapes.
        let record_len = self.dbf.as_ref().map_or(0, |(_, l, _)| l.record_len);
        let limit = BATCH.min(self.batch_bytes / record_len.max(1)).max(1);
        let (mut shapes, mut bytes) = (Vec::new(), 0);
        while shapes.len() < limit
            && bytes < self.batch_bytes
            && let Some(rec) = self.next_shape()?
        {
            bytes += rec.len();
            shapes.push(rec);
        }
        let mut records = Vec::new();
        // As many records as shapes; past the shapes' end, the records left, a batch at a time.
        let n = self.next_records(if shapes.is_empty() { limit } else { shapes.len() }, &mut records)?;
        let count = shapes.len().max(n);
        if count == 0 {
            return Ok(None);
        }
        let (fields, first) = (self.fields, self.fid);
        let (layout, organize) = (self.dbf.as_ref().map(|(_, l, _)| l), self.organize);
        let out = crate::par::map_range(count, |i| {
            let record = layout.filter(|_| i < n).map(|l| (&records[i * l.record_len..(i + 1) * l.record_len], l));
            if record.is_some_and(|(bytes, _)| bytes.first() == Some(&b'*')) {
                return None;
            }
            let geometry = shapes.get(i).and_then(|rec| shapefile::decode_shape(rec, organize));
            let attributes = record.map_or_else(|| vec![crate::vector::FieldValue::Null; fields], |(bytes, l)| l.record(bytes));
            Some(Feature { fid: first + i as u64, geometry, attributes })
        });
        // Advance over physical slots, even when this entire batch was deleted. An empty live
        // batch is Some(empty), not EOF; FeatureReader::fill continues to the next batch.
        self.fid += count as u64;
        Ok(Some(out.into_iter().flatten().collect()))
    }
}

enum ShpFilteredMode {
    Empty,
    Indexed { shp: ShpFile, shp_len: u64, candidates: std::vec::IntoIter<(usize, u64)> },
    Scan { shp: BufReader<ShpFile>, shp_len: u64, pos: u64, fid: usize },
}

struct ShpFilteredSource {
    mode: ShpFilteredMode,
    dbf: Option<(ShpFile, shapefile::DbfLayout, usize)>,
    fields: usize,
    rect: (f64, f64, f64, f64),
    organize: shapefile::OrganizePolygons,
    batch: usize,
    batch_bytes: usize,
    content: Vec<u8>,
    record: Vec<u8>,
    reopen: Option<ReopenSource>,
}

impl FeatureSource for ShpFilteredSource {
    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        Some((self.reopen.as_ref()?)())
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.batch_bytes = bytes;
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let mut out = Vec::new();
        let mut bytes = 0usize;
        while out.len() < self.batch && bytes < self.batch_bytes {
            let next = match &mut self.mode {
                ShpFilteredMode::Empty => None,
                ShpFilteredMode::Indexed { shp, shp_len, candidates } => {
                    let mut found = None;
                    for (fid, shp_off) in candidates.by_ref() {
                        if let Some(geometry) = shapefile::read_indexed_shape_if_intersects(
                            shp,
                            *shp_len,
                            shp_off,
                            self.rect,
                            self.organize,
                            &mut self.content,
                        )? {
                            found = Some((fid, geometry));
                            break;
                        }
                    }
                    found
                }
                ShpFilteredMode::Scan { shp, shp_len, pos, fid } => {
                    shapefile::scan_next_shape_if_intersects(shp, *shp_len, pos, fid, self.rect, self.organize, &mut self.content)?
                }
            };
            let Some((slot, geometry)) = next else {
                break;
            };
            let Some(attributes) = shapefile::read_dbf_slot(self.dbf.as_mut(), slot, self.fields, &mut self.record)? else {
                continue;
            };
            let feature = Feature { fid: slot as u64, geometry: Some(geometry), attributes };
            bytes += feature_size(&feature);
            out.push(feature);
        }
        Ok((!out.is_empty()).then_some(out))
    }
}

fn open_shapefile(path: &str, options: &crate::VectorOpenOptions, batch: usize) -> Result<(Layer, Box<dyn FeatureSource>)> {
    options.shapefile.encoding()?;
    let base = std::path::Path::new(path);
    let sidecar = |ext: &str| shapefile::sidecar(base, ext);
    let name = base.file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let mut shp_file = File::open(path)?;
    let shp_len = shp_file.metadata()?.len();
    let mut head = [0u8; 100];
    let n = read_full(&mut shp_file, &mut head)?;
    let layer = shapefile::header_layer(&head[..n], name).map_err(|_| Error::InvalidData(format!("'{path}' is not a shapefile")))?;
    let prj = sidecar("prj").as_deref().and_then(shapefile::read_prj);
    let dbf = match sidecar("dbf") {
        Some(p) => {
            let f = File::open(p)?;
            let len = f.metadata()?.len();
            Some((Box::new(f) as ShpFile, len))
        }
        None => None,
    };
    let rect = options.spatial_filter.map(crate::drivers::vector::corners_extent).filter(|r| r.0 <= r.2 && r.1 <= r.3);
    let candidates = match rect {
        Some(rect) => shapefile::open_qix_candidates(base, rect, shp_len)?,
        None => None,
    };
    let files = ShpFiles {
        head,
        layer,
        prj,
        cpg: shapefile::read_cpg(base),
        shp: Box::new(shp_file),
        shp_len,
        dbf,
        candidates,
        reopen: Some({
            let (path, options) = (path.to_string(), options.clone());
            std::sync::Arc::new(move || open_shapefile(&path, &options, batch).map(|(_, s)| s))
        }),
    };
    shapefile_source(files, options, batch)
}

/// A shapefile's files, opened, its `.shp` past its header: what [`shapefile_source`] reads.
struct ShpFiles {
    /// The 100-byte `.shp` header.
    head: [u8; 100],
    /// The layer its `.shp` header gives.
    layer: Layer,
    prj: Option<String>,
    cpg: Option<String>,
    shp: ShpFile,
    shp_len: u64,
    /// The `.dbf`, with its length.
    dbf: Option<(ShpFile, u64)>,
    /// The records its `.qix` finds in the box read, when it has one.
    candidates: Option<Vec<(usize, u64)>>,
    reopen: Option<ReopenSource>,
}

/// The stream of the features of a shapefile whose files are open, those in the box of `options`
/// when it has one.
fn shapefile_source(files: ShpFiles, options: &crate::VectorOpenOptions, batch: usize) -> Result<(Layer, Box<dyn FeatureSource>)> {
    let ShpFiles { head, mut layer, prj, cpg, shp, shp_len, dbf, candidates, reopen } = files;
    if prj.is_some() {
        crate::crs::prefetch();
    }
    shapefile::apply_prj(&mut layer, prj.as_deref());

    if let Some(bbox) = options.spatial_filter {
        let rect = crate::drivers::vector::corners_extent(bbox);
        let dbf = dbf.map(|(f, len)| shapefile::dbf_random(f, len, cpg.as_deref(), options.shapefile.encoding.as_deref())).transpose()?;
        if let Some((_, l, _)) = &dbf {
            shapefile::declare_encoding(&layer.name, l.encoding);
            for f in &l.fields {
                layer.add_field(f.clone());
            }
        }
        let fields = layer.schema.len();
        let mode = if rect.0 > rect.2 || rect.1 > rect.3 {
            ShpFilteredMode::Empty
        } else if let Some(candidates) = candidates {
            ShpFilteredMode::Indexed { shp, shp_len, candidates: candidates.into_iter() }
        } else {
            ShpFilteredMode::Scan { shp: BufReader::with_capacity(1 << 20, shp), shp_len, pos: 100, fid: 0 }
        };
        return Ok((
            layer,
            Box::new(ShpFilteredSource {
                mode,
                dbf,
                fields,
                rect,
                organize: options.shapefile.method(),
                batch,
                batch_bytes: source_bytes(CHUNK_BYTES),
                content: Vec::new(),
                record: Vec::new(),
                reopen,
            }),
        ));
    }

    let shp = BufReader::with_capacity(1 << 20, shp);
    let dbf = match dbf {
        Some((f, _)) => {
            let mut r = BufReader::with_capacity(1 << 20, f);
            let mut start = [0u8; 32];
            let n = read_full(&mut r, &mut start)?;
            let len = shapefile::dbf_header_len(&start[..n])?;
            let mut header = start[..n].to_vec();
            header.resize(len.max(n), 0);
            let k = read_full(&mut r, &mut header[n..])?;
            header.truncate(n + k);
            let layout = shapefile::dbf_layout(&header, cpg.as_deref(), options.shapefile.encoding.as_deref())?;
            // Records start at the header length (past any padding); a streamed `.dbf` seeks
            // forward only.
            r.seek_relative(layout.header_len as i64 - (n + k) as i64)?;
            shapefile::declare_encoding(&layer.name, layout.encoding);
            for f in &layout.fields {
                layer.add_field(f.clone());
            }
            let count = layout.count;
            Some((r, layout, count))
        }
        None => None,
    };
    let shape_type = i32::from_le_bytes([head[32], head[33], head[34], head[35]]);
    let dbf_count = dbf.as_ref().map(|(_, _, c)| *c);
    let extent = if shp_len <= 100 || shape_type == 0 || dbf_count == Some(0) {
        StoredExtent::Empty
    } else if dbf.is_some() {
        // Shapefile headers can include geometries whose DBF records are marked deleted ('*').
        StoredExtent::Unknown
    } else {
        let b = |i: usize| f64::from_le_bytes(head[36 + 8 * i..44 + 8 * i].try_into().expect("8 bytes of a 100-byte header"));
        let (x0, y0, x1, y1) = (b(0), b(1), b(2), b(3));
        if [x0, y0, x1, y1].iter().all(|v| v.is_finite()) && x0 <= x1 && y0 <= y1 && (x0, y0, x1, y1) != (0.0, 0.0, 0.0, 0.0) {
            StoredExtent::Bounds((x0, y0, x1, y1))
        } else {
            StoredExtent::Unknown
        }
    };
    let fields = layer.schema.len();
    Ok((
        layer,
        Box::new(ShpSource {
            shp,
            dbf,
            fields,
            fid: 0,
            shp_done: false,
            batch_bytes: source_bytes(CHUNK_BYTES),
            organize: options.shapefile.method(),
            extent,
            reopen,
        }),
    ))
}

/// The stream of the features of the shapefile at `path`, when it is a URL of one: its `.shp` and
/// `.dbf` read from their start as they arrive (see
/// [`crate::drivers::vector::shapefile_remote::streamed`]). `None` for another path, and for a
/// shapefile without an `.shx` and `.dbf`, which is downloaded.
#[cfg(remote)]
pub(crate) fn open_remote_shapefile(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Option<FeatureReader>> {
    if !crate::drivers::vector::shapefile_remote::is_remote_shapefile(path) {
        return Ok(None);
    }
    options.shapefile.encoding()?;
    let opened = remote_shapefile(path, options, batch).map_err(|e| crate::dataset::naming_remote_dataset(e, path))?;
    Ok(opened.map(|reader| reader.naming(path)))
}

#[cfg(remote)]
fn remote_shapefile(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Option<FeatureReader>> {
    let Some(remote) = crate::drivers::vector::shapefile_remote::streamed(path)? else { return Ok(None) };
    let layer = shapefile::header_layer(&remote.head, &remote.name)?;
    let prj = remote.prj.and_then(|bytes| shapefile::decode_prj(bytes, &format!("{}.prj", remote.name)));
    let (path_owned, opts_owned) = (path.to_string(), options.clone());
    let files = ShpFiles {
        head: remote.head,
        layer,
        prj,
        cpg: remote.cpg,
        shp: Box::new(remote.shp),
        shp_len: remote.shp_len,
        dbf: Some((Box::new(remote.dbf), remote.dbf_len)),
        candidates: None,
        reopen: Some(std::sync::Arc::new(move || {
            remote_shapefile(&path_owned, &opts_owned, batch)?
                .map(|r| r.source)
                .ok_or_else(|| Error::InvalidData("remote shapefile source is no longer available".into()))
        })),
    };
    let (layer, source) = shapefile_source(files, options, batch.max(1))?;
    let shown = path.trim().split(['?', '#']).next().unwrap_or(path);
    crate::dataset::layer_selection(&options.layers, &[layer.name.as_str()], Some(shown), false)?;
    let layer = crate::dataset::fix_layer(layer, shown, VectorDriver::Shapefile);
    Ok(Some(FeatureReader::new(layer, source).with_range(options)))
}

// FlatGeobuf

#[cfg(feature = "flatgeobuf")]
struct FgbSource {
    path: String,
    r: BufReader<Box<dyn Read + Send>>,
    header: fgb::FgbHeader,
    fid: u64,
    batch: usize,
    batch_bytes: usize,
    bbox: Option<(f64, f64, f64, f64)>,
    /// The file's columns to read, all without it.
    keep: Option<Vec<usize>>,
    /// The record batches decoded ahead and what they are decoded from.
    #[cfg(feature = "parquet")]
    ahead: FgbAhead,
    /// Set for a remote file read in place, from `data_start`: see [`FgbSource::open_remote`].
    #[cfg(remote)]
    remote: Option<FgbRemote>,
    /// The local copy of a remote file this source reads, which lives as long as it does.
    #[cfg(remote)]
    _copy: Option<std::sync::Arc<crate::vfs::LocalPath>>,
    /// Whether a batch was asked for.
    #[cfg(remote)]
    started: bool,
}

/// The record batches a [`FgbSource`] decoded ahead, in the file's order.
#[cfg(all(feature = "flatgeobuf", feature = "parquet"))]
#[derive(Default)]
struct FgbAhead {
    batches: VecDeque<Result<arrow_array::RecordBatch>>,
    /// The decoded piece currently being sliced into `rows`-sized batches, with the next row offset.
    current: Option<(arrow_array::RecordBatch, usize)>,
    /// The bytes read beyond the last piece decoded.
    cut: Vec<u8>,
    /// Whether the last feature was read.
    ended: bool,
}

/// What a [`FgbSource`] reading a remote file in place knows of it.
#[cfg(all(remote, feature = "flatgeobuf"))]
struct FgbRemote {
    /// Where the features start in the file, past its header and spatial index.
    data_start: u64,
    /// The copy of the file made when the source was asked to start over (see
    /// [`FeatureSource::reopen`]): a stream that has not read yet reads it, so that a layer read
    /// twice downloads the file once, as it did before it was read in place.
    copy: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::vfs::LocalPath>>>,
}

#[cfg(feature = "flatgeobuf")]
impl FeatureSource for FgbSource {
    fn stored_extent(&self) -> Result<StoredExtent> {
        if self.bbox.is_some() || self.fid != 0 {
            return Ok(StoredExtent::Unknown);
        }
        if let Some([x0, y0, x1, y1]) = self.header.extent
            && [x0, y0, x1, y1].iter().all(|v| v.is_finite())
            && x0 <= x1
            && y0 <= y1
            && (x0, y0, x1, y1) != (0.0, 0.0, 0.0, 0.0)
        {
            return Ok(StoredExtent::Bounds((x0, y0, x1, y1)));
        }
        Ok(StoredExtent::Unknown)
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.batch_bytes = bytes;
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        #[cfg(remote)]
        if let Some(remote) = &self.remote {
            // From one copy of the file, downloaded without its index and shared with this source.
            let copy = match remote.copy.get() {
                Some(copy) => copy.clone(),
                None => match flatgeobuf_copy(&self.path) {
                    Ok(copy) => remote.copy.get_or_init(|| std::sync::Arc::new(copy)).clone(),
                    Err(e) => return Some(Err(e)),
                },
            };
            return Some(FgbSource::open(copy.as_str(), self.batch, self.bbox).map(|(_, mut source)| {
                source._copy = Some(copy);
                source.keep = self.keep.clone();
                Box::new(source) as Box<dyn FeatureSource>
            }));
        }
        Some(FgbSource::open(&self.path, self.batch, self.bbox).map(|(_, source)| {
            let source = Self { keep: self.keep.clone(), ..source };
            // Read from the copy of the remote file this source reads.
            #[cfg(remote)]
            let source = Self { _copy: self._copy.clone(), ..source };
            Box::new(source) as Box<dyn FeatureSource>
        }))
    }

    fn select_columns(&mut self, keep: &[usize]) -> Result<bool> {
        self.keep = Some(keep.iter().map(|&i| self.keep.as_ref().map_or(i, |kept| kept[i])).collect());
        Ok(true)
    }

    #[cfg(feature = "parquet")]
    fn next_record_batch(&mut self, enc: &crate::arrow::ArrowEncoder, max: usize) -> Option<Result<Option<arrow_array::RecordBatch>>> {
        // Under a bbox, the envelopes of decoded geometries choose the features.
        if self.bbox.is_some() || !fgb::columns::fits(enc, &self.header, self.keep.as_deref()) {
            return None;
        }
        let rows = self.batch.min(max).max(1);
        if let Some((batch, offset)) = &mut self.ahead.current {
            let take = rows.min(batch.num_rows() - *offset);
            let slice = batch.slice(*offset, take);
            *offset += take;
            if *offset == batch.num_rows() {
                self.ahead.current = None;
            }
            return Some(Ok(Some(slice)));
        }
        if self.ahead.batches.is_empty() && !self.ahead.ended {
            self.decode_ahead(enc, rows);
        }
        let batch = match self.ahead.batches.pop_front() {
            Some(Ok(batch)) if batch.num_rows() > rows => {
                let slice = batch.slice(0, rows);
                self.ahead.current = Some((batch, rows));
                Ok(Some(slice))
            }
            Some(Ok(batch)) => Ok(Some(batch)),
            Some(Err(e)) => {
                self.ahead = FgbAhead { ended: true, ..Default::default() };
                Err(e)
            }
            None => Ok(None),
        };
        Some(batch)
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        self.start()?;
        let (mut raw, mut bytes) = (Vec::new(), 0);
        while raw.len() < self.batch && bytes < self.batch_bytes {
            let mut len = [0u8; 4];
            let got = read_full(&mut self.r, &mut len)?;
            if got == 0 {
                fgb::check_count(self.fid + raw.len() as u64, self.header.features_count)?;
                break;
            }
            if got != 4 {
                return Err(Error::InvalidData("FlatGeobuf: truncated feature size".into()));
            }
            let n = u32::from_le_bytes(len) as usize;
            // Read as it comes rather than allocated from the (untrusted) length.
            let mut buf = len.to_vec();
            (&mut self.r).take(n as u64).read_to_end(&mut buf)?;
            if buf.len() < 4 + n {
                return Err(Error::InvalidData("FlatGeobuf: truncated feature".into()));
            }
            bytes += buf.len();
            raw.push(buf);
        }
        if raw.is_empty() {
            return Ok(None);
        }
        let (h, first) = (&self.header, self.fid);
        let features: Result<Vec<Feature>> =
            crate::par::map_range(raw.len(), |i| fgb::decode_feature(&raw[i], h, first + i as u64)).into_iter().collect();
        self.fid += raw.len() as u64;
        let mut features = features?;
        if let Some(rect) = self.bbox {
            features.retain(|feature| fgb::intersects(feature, rect));
        }
        if let Some(keep) = &self.keep {
            keep_fields(&mut features, keep);
        }
        Ok(Some(features))
    }
}

#[cfg(feature = "flatgeobuf")]
fn open_fgb(path: &str, batch: usize, bbox: Option<(f64, f64, f64, f64)>) -> Result<(Layer, Box<dyn FeatureSource>)> {
    let (layer, source) = FgbSource::open(path, batch, bbox.map(crate::drivers::vector::corners_extent))?;
    Ok((layer, Box::new(source)))
}

#[cfg(feature = "flatgeobuf")]
impl FgbSource {
    /// Turns a remote file read in place to the copy of it made since it was opened, if any,
    /// before the first batch is read.
    fn start(&mut self) -> Result<()> {
        #[cfg(remote)]
        if !std::mem::replace(&mut self.started, true)
            && let Some(remote) = &self.remote
            && let Some(copy) = remote.copy.get()
        {
            let mut file = File::open(copy.as_str())?;
            file.seek(SeekFrom::Start(remote.data_start))?;
            (self.r, self._copy) = (BufReader::with_capacity(1 << 20, Box::new(file) as Box<dyn Read + Send>), Some(copy.clone()));
        }
        Ok(())
    }

    /// Decodes the next record batches of `enc`, one per piece and up to one piece per thread
    /// (capped at `MAX_PIECES`), of about half of `batch_bytes` in the file each. An error follows
    /// the batches read before it.
    #[cfg(feature = "parquet")]
    fn decode_ahead(&mut self, enc: &crate::arrow::ArrowEncoder, rows: usize) {
        /// The most pieces of the file held at once, on hosts of many cores.
        const MAX_PIECES: usize = 8;
        let mut pieces: Vec<(Vec<u8>, Vec<usize>, u64)> = Vec::new();
        let mut failed = None;
        while pieces.len() < crate::par::threads().clamp(1, MAX_PIECES) && !self.ahead.ended {
            match self.read_piece(rows) {
                Ok((data, starts, error)) => {
                    if !starts.is_empty() {
                        let first = self.fid;
                        self.fid += starts.len() as u64;
                        pieces.push((data, starts, first));
                    }
                    self.ahead.ended |= error.is_some();
                    failed = error;
                }
                Err(e) => (failed, self.ahead.ended) = (Some(e), true),
            }
        }
        if self.ahead.ended
            && failed.is_none()
            && let Err(e) = fgb::check_count(self.fid, self.header.features_count)
        {
            failed = Some(e);
        }
        let (h, keep) = (&self.header, self.keep.as_deref());
        let decoded = crate::par::map_range_coarse(pieces.len(), |i| {
            let (data, starts, first) = &pieces[i];
            match fgb::columns::record_batch(data, starts, h, keep, *first, enc) {
                Ok(batch) => (Some(batch), None),
                Err((k, err)) => {
                    // On the cold error path, keep complete `rows`-sized batches before the
                    // failing feature so callers still receive the valid prefix in file order.
                    let good = (k / rows) * rows;
                    let prefix = (good > 0)
                        .then(|| fgb::columns::record_batch(&data[..starts[good]], &starts[..good], h, keep, *first, enc).ok())
                        .flatten();
                    (prefix, Some(err))
                }
            }
        });
        for (batch, error) in decoded {
            if let Some(batch) = batch {
                self.ahead.batches.push_back(Ok(batch));
            }
            if let Some(e) = error {
                self.ahead.batches.push_back(Err(e));
                return;
            }
        }
        if let Some(e) = failed {
            self.ahead.batches.push_back(Err(e));
        }
    }

    /// The next piece of the file, of about `rows` features but no more than about half of
    /// `batch_bytes` (and not so few that threads have little to do), and where each of its features
    /// starts: a multiple of `rows` features when it holds as many, so that the batches made of it
    /// are full. The last one when `ahead.ended` is then set, with an error if the file is cut
    /// short or an I/O error occurs after these features.
    #[cfg(feature = "parquet")]
    fn read_piece(&mut self, rows: usize) -> Result<(Vec<u8>, Vec<usize>, Option<Error>)> {
        self.start()?;
        /// The least a piece holds, in bytes, when `batch_bytes` allows as much.
        const LEAST: usize = 256 << 10;
        // Half of what a batch may take, as the pieces of every thread are held together.
        let most = self.batch_bytes.div_ceil(2).max(1);
        let mut data = std::mem::take(&mut self.ahead.cut);
        let (mut starts, mut at, mut cut_short) = (Vec::new(), 0, None);
        loop {
            // The size of the feature at `at`, once its prefix is read.
            let size = data.get(at..).and_then(|b| b.first_chunk()).map(|b| u32::from_le_bytes(*b) as usize);
            let end = size.map_or(at.checked_add(4), |n| at.checked_add(4)?.checked_add(n));
            let end = end.ok_or_else(|| Error::InvalidData("FlatGeobuf: a feature too large for this platform".into()))?;
            if size.is_some() && end <= data.len() {
                starts.push(at);
                at = end;
                continue;
            }
            // What `rows` features take, by the size of those read so far.
            let piece = at.checked_div(starts.len()).map_or(0, |size| rows.saturating_mul(size + 1)).max(LEAST).min(most);
            if self.ahead.ended || at >= piece {
                if self.ahead.ended && cut_short.is_none() && data.len() > at {
                    let what = if size.is_none() { "feature size" } else { "feature" };
                    cut_short = Some(Error::InvalidData(format!("FlatGeobuf: truncated {what}")));
                }
                break;
            }
            // Read as it comes rather than allocated from the (untrusted) size: the rest of a
            // piece, or of a feature that goes beyond it.
            let want = end.max(piece) - data.len();
            data.reserve(want.min(piece));
            match (&mut self.r).take(want as u64).read_to_end(&mut data) {
                Ok(got) if got < want => self.ahead.ended = true,
                Ok(_) => {}
                Err(e) => {
                    self.ahead.ended = true;
                    cut_short = Some(e.into());
                }
            }
        }
        if self.ahead.ended {
            data.truncate(at);
        } else {
            if starts.len() > rows {
                let full = starts.len() - starts.len() % rows;
                at = starts.get(full).copied().unwrap_or(at);
                starts.truncate(full);
            }
            self.ahead.cut = data.split_off(at);
        }
        Ok((data, starts, cut_short))
    }

    /// The features whose bounding box intersects `bbox`, as the eager reader keeps them (through
    /// the index when there is one): found while scanning, without the index.
    fn open(path: &str, batch: usize, bbox: Option<(f64, f64, f64, f64)>) -> Result<(Layer, Self)> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        // In two reads, without a buffer: the features' would be a second one beside it.
        let (header_end, layer, header) = read_fgb_header(&mut file, file_len)?;
        file.seek(SeekFrom::Start(header_end + header.index_size))?;
        let r = BufReader::with_capacity(1 << 20, Box::new(file) as Box<dyn Read + Send>);
        Ok((layer, Self::new(path, r, header, batch, bbox)))
    }

    fn new(
        path: &str,
        r: BufReader<Box<dyn Read + Send>>,
        header: fgb::FgbHeader,
        batch: usize,
        bbox: Option<(f64, f64, f64, f64)>,
    ) -> Self {
        Self {
            path: path.to_string(),
            r,
            header,
            fid: 0,
            batch,
            batch_bytes: source_bytes(CHUNK_BYTES),
            bbox,
            keep: None,
            #[cfg(feature = "parquet")]
            ahead: FgbAhead::default(),
            #[cfg(remote)]
            remote: None,
            #[cfg(remote)]
            _copy: None,
            #[cfg(remote)]
            started: false,
        }
    }

    /// The features of the remote FlatGeobuf file at `url` (see [`remote_flatgeobuf`]), read in
    /// place: its header from the first bytes, then its features, never its index, in one request
    /// that starts with the first batch, as they arrive. A thread queues the response a piece at a
    /// time, so the read stays ahead of the decoding by 2.5 MiB and no more (see
    /// [`crate::drivers::vector::shapefile_remote::Streamed`]).
    #[cfg(remote)]
    fn open_remote(url: &str, batch: usize, bbox: Option<(f64, f64, f64, f64)>) -> Result<(Layer, Self)> {
        use crate::drivers::vector::shapefile_remote::Streamed;
        // As the download this replaces: refused by name, by driver and by policy before a request,
        // then by the file's first bytes and size.
        crate::formats::check_allowed(url, Some(crate::formats::Kind::Vector))?;
        crate::formats::check_driver_allowed("FlatGeobuf", url, crate::formats::Kind::Vector)?;
        let _scope = crate::stac::AssetReadPolicy::enter_nested(url)?;
        let location = crate::vfs::Location::parse(url);
        let remote = location.remote().ok_or_else(|| Error::InvalidArgument("not a remote location".into()))?;
        let (head, len) = crate::http::head_and_len(&remote, crate::http::FIRST_READ)?;
        crate::formats::check_remote_head(&flatgeobuf_file_name(&location), &location.shown(), &head, len)?;
        let mut file = crate::http::RangeReader::open(&remote)?;
        let (header_end, layer, header) = read_fgb_header(&mut file, len)?;
        let data_start = header_end + header.index_size;
        let r = BufReader::with_capacity(1 << 20, Box::new(Streamed::lazy(file, data_start)) as Box<dyn Read + Send>);
        let mut source = Self::new(url, r, header, batch, bbox);
        source.remote = Some(FgbRemote { data_start, copy: Default::default() });
        Ok((layer, source))
    }
}

/// The header of a FlatGeobuf file of `file_len` bytes, read from its start: its length, layer and
/// parsed header, its index checked to end within the file.
#[cfg(feature = "flatgeobuf")]
fn read_fgb_header(r: &mut impl Read, file_len: u64) -> Result<(u64, Layer, fgb::FgbHeader)> {
    let mut start = [0u8; 12];
    let n = read_full(r, &mut start)?;
    let len = fgb::header_len(&start[..n])?;
    if len as u64 > file_len {
        return Err(Error::InvalidData("FlatGeobuf: truncated header".into()));
    }
    let mut buf = start.to_vec();
    buf.resize(len, 0);
    if read_full(r, &mut buf[12..])? < len - 12 {
        return Err(Error::InvalidData("FlatGeobuf: truncated header".into()));
    }
    let (layer, header) = fgb::parse_header(&buf)?;
    if (len as u64).checked_add(header.index_size).is_none_or(|end| end > file_len) {
        return Err(Error::InvalidData("FlatGeobuf: truncated index".into()));
    }
    Ok((len as u64, layer, header))
}

/// Whether [`convert`], [`open_layers`] and `open_vector` read `src` as a remote FlatGeobuf file,
/// its features as they arrive after its header (named so by its URL's file name, a query string
/// aside, or named for no driver and showing FlatGeobuf's magic number, and not a feature
/// service's request): not with a spatial filter, which the whole read answers from the file's
/// index, fetching only its nodes on the way and the features found, unless the filter contains
/// the extent in the file's header: the index selects nothing then, and the file is read with the
/// filter applied to each feature. A file without an index is read this way only with no filter;
/// with a filter it is downloaded without its index.
pub(crate) fn remote_flatgeobuf(src: &str, options: &VectorOpenOptions) -> bool {
    #[cfg(all(remote, feature = "flatgeobuf"))]
    {
        !feature_service(src)
            && crate::drivers::vector::flatgeobuf::is_remote(src)
            && options.spatial_filter.is_none_or(|bbox| crate::drivers::vector::flatgeobuf::remote_covers(src, bbox))
    }
    #[cfg(not(all(remote, feature = "flatgeobuf")))]
    {
        let _ = (src, options);
        false
    }
}

/// The stream of the features of the remote FlatGeobuf file at `path` (see [`remote_flatgeobuf`]),
/// read in place as they arrive: [`FgbSource::open_remote`], with the layers, range and filter of
/// `options`.
#[cfg(all(remote, feature = "flatgeobuf"))]
pub(crate) fn open_remote_flatgeobuf(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<FeatureReader> {
    let rect = options.spatial_filter.map(crate::drivers::vector::corners_extent);
    let (layer, source) = FgbSource::open_remote(path, batch, rect).map_err(|e| crate::dataset::naming_remote_dataset(e, path))?;
    let name = flatgeobuf_file_name(&crate::vfs::Location::parse(path));
    let shown = path.trim().split(['?', '#']).next().unwrap_or(path);
    let declared = layer.name.as_str();
    let raw_stem = std::path::Path::new(shown).file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty());
    let normalized_stem = std::path::Path::new(&name).file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty());
    if let Some(missing) = options
        .layers
        .iter()
        .find(|req| req.as_str() != declared && raw_stem != Some(req.as_str()) && normalized_stem != Some(req.as_str()))
    {
        return Err(Error::InvalidArgument(format!("no layer named {missing} (layers: {declared})")));
    }
    let layer = crate::dataset::fix_layer(layer, &name, VectorDriver::FlatGeobuf);
    Ok(FeatureReader::new(layer, Box::new(source)).with_range(options).naming(path))
}

/// A local copy of a remote FlatGeobuf file for reading its features in order: downloaded as
/// [`crate::vfs::resolve`] downloads it (its first bytes, then the rest in one request), but
/// without its spatial index, which is left as a hole of zeros in the copy. Its header still
/// declares the index, so only the scanning reader ([`open_fgb`], which skips it) may read the copy.
/// Checked as the download it replaces is: by name here, then by its first bytes in the download.
#[cfg(all(remote, feature = "flatgeobuf"))]
pub(crate) fn flatgeobuf_copy(src: &str) -> Result<crate::vfs::LocalPath> {
    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    crate::formats::check_driver_allowed("FlatGeobuf", src, crate::formats::Kind::Vector)?;
    let _scope = crate::stac::AssetReadPolicy::enter_nested(src)?;
    crate::vfs::download_without(&crate::vfs::Location::parse(src), Some("fgb"), |r| {
        let (len, _, header) = read_fgb_header(r, r.len())?;
        Ok(len..len + header.index_size)
    })
}

/// The name of the local copy [`flatgeobuf_copy`] makes of the remote file at `location`, and of the
/// layer a read in place is named after: the URL's file name, as a download names it, ending in
/// `.fgb`.
#[cfg(all(remote, feature = "flatgeobuf"))]
fn flatgeobuf_file_name(location: &crate::vfs::Location) -> String {
    let name = crate::vfs::download_file_name(&location.file_name());
    match crate::formats::extension(&name).as_deref() {
        Some("fgb") => name,
        _ => std::path::Path::new(&name).with_extension("fgb").to_string_lossy().into_owned(),
    }
}

/// The driver of a GeoJSON, GeoJSON text sequence or CSV file at a URL or in S3, named so by its
/// URL's file name (a query string aside; not `.json`, which may be STAC) and not an
/// OGC API, WFS or ArcGIS feature service request: such a file is read from a local copy.
fn remote_text_driver(path: &str) -> Option<VectorDriver> {
    #[cfg(remote)]
    {
        let location = crate::vfs::Location::parse(path);
        location.remote()?;
        let name = location.file_name();
        let driver = VectorDriver::for_extension(&name)
            .filter(|d| matches!(d, VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq | VectorDriver::CSV))
            .filter(|_| crate::formats::extension(&name).as_deref() != Some("json"))?;
        (!feature_service(path)).then_some(driver)
    }
    #[cfg(not(remote))]
    {
        let _ = path;
        None
    }
}

/// Whether `path` is an OGC API - Features, WFS or ArcGIS feature service request, which its
/// service driver reads whatever its URL's file name.
#[cfg(remote)]
pub(crate) fn feature_service(path: &str) -> bool {
    use crate::drivers::vector::{featureservice, oapif, wfs};
    oapif::service_target(path).is_some()
        || wfs::service_target(path).is_some()
        || wfs::is_feature_request(path)
        || featureservice::is_query_url(path)
}

/// A local copy of a remote file [`remote_text_driver`] names, downloaded as [`crate::vfs::resolve`]
/// downloads it (by range, to a file, so memory holds none of it) and refused as `open_vector`
/// refuses it. `None` for any other path, and for a `.geojson` document that may be STAC (one that
/// names `stac_version` or `asset_templates`, or may name them with an escape), which
/// `open_vector` reads from the document as a whole, as footprints. Such a document is found in
/// its first bytes, which the download reads anyway, before it is downloaded, so that the whole
/// read after this one is its only download; one that names them only further on is found after
/// its download, and downloaded again.
fn remote_text_copy(path: &str) -> Result<Option<crate::vfs::LocalPath>> {
    let Some(driver) = remote_text_driver(path) else { return Ok(None) };
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    let _scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    #[cfg(remote)]
    if driver == VectorDriver::GeoJSON
        && let Some(remote) = crate::vfs::Location::parse(path).remote()
        && names_stac_member(&crate::http::head(&remote, crate::http::FIRST_READ)?)
    {
        return Ok(None);
    }
    let copy = crate::vfs::resolve(path)?;
    if driver == VectorDriver::GeoJSON && file_names_stac_member(copy.path())? {
        return Ok(None);
    }
    Ok(Some(copy))
}

/// Whether text holds `"stac_version"` or `"asset_templates"`, or an escaped lowercase letter or
/// underscore (`\u005f`, `\u0060` to `\u007a`), which may spell either of them.
fn names_stac_member(text: &[u8]) -> bool {
    use memchr::memmem::{find, find_iter};
    find(text, b"\"stac_version\"").is_some()
        || find(text, b"\"asset_templates\"").is_some()
        || find_iter(text, b"\\u00")
            .any(|i| matches!(text.get(i + 4..i + 6), Some([b'5', b'f' | b'F'] | [b'6', _] | [b'7', b'0'..=b'9' | b'a' | b'A'])))
}

/// Whether a file holds `"stac_version"` or `"asset_templates"`.
fn file_names_stac_member(path: &std::path::Path) -> Result<bool> {
    // The longest of the two, less one byte, carried over from a read to the next.
    const KEEP: usize = "\"asset_templates\"".len() - 1;
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; (1 << 20) + KEEP];
    let mut held = 0;
    loop {
        let n = file.read(&mut buf[held..])?;
        if n == 0 {
            return Ok(false);
        }
        let end = held + n;
        if names_stac_member(&buf[..end]) {
            return Ok(true);
        }
        held = KEEP.min(end);
        buf.copy_within(end - held..end, 0);
    }
}

// GeoParquet

#[cfg(feature = "parquet")]
struct ParquetSource {
    stream: geoparquet::ParquetStream,
    reopen: ReopenParquet,
    keep: Option<Vec<usize>>,
    skip_geometry: bool,
    filtered: bool,
}

#[cfg(feature = "parquet")]
impl ParquetSource {
    fn new(stream: geoparquet::ParquetStream, reopen: ReopenParquet) -> Self {
        Self { stream, reopen, keep: None, skip_geometry: false, filtered: false }
    }
}

#[cfg(feature = "parquet")]
impl FeatureSource for ParquetSource {
    fn stored_extent(&self) -> Result<StoredExtent> {
        Ok(self.stream.stored_extent())
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        if self.filtered {
            return None;
        }
        let (reopen, keep, skip_geometry) = (self.reopen.clone(), self.keep.clone(), self.skip_geometry);
        Some((reopen)().and_then(|mut stream| {
            if let Some(keep) = &keep {
                stream.select_columns(keep)?;
            }
            if skip_geometry {
                stream.skip_geometry()?;
            }
            Ok(Box::new(ParquetSource { stream, reopen, keep, skip_geometry, filtered: false }) as Box<dyn FeatureSource>)
        }))
    }

    fn filter_attributes(&mut self, expression: &crate::ops::sql::Expression) -> Result<()> {
        self.stream.filter_attributes(expression)?;
        self.filtered = true;
        Ok(())
    }
    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        self.stream.next_batch()
    }

    fn select_columns(&mut self, keep: &[usize]) -> Result<bool> {
        if !self.stream.select_columns(keep)? {
            return Ok(false);
        }
        self.keep = Some(keep.iter().map(|&i| self.keep.as_ref().map_or(i, |kept| kept[i])).collect());
        Ok(true)
    }

    fn skip_geometry(&mut self) -> Result<bool> {
        if !self.stream.skip_geometry()? {
            return Ok(false);
        }
        self.skip_geometry = true;
        Ok(true)
    }

    fn store_columns(
        &mut self,
        used: &[usize],
        written: &[(usize, String)],
        whole_structs: Option<&[crate::vector::FieldDef]>,
        options: &ParquetOptions,
    ) -> Option<StoredColumns> {
        self.stream.store_columns(used, written, whole_structs, options)
    }

    fn column_type(&self, field: usize) -> Option<&arrow_schema::DataType> {
        self.stream.column(field).map(|c| c.data_type())
    }

    fn stored_bytes(&self) -> usize {
        self.stream.stored_bytes()
    }
}

// GeoPackage

#[cfg(feature = "sqlite")]
struct GpkgSource {
    db: sqlite::FileDb,
    def: gpkg_read::LayerDef,
    columns: usize,
    rowid_col: Option<usize>,
    rows: GpkgRows,
    bbox: Option<gpkg_read::Rect>,
    /// The attribute filter: rows that fail it are dropped before their geometry is decoded.
    filter: Option<crate::ops::sql::BoundExpression>,
    n: i64,
    batch: usize,
    batch_bytes: usize,
    reopen: ReopenSource,
}

#[cfg(feature = "sqlite")]
enum GpkgRows {
    Scan(sqlite::Cursor),
    /// The rows of `ids`, looked up; the next `fetched` of them have their pages fetched (see
    /// [`gpkg_read::Tables::prefetch_rows`]).
    Lookup {
        root: u32,
        ids: std::vec::IntoIter<i64>,
        fetched: usize,
    },
}

#[cfg(feature = "sqlite")]
impl FeatureSource for GpkgSource {
    fn stored_extent(&self) -> Result<StoredExtent> {
        if self.bbox.is_some() || self.filter.is_some() || self.n != 0 {
            return Ok(StoredExtent::Unknown);
        }
        let count = gpkg_read::stored_feature_count(&self.db, &self.def.layer.name)?;
        if count == Some(0) {
            return Ok(StoredExtent::Empty);
        }
        // Matches GDAL's OGRGeoPackageTableLayer::IGetExtent when `gpkg_ogr_contents` records a
        // non-zero count alongside `gpkg_contents` bounds; tables without a count fall back to
        // scanning so all-NULL geometry tables are handled identically to eager reads.
        if count.is_some()
            && let Some((x0, y0, x1, y1)) = gpkg_read::stored_extent(&self.db, &self.def.layer.name)?
            && x0 <= x1
            && y0 <= y1
        {
            return Ok(StoredExtent::Bounds((x0, y0, x1, y1)));
        }
        Ok(StoredExtent::Unknown)
    }

    fn reopen(&self) -> Option<Result<Box<dyn FeatureSource>>> {
        if self.filter.is_some() {
            return None;
        }
        Some((self.reopen)())
    }

    fn filter_attributes(&mut self, expression: &crate::ops::sql::Expression) -> Result<()> {
        if self.n != 0 {
            return Err(Error::InvalidArgument("attribute filters must precede the first batch".into()));
        }
        self.filter = Some(expression.bind(&self.def.layer.schema)?);
        Ok(())
    }

    fn set_batch_bytes(&mut self, bytes: usize) {
        self.batch_bytes = bytes;
    }

    fn next_batch(&mut self) -> Result<Option<Vec<Feature>>> {
        let mut rows: Vec<(i64, Vec<u8>)> = Vec::new();
        match &mut self.rows {
            GpkgRows::Scan(cursor) => {
                let mut bytes = 0;
                while rows.len() < self.batch && bytes < self.batch_bytes {
                    match cursor.next_leaf(&self.db)? {
                        Some(leaf) => {
                            bytes += leaf.iter().map(|(_, p)| p.len()).sum::<usize>();
                            rows.extend(leaf);
                        }
                        None => break,
                    }
                }
            }
            GpkgRows::Lookup { root, ids, fetched } => {
                // Ids without a row (stale R-tree entries) are skipped: only the end of the ids
                // ends the stream.
                let mut bytes = 0;
                while rows.len() < self.batch && bytes < self.batch_bytes {
                    if *fetched == 0 && ids.len() > 0 {
                        // The ids a prefetch descends for: its budget's leaves hold fewer when
                        // the rows are scattered, more of them than this when they are not.
                        let next = &ids.as_slice()[..ids.len().min(1 << 16)];
                        *fetched = gpkg_read::Tables::prefetch_rows(&self.db, *root, next)?.clamp(1, next.len());
                    }
                    let Some(id) = ids.next() else { break };
                    *fetched -= 1;
                    if let Some(p) = gpkg_read::Tables::lookup(&self.db, *root, id)? {
                        bytes += p.len();
                        rows.push((id, p));
                    }
                }
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let (def, columns, rowid_col, bbox, filter, first) =
            (&self.def, self.columns, self.rowid_col, self.bbox, self.filter.as_ref(), self.n);
        let features = crate::par::map_range(rows.len(), |i| {
            let (rowid, payload) = &rows[i];
            sqlite::row_values(&self.db, payload, *rowid, columns, rowid_col).map(|row| def.feature(&row, first + i as i64, bbox, filter))
        });
        self.n += rows.len() as i64;
        Ok(Some(features.into_iter().collect::<Result<Vec<_>>>()?.into_iter().flatten().collect()))
    }
}

/// Opens a remote GeoPackage to read its pages by range requests: the reader, and the options it
/// was opened with. Blocks are 4 KiB (a usual page) unless a valid size is set: the rows a bbox
/// gives may be on pages scattered over the file, and a larger block fetches pages around each
/// that are not needed.
#[cfg(all(remote, feature = "sqlite"))]
pub(crate) fn open_remote_gpkg(remote: &crate::http::Remote) -> Result<(crate::http::RangeReader, crate::http::HttpOptions)> {
    let mut http = crate::http::HttpOptions::from_env();
    let set = crate::config::get_any(&["TERRIO_HTTP_BLOCK_SIZE", "CPL_VSIL_CURL_CHUNK_SIZE"]);
    if set.and_then(|v| v.trim().parse::<u64>().ok()).is_none_or(|b| b < 1024) {
        http.block_size = 4096;
        // The first request as large as with the default blocks: the header and the first pages
        // (often the schema and GeoPackage tables) at once, and a server that ignores ranges
        // still accepted for files up to ten times that request, as before.
        http.ingested_bytes_at_open.get_or_insert(crate::http::FIRST_READ);
    }
    Ok((crate::http::RangeReader::open_with(remote, http.clone())?, http))
}

/// Opens the layers of a GeoPackage as streams, the file's pages read through `open` (the file
/// is opened again for each layer).
#[cfg(feature = "sqlite")]
fn open_gpkg(path: &str, options: &VectorOpenOptions, batch: usize, open: OpenGpkgDb) -> Result<Vec<FeatureReader>> {
    // Without `max_rows`, every layer is opened.
    let readers = open_gpkg_within(path, options, batch, open, None)?.unwrap_or_default();
    Ok(streamed_by(VectorDriver::GPKG, options, readers))
}

#[cfg(feature = "sqlite")]
fn make_gpkg_reopen(
    open: OpenGpkgDb,
    c: gpkg_read::Content,
    json_columns: gpkg_read::JsonColumns,
    bbox: Option<gpkg_read::Rect>,
    batch: usize,
) -> ReopenSource {
    std::sync::Arc::new(move || -> Result<Box<dyn FeatureSource>> {
        let db = open()?;
        let def = gpkg_read::layer_def(&db, &c, &json_columns)?;
        let (root, sql) = db.table_root(&c.name)?;
        let columns = crate::drivers::sqlite::column_types(&sql).len();
        let rowid_col = crate::drivers::sqlite::rowid_column(&sql);
        let candidates = match (&def.geom_name, bbox, def.fid_col) {
            (Some(g), Some(rect), Some(_)) => gpkg_read::rtree_candidates(&db, &format!("rtree_{}_{g}", c.name), rect)?,
            _ => None,
        };
        let rows = match candidates {
            Some(ids) => GpkgRows::Lookup { root, ids: ids.into_iter(), fetched: 0 },
            None => GpkgRows::Scan(db.cursor(root)),
        };
        let reopen = make_gpkg_reopen(open.clone(), c.clone(), json_columns.clone(), bbox, batch);
        Ok(Box::new(GpkgSource {
            db,
            def,
            columns,
            rowid_col,
            rows,
            bbox,
            filter: None,
            n: 0,
            batch,
            batch_bytes: source_bytes(CHUNK_BYTES),
            reopen,
        }))
    })
}

/// [`open_gpkg`] for a read by ranges that a download would serve as well: with `file_pages`, the
/// pages of the file, the layers are opened only if every one has an R-tree and the pages of the
/// rows it finds in the spatial filter total at most half of them, and a filter that holds a
/// layer's extent does not select; otherwise `None`, for the caller to read the file whole. The
/// pages of a layer's rows are counted from their ids, as its feature count over the file's pages
/// says how rows lie: ids that fall in the same group of consecutive rowids that fill a page count
/// once, and a row longer than a page counts the pages it takes (as many as the file has for each
/// row). A layer without a count is not read within.
#[cfg(feature = "sqlite")]
fn open_gpkg_within(
    path: &str,
    options: &VectorOpenOptions,
    batch: usize,
    open: OpenGpkgDb,
    file_pages: Option<u64>,
) -> Result<Option<Vec<FeatureReader>>> {
    let db = open()?;
    let (layers, _) = gpkg_read::contents(&db)?;
    if layers.is_empty() {
        // Rasters only: as the dataset reader reports it, which a read within `file_pages` leaves to
        // the download (it would come back here).
        return if file_pages.is_some() { Ok(None) } else { open_layers_whole(path, options, batch).map(Some) };
    }
    let names: Vec<&str> = layers.iter().map(|c| c.name.as_str()).collect();
    let selected = crate::dataset::layer_selection(&options.layers, &names, Some(path), true)?;
    let json_columns = gpkg_read::JsonColumns::read(&db)?;
    crate::crs::prefetch();
    let (mut out, mut touched) = (Vec::new(), 0u64);
    for c in layers.iter().zip(selected).filter_map(|(c, keep)| keep.then_some(c)) {
        let open_layer = make_gpkg_reopen(open.clone(), c.clone(), json_columns.clone(), options.spatial_filter, batch);
        let db = open()?;
        let def = gpkg_read::layer_def(&db, c, &json_columns)?;
        let (root, sql) = db.table_root(&c.name)?;
        let columns = crate::drivers::sqlite::column_types(&sql).len();
        let rowid_col = crate::drivers::sqlite::rowid_column(&sql);
        let bbox = options.spatial_filter;
        // A filter that holds the layer's extent selects all of it.
        if file_pages.is_some()
            && let Some(rect) = bbox
            && let Some((x0, y0, x1, y1)) = gpkg_read::stored_extent(&db, &c.name)?
        {
            let (a, b, c, d) = crate::drivers::vector::corners_extent(rect);
            if a <= x0 && b <= y0 && c >= x1 && d >= y1 {
                return Ok(None);
            }
        }
        let candidates = match (&def.geom_name, bbox, def.fid_col) {
            (Some(g), Some(rect), Some(_)) => gpkg_read::rtree_candidates(&db, &format!("rtree_{}_{g}", c.name), rect)?,
            _ => None,
        };
        if let Some(pages) = file_pages {
            let Some(ids) = &candidates else { return Ok(None) };
            // Without a count the rows' size is not known.
            let Some(rows) = gpkg_read::stored_feature_count(&db, &c.name)?.map(|n| (n as u64).max(1)) else { return Ok(None) };
            let (per_page, per_row) = ((rows / pages).max(1), (pages / rows).max(1));
            let mut last = None;
            for id in ids {
                if last != Some(id.div_euclid(per_page as i64)) {
                    last = Some(id.div_euclid(per_page as i64));
                    touched += per_row;
                }
            }
            if touched > pages / 2 {
                return Ok(None);
            }
        }
        let rows = match candidates {
            Some(ids) => GpkgRows::Lookup { root, ids: ids.into_iter(), fetched: 0 },
            None => GpkgRows::Scan(db.cursor(root)),
        };
        let layer = crate::dataset::fix_layer(def.layer.clone(), path, VectorDriver::GPKG);
        let source = GpkgSource {
            db,
            def,
            columns,
            rowid_col,
            rows,
            bbox,
            filter: None,
            n: 0,
            batch,
            batch_bytes: source_bytes(CHUNK_BYTES),
            reopen: open_layer,
        };
        out.push(FeatureReader::new(layer, Box::new(source)).with_range(options));
    }
    Ok(Some(out))
}

/// The layers of a remote GeoPackage inside `options.spatial_filter`, read by range requests as
/// [`open_layers`] reads them: the R-tree's nodes and the pages of the rows found, not the file.
/// `None` when the download is the better read, and the caller reads that: no filter, or a range
/// of features; a layer without an R-tree, or a filter holding its extent, or one that finds rows
/// whose pages are more than half of the file's (see [`open_gpkg_within`]); a file the stream
/// cannot open (the download reports what is wrong with it).
#[cfg(all(remote, feature = "sqlite"))]
pub(crate) fn read_remote_gpkg_in(path: &str, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    let location = crate::vfs::Location::parse(path);
    let Some(remote) = location.remote().filter(|_| VectorDriver::for_extension(&location.file_name()) == Some(VectorDriver::GPKG)) else {
        return Ok(None);
    };
    if options.spatial_filter.is_none() || options.has_range() {
        return Ok(None);
    }
    // As the download it replaces checked it: by name and by content.
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    let Ok((reader, http)) = open_remote_gpkg(&remote) else { return Ok(None) };
    // Pinned, as the download rejects a file that changes while it is read: pages of two
    // versions could find rows the R-tree of neither holds.
    let open: OpenGpkgDb = std::sync::Arc::new(move || sqlite::FileDb::open_remote_with(reader.clone(), &http, None, true));
    let Ok(db) = open() else { return Ok(None) };
    // Without its query, as the download selects and names layers (a signed query may hold a `/`).
    let shown = path.trim().split(['?', '#']).next().unwrap_or(path);
    let Ok(Some(readers)) = open_gpkg_within(shown, options, DEFAULT_CHUNK, open, Some(db.pages().max(1))) else { return Ok(None) };
    readers.into_iter().map(FeatureReader::read_all).collect::<Result<Vec<_>>>().map(Some)
}

fn open_layers_whole(path: &str, options: &VectorOpenOptions, batch: usize) -> Result<Vec<FeatureReader>> {
    let ds = crate::open_vector(path, options)?;
    let driver = ds.driver;
    Ok(ds.into_resolved_layers().into_iter().map(|l| FeatureReader::whole(l, batch).with_driver(driver)).collect())
}

// Writers

/// A destination of features, written a chunk at a time.
trait FeatureSink: Send {
    /// Whether conversion cleanup owns a file opened before `finish`.
    fn has_output(&self) -> bool {
        true
    }
    fn write(&mut self, chunk: &Layer) -> Result<()>;
    fn write_features(&mut self, _features: &[Feature]) -> Result<()> {
        Err(Error::Unsupported("writing bare features requires a declared FlatGeobuf writer".into()))
    }
    /// Writes a chunk the sink may keep.
    fn write_owned(&mut self, chunk: Layer) -> Result<()> {
        self.write(&chunk)
    }
    fn finish(self: Box<Self>) -> Result<()>;
}

/// The drivers [`FeatureWriter`] writes as streams (the others are written whole when the
/// writer finishes).
pub fn can_write_stream(driver: VectorDriver) -> bool {
    driver.missing_feature().is_none()
        && (matches!(
            driver,
            VectorDriver::GeoJSON
                | VectorDriver::GeoJSONSeq
                | VectorDriver::GPKG
                | VectorDriver::CSV
                | VectorDriver::Shapefile
                | VectorDriver::FlatGeobuf
                | VectorDriver::Parquet
        ) || {
            #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
            {
                matches!(driver, VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT)
            }
            #[cfg(not(all(feature = "tiles", not(target_family = "wasm"))))]
            {
                false
            }
        })
}

/// Narrows `reader` to the fields `-select` keeps when its source then reads only those (a
/// GeoParquet file decodes only their columns), before the translator selects them, and leaves
/// the geometry unread when `-nlt NONE` drops it (see [`VectorTranslateOptions::reads_geometry`]).
/// Attribute predicates include their referenced fields. SQL queries keep their full schema;
/// names the reader does not know are left to the translator to report.
fn select_early(reader: &mut FeatureReader, o: &VectorTranslateOptions) -> Result<()> {
    if o.sql.is_some() {
        return Ok(());
    }
    let expression = o.where_clause.as_deref().map(crate::ops::sql::Expression::parse).transpose()?;
    if let Some(expression) = &expression {
        reader.source.filter_attributes(expression)?;
    }
    if let Some(names) = &o.select {
        let mut names: Vec<String> = names.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        if let Some(expression) = &expression {
            names.extend(expression.fields().into_iter().map(str::to_owned));
        }
        if let Ok(keep) = reader.field_indices(&names) {
            reader.narrow(&keep)?;
        }
    }
    if !o.reads_geometry() {
        reader.skip_geometry()?;
    }
    Ok(())
}

/// Has `reader`, narrowed by [`select_early`], keep the columns `translator` writes for a GeoParquet
/// writer (see [`FeatureSource::store_columns`]): its features have the values of the fields `-where`
/// tests only.
#[cfg(feature = "parquet")]
fn store_columns(reader: &mut FeatureReader, translator: &Translator, options: &ConvertOptions) -> Result<Option<StoredColumns>> {
    let expression = options.translate.where_clause.as_deref().map(crate::ops::sql::Expression::parse).transpose()?;
    let schema = &reader.layer.schema;
    let used: Vec<usize> =
        expression.iter().flat_map(|e| e.fields()).filter_map(|name| crate::ops::sql::field_index(schema, name)).collect();
    let written = translator.source_fields();
    // The members of a struct that were selected with `--select` keep the names they were selected by.
    let whole_structs = options.translate.select.is_none().then(|| translator.joined_fields());
    let mut stored = reader.source.store_columns(&used, &written, whole_structs, &options.write.parquet);
    if let Some(stored) = &mut stored {
        stored.joined = translator.joined_fields().len();
    }
    Ok(stored)
}

/// Has `reader` keep all its columns for a GeoParquet writer, as [`store_columns`]: its features have no
/// values. With `whole_structs`, structs stay single columns unless one of the given beside fields has
/// the same name; with `None`, each struct member is kept as its own column.
#[cfg(feature = "parquet")]
pub(crate) fn store_all_columns(
    reader: &mut FeatureReader,
    whole_structs: Option<&[crate::vector::FieldDef]>,
    options: &ParquetOptions,
) -> Option<StoredColumns> {
    let fields: Vec<(usize, String)> = reader.layer.schema.fields().iter().map(|f| f.name.clone()).enumerate().collect();
    reader.source.store_columns(&[], &fields, whole_structs, options)
}

/// Whether the writer of a driver needs a [`LayerProfile`] of the features of `layer` (its
/// fields) to write them as a stream. GeoParquet needs one only for integer, date and date-time
/// fields, whose column types depend on the values. GeoPackage needs one only for a layer with
/// neither a geometry type nor a CRS, a spatial table only if a feature has a geometry; the
/// declarations of the others (geometry type, Z, M, `MEDIUMINT`), which show only in the table
/// definitions written last, are gathered as the rows are written.
#[cfg_attr(not(feature = "parquet"), allow(unused_variables))]
pub fn needs_profile(driver: VectorDriver, layer: &Layer) -> bool {
    match driver {
        #[cfg(feature = "parquet")]
        VectorDriver::Parquet => geoparquet::ParquetEncoder::needs_profile(layer),
        VectorDriver::GPKG => layer.geom_type.is_none() && crate::crs::SpatialRef::from_layer(layer).is_unknown(),
        _ => matches!(driver, VectorDriver::CSV | VectorDriver::Shapefile),
    }
}

/// Whether the input is profiled before the output is created: when the writer
/// [`needs_profile`], and for a GeoPackage whose declared geometry type is preserved, so that a
/// feature of another type is refused before an existing output is replaced.
pub(crate) fn profile_first(driver: VectorDriver, layer: &Layer, options: &VectorWriteOptions) -> bool {
    needs_profile(driver, layer)
        || driver == VectorDriver::GPKG && options.preserve_declared_geometry_type
        // A GeoArrow geometry column takes its type from the features.
        || driver == VectorDriver::Parquet && options.parquet.geometry_encoding != Default::default()
}

/// A vector layer written as a stream of features.
pub struct FeatureWriter {
    sink: Box<dyn FeatureSink>,
}

impl FeatureWriter {
    /// Creates the file of a layer (`layer` gives its name, fields, geometry type and CRS; its
    /// features are not written) at `path`. Writers that [`needs_profile`] use `profile`, the
    /// profile of all the features to be written; without it they write the features whole when
    /// the writer finishes. GeoPackage FID preservation also buffers the features before
    /// writing, since IDs must be validated and may arrive out of order.
    pub fn create(path: &str, layer: &Layer, profile: Option<&LayerProfile>, options: &VectorWriteOptions) -> Result<Self> {
        crate::dataset::ensure_vector_output(path, options.driver.or_else(|| VectorDriver::for_extension(path)))?;
        let driver = match options.driver {
            Some(d) => d,
            None => VectorDriver::for_extension(path).ok_or_else(|| {
                let shown = crate::vfs::shown_local_path(path);
                Error::InvalidArgument(format!("cannot tell the output format of '{shown}': give it explicitly"))
            })?,
        };
        crate::dataset::ensure_vector_options_apply(options, Some(driver))?;
        let schema = schema_of(layer);
        // Sorting by bounding box needs every feature before the first is written.
        let sorted = driver == VectorDriver::Parquet && options.parquet.sort_by_bbox;
        let streamed =
            !options.preserve_fid && !sorted && can_write_stream(driver) && (profile.is_some() || !profile_first(driver, &schema, options));
        let sink: Box<dyn FeatureSink> = match (streamed, driver, profile) {
            (false, ..) => Box::new(WholeSink {
                layer: schema,
                path: path.to_string(),
                options: VectorWriteOptions { driver: Some(driver), ..options.clone() },
                held: 0,
            }),
            (true, VectorDriver::GeoJSON, _) => {
                let enc = geojson::CollectionEncoder::new(&schema, &options.geojson)?;
                let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
                out.write_all(enc.head().as_bytes())?;
                Box::new(GeoJsonSink { out, enc })
            }
            (true, VectorDriver::GeoJSONSeq, _) => Box::new(SeqSink {
                out: BufWriter::with_capacity(1 << 20, File::create(path)?),
                enc: geojson::SeqEncoder::new(&schema, &options.geojson)?,
            }),
            (true, VectorDriver::CSV, Some(p)) => {
                let enc = csv::CsvEncoder::new(&schema, p, &csv::file_options(path, &options.csv))?;
                let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
                out.write_all(enc.header().as_bytes())?;
                Box::new(CsvSink { out, enc })
            }
            (true, VectorDriver::Shapefile, Some(p)) => Box::new(ShpSink::create(path, &schema, p)?),
            #[cfg(feature = "flatgeobuf")]
            (true, VectorDriver::FlatGeobuf, _) => Box::new(FgbSink::create(path, &schema, &options.flatgeobuf)?),
            #[cfg(feature = "sqlite")]
            (true, VectorDriver::GPKG, p) => {
                match GpkgSink::create(path, &schema, p, options.preserve_declared_geometry_type, gpkg_fid(options))? {
                    Some(sink) => Box::new(sink),
                    // A field named fid would give the rowids, which must then be checked unique over
                    // all the features: written whole.
                    None => Box::new(WholeSink {
                        layer: schema,
                        path: path.to_string(),
                        options: VectorWriteOptions { driver: Some(driver), ..options.clone() },
                        held: 0,
                    }),
                }
            }
            #[cfg(feature = "parquet")]
            (true, VectorDriver::Parquet, p) => {
                // A GeoArrow column is streamed only with a profile (see `profile_first`).
                debug_assert!(p.is_some() || options.parquet.geometry_encoding == Default::default());
                let empty;
                let profile = match p {
                    Some(p) => p,
                    None => {
                        empty = LayerProfile::new(&schema);
                        &empty
                    }
                };
                let enc = geoparquet::ParquetEncoder::new(&schema, profile).with_options(&options.parquet, &schema, profile)?;
                // An object store gets the file once it is complete.
                let remote = crate::vsi::RemoteFile::create(path)?;
                let file = File::create(remote.as_ref().map_or(path, crate::vsi::RemoteFile::path))?;
                let writer = enc.writer(BufWriter::with_capacity(1 << 20, file))?;
                Box::new(ParquetSink::new(writer, enc, remote))
            }
            #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
            (true, VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT, _) => {
                let writer = crate::tiles::vector_stream::VectorTileStreamWriter::create(
                    path,
                    driver,
                    std::slice::from_ref(&schema),
                    &options.tiles,
                )?;
                Box::new(VectorTileSink { writer })
            }
            _ => unreachable!("every streamed driver is handled"),
        };
        Ok(Self { sink })
    }

    /// Creates a local FlatGeobuf stream with a fixed schema and explicit index policy.
    ///
    /// Supply features in the declaration's field order. The schema is written even if no
    /// features are supplied. See [`FlatGeobufWriteOptions`] for the supported declarations
    /// and size limits. The destination is published on [`Self::finish`] only, and dropping
    /// the writer or encountering a write error discards the temporary output.
    ///
    /// ```no_run
    /// use terrio::stream::{FeatureWriter, FlatGeobufIndex, FlatGeobufWriteOptions};
    /// use terrio::vector::schema::{DeclaredGeometry, DeclaredSchema};
    ///
    /// let schema = DeclaredSchema {
    ///     name: Some("outlets".into()),
    ///     geometry: Some(DeclaredGeometry { kind: Some(terrio::GeometryType::Point), ..Default::default() }),
    ///     ..Default::default()
    /// };
    /// let options = FlatGeobufWriteOptions { index: FlatGeobufIndex::Disabled, ..Default::default() };
    /// let mut writer = FeatureWriter::create_flatgeobuf("outlets.fgb", &schema, &options)?;
    /// writer.write_features(&[terrio::Feature {
    ///     fid: 0,
    ///     geometry: Some(terrio::Geometry::point(0.0, 1.0)),
    ///     attributes: vec![],
    /// }])?;
    /// writer.finish()?;
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn create_flatgeobuf(path: &str, schema: &crate::vector::schema::DeclaredSchema, options: &FlatGeobufWriteOptions) -> Result<Self> {
        crate::dataset::ensure_writable_location(path)?;
        VectorDriver::FlatGeobuf.ensure_built()?;
        #[cfg(feature = "flatgeobuf")]
        return Ok(Self { sink: Box::new(FgbSink::declared(path, schema, options)?) });
        #[cfg(not(feature = "flatgeobuf"))]
        {
            let _ = (schema, options);
            Err(Error::disabled("flatgeobuf"))
        }
    }

    /// Writes features in the declared field order of [`Self::create_flatgeobuf`].
    ///
    /// FlatGeobuf derives feature IDs from file order. Store any externally assigned IDs
    /// in an attribute when they need to be retained.
    pub fn write_features(&mut self, features: &[Feature]) -> Result<()> {
        self.sink.write_features(features)
    }

    /// Writes a chunk of features with the fields specified when the writer was created.
    pub fn write(&mut self, chunk: &Layer) -> Result<()> {
        self.sink.write(chunk)
    }

    /// Writes a chunk of features, as [`FeatureWriter::write`], without copying those the
    /// writer keeps.
    pub(crate) fn write_owned(&mut self, chunk: Layer) -> Result<()> {
        self.sink.write_owned(chunk)
    }

    /// Completes the file.
    pub fn finish(self) -> Result<()> {
        self.sink.finish()
    }
}

/// A PMTiles, MBTiles, or MVT vector tile archive written chunk by chunk via external run spilling.
#[cfg(all(feature = "tiles", not(target_family = "wasm")))]
struct VectorTileSink {
    writer: crate::tiles::vector_stream::VectorTileStreamWriter,
}

#[cfg(all(feature = "tiles", not(target_family = "wasm")))]
impl FeatureSink for VectorTileSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        self.writer.write_chunk(0, chunk.clone())
    }

    fn write_owned(&mut self, chunk: Layer) -> Result<()> {
        self.writer.write_chunk(0, chunk)
    }

    fn finish(self: Box<Self>) -> Result<()> {
        self.writer.finish()
    }
}

/// A GeoPackage written as the features come: the layer's table is streamed to the file
/// ([`StreamTable`](crate::drivers::vector::sqlite::StreamTable)), its rows encoded a chunk at a
/// time, keeping only each geometry's bounds for the R-tree; the metadata tables, R-tree and
/// schema are written after it. The tables and values are those of the whole-layer writer,
/// whose schema decisions (geometry type, Z, MEDIUMINT) are taken from the profile given, or
/// else from the one gathered as the rows are written: once a layer is known to be spatial or
/// not (see [`needs_profile`]), its rows are encoded alike whatever the profile.
#[cfg(feature = "sqlite")]
struct GpkgSink {
    preserve: bool,
    table: crate::drivers::vector::sqlite::StreamTable<BufWriter<File>>,
    builder: crate::drivers::vector::geopackage::Builder,
    cols: crate::drivers::vector::geopackage::LayerColumns,
    /// The profile gathered from the rows, when none was given.
    gathered: Option<LayerProfile>,
    layer: Layer,
    extent: crate::drivers::vector::geopackage::LayerExtent,
    count: usize,
}

/// A layer's columns as the whole-layer writer declares them, from the profile of its features.
#[cfg(feature = "sqlite")]
fn settled_columns(
    builder: &mut crate::drivers::vector::geopackage::Builder,
    schema: &Layer,
    profile: &LayerProfile,
    preserve: bool,
) -> Result<crate::drivers::vector::geopackage::LayerColumns> {
    let g = &profile.geometry;
    let all_none = g.count == 0;
    let declared = if preserve || all_none { schema.geom_type } else { profile.uniform_type() };
    let small = |i: usize| profile.fields.get(i).is_none_or(|f| f.no_int_beyond_int32);
    let mut cols = builder.layer_columns(schema, all_none, declared, g.any_z, None, small)?;
    cols.z_hint = crate::drivers::vector::profile::dimension_hint(g.any_z, g.missing_z);
    cols.m_hint = crate::drivers::vector::profile::dimension_hint(g.has_m, g.missing_m);
    cols.extended_types = g.extended_geom_types;
    if preserve && declared.is_none() && g.any_z {
        cols.z_hint = 2;
    }
    Ok(cols)
}

/// The name of the GeoPackage key column the options give, `fid` by default.
#[cfg(feature = "sqlite")]
fn gpkg_fid(options: &VectorWriteOptions) -> &str {
    options.fid_column.as_deref().unwrap_or("fid")
}

#[cfg(feature = "sqlite")]
impl GpkgSink {
    /// `None` when the layer has an integer field named as the key column `fid` (see
    /// `FeatureWriter::create`). Without a `profile`, the layer must be known to be spatial or
    /// not ([`needs_profile`]) and its declared geometry type not preserved.
    fn create(path: &str, schema: &Layer, profile: Option<&LayerProfile>, preserve: bool, fid: &str) -> Result<Option<Self>> {
        use crate::vector::FieldType;
        // Without a profile, the rows are encoded before the table is known to be spatial.
        debug_assert!(profile.is_some() || !(preserve || needs_profile(VectorDriver::GPKG, schema)));
        if let Some(profile) = profile.filter(|_| preserve) {
            crate::drivers::vector::profile::validate_geometry_profile(schema, profile)?;
        }
        let fields = schema.schema.fields();
        if fields.iter().any(|f| f.name.eq_ignore_ascii_case(fid) && f.field_type == FieldType::Integer) {
            return Ok(None);
        }
        let mut builder = crate::drivers::vector::geopackage::Builder::new();
        builder.set_fid_column(fid);
        builder.claim(&schema.name)?;
        // Without a profile, the columns the rows are encoded with; they are declared once all
        // the rows are in.
        let cols = match profile {
            Some(profile) => settled_columns(&mut builder, schema, profile, preserve)?,
            None => builder.layer_columns(schema, false, None, false, None, |_| true)?,
        };
        // The file is created anew: pages left over from a larger file would remain at its end.
        let out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Ok(Some(Self {
            table: crate::drivers::vector::sqlite::StreamTable::new(out),
            builder,
            cols,
            gathered: profile.is_none().then(|| LayerProfile::new(schema)),
            layer: schema.clone(),
            preserve,
            extent: Default::default(),
            count: 0,
        }))
    }
}

#[cfg(feature = "sqlite")]
impl FeatureSink for GpkgSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        if self.preserve {
            crate::drivers::vector::profile::validate_geometry_type(self.layer.geom_type, &chunk.features)?;
        }
        if let Some(p) = &mut self.gathered {
            p.add(&chunk.features);
        }
        let fields = self.layer.schema.fields();
        let first = self.count as i64 + 1;
        let (cols, features) = (&self.cols, &chunk.features);
        let rows = crate::par::map_range(features.len(), |n| {
            let (rowid, values, bbox) = cols.row(&features[n], first + n as i64, fields);
            (rowid, crate::drivers::vector::sqlite::record(&values), bbox)
        });
        for (rowid, rec, bbox) in rows {
            self.table.push(rowid, &rec)?;
            self.extent.add(rowid, bbox);
        }
        self.count += features.len();
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let Self { table, mut builder, cols, gathered, layer, extent, count, preserve } = *self;
        // Without a profile given, the columns are declared from the one gathered.
        let cols = match gathered {
            Some(p) => settled_columns(&mut builder, &layer, &p, preserve)?,
            None => cols,
        };
        let (root, mut next, mut out) = table.finish_with_output()?;
        let built = crate::drivers::vector::sqlite::BuiltTable { name: layer.name.clone(), sql: cols.sql.clone(), root };
        // The R-tree's tables follow the layer's.
        let mut write = |t, rows: &mut crate::drivers::vector::sqlite::Rows| {
            let (built, after, _) = crate::drivers::vector::sqlite::stream_table(&mut out, next, t, rows)?;
            next = after;
            Ok(built)
        };
        let table = crate::drivers::vector::geopackage::LayerTable::Built(built);
        builder.finish_layer(&layer.name, &cols, count, count as i64, extent, table, Some(&mut write))?;
        let (page1, rest) = builder.finish_parts(next)?;
        out.seek(SeekFrom::Start(u64::from(next - 1) * page1.len() as u64))?;
        out.write_all(&rest)?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&page1)?;
        out.flush()?;
        Ok(())
    }
}

/// Writes several GeoPackage layers in bounded memory, accepting chunks in any order.
///
/// In native builds, rows, spatial-index entries and SQLite page directories are spooled
/// to temporary files. Memory depends on schemas, the current chunk, fixed sort buffers
/// and tree-depth bookkeeping, rather than the total feature count. Call [`Self::finish`]
/// to write tables, R-trees and metadata. Dropping an unfinished writer leaves an
/// incomplete output file.
/// Requires the `sqlite` feature. Existing files are truncated by successful creation.
///
/// ```no_run
/// use terrio::stream::{GpkgLayersWriter, schema_of};
/// # let layers: Vec<terrio::Layer> = vec![];
/// let schemas: Vec<_> = layers.iter().map(schema_of).collect();
/// let mut writer = GpkgLayersWriter::create("combined.gpkg", &schemas)?;
/// for (index, chunk) in layers.iter().enumerate() {
///     writer.write(index, chunk)?;
/// }
/// writer.finish()?;
/// # Ok::<(), terrio::Error>(())
/// ```
#[cfg(feature = "sqlite")]
pub struct GpkgLayersWriter {
    sink: GpkgLayersSink,
}

#[cfg(feature = "sqlite")]
impl GpkgLayersWriter {
    /// Creates the output using each layer's name, fields, CRS and geometry type, ignoring
    /// features. Refuses integer `fid` fields and schemas with neither CRS nor geometry type;
    /// use [`crate::write_vector`] for those. Duplicate/reserved table names are also refused.
    /// Geometry declarations are inferred from arriving features, as in the whole-layer writer.
    pub fn create(path: &str, schemas: &[Layer]) -> Result<Self> {
        for schema in schemas {
            let name = schema.name.to_ascii_lowercase();
            if name.starts_with("gpkg_") || name.starts_with("sqlite_") {
                return Err(Error::InvalidArgument(format!("'{}' is a reserved GeoPackage table name", schema.name)));
            }
        }
        let known = schemas.iter().all(|s| s.geom_type.is_some() || !crate::crs::SpatialRef::from_layer(s).is_unknown());
        let sink = if known { GpkgLayersSink::create(path, schemas, false, "fid")? } else { None };
        let sink = sink.ok_or_else(|| {
            Error::Unsupported("streaming GeoPackage layers require a geometry type or CRS and no integer fid field".into())
        })?;
        Ok(Self { sink })
    }

    /// Writes a chunk to the zero-based layer index from [`Self::create`]. Chunks must have
    /// the same fields, in the same order, as that layer's schema; feature IDs are assigned
    /// sequentially within each output layer. An invalid index or field schema returns an error.
    /// Chunk CRS declarations are ignored: coordinates must already use the output schema's
    /// CRS; this method does not reproject them. Geometry types are inferred from features,
    /// rather than the chunk's geometry-type declaration.
    pub fn write(&mut self, index: usize, chunk: &Layer) -> Result<()> {
        let layer = self.sink.layers.get(index).ok_or_else(|| Error::InvalidArgument(format!("no output layer at index {index}")))?;
        if layer.schema.schema.fields().iter().map(|f| (&f.name, f.field_type)).ne(chunk
            .schema
            .fields()
            .iter()
            .map(|f| (&f.name, f.field_type)))
            || chunk.features.iter().any(|f| f.attributes.len() != layer.schema.schema.fields().len())
        {
            return Err(Error::InvalidArgument("chunk fields must match the output layer schema".into()));
        }
        self.sink.write(index, chunk)
    }

    /// Consumes the writer and completes the GeoPackage, including empty layers.
    pub fn finish(self) -> Result<()> {
        self.sink.finish()
    }
}

/// A GeoPackage of several layers whose features arrive in any interleaving (a chunk of one
/// layer, then of another): each layer's rows are encoded as they come into a temporary file of
/// its own, with their bounds, then copied into the database one table after another
/// ([`StreamTable`](crate::drivers::vector::sqlite::StreamTable)). The profile deciding the
/// schema (geometry type, Z, MEDIUMINT) is gathered on the way, as it only shows in the tables'
/// definitions, written last. The tables and values are those of the whole-layer writer.
#[cfg(feature = "sqlite")]
pub(crate) struct GpkgLayersSink {
    out: BufWriter<File>,
    builder: crate::drivers::vector::geopackage::Builder,
    layers: Vec<SpilledLayer>,
    preserve: bool,
}

#[cfg(feature = "sqlite")]
struct SpilledLayer {
    schema: Layer,
    cols: crate::drivers::vector::geopackage::LayerColumns,
    profile: LayerProfile,
    rows: BufWriter<Box<dyn crate::drivers::vector::Spill>>,
    count: usize,
}

#[cfg(feature = "sqlite")]
impl GpkgLayersSink {
    /// `None` when a layer has an integer field named `fid` (which gives the rowids, to be checked
    /// unique over all the features), or when a layer whose spatiality is not yet known (neither a
    /// geometry type nor a CRS) has a key column or field named `geom`, which would clash with the
    /// geometry column if the layer turns out to be spatial. Such layers are written whole. A layer
    /// with neither a geometry type nor a CRS is a spatial table only if some feature has a
    /// geometry, which [`Self::finish`] decides. `fid` names the key column.
    pub(crate) fn create(path: &str, schemas: &[Layer], preserve: bool, fid: &str) -> Result<Option<Self>> {
        Self::create_with(|| File::create(path), schemas, preserve, fid, &[])
    }

    /// [`Self::create`] on an empty file that `open` gives, when some layers are known to have no
    /// geometry: those flagged in `aspatial` may have a field named `geom`.
    pub(crate) fn create_with(
        open: impl FnOnce() -> std::io::Result<File>,
        schemas: &[Layer],
        preserve: bool,
        fid: &str,
        aspatial: &[bool],
    ) -> Result<Option<Self>> {
        use crate::vector::FieldType;
        let mut builder = crate::drivers::vector::geopackage::Builder::new();
        builder.set_fid_column(fid);
        let mut layers = Vec::with_capacity(schemas.len());
        for (i, schema) in schemas.iter().enumerate() {
            let key = schema.schema.fields().iter().any(|f| f.name.eq_ignore_ascii_case(fid) && f.field_type == FieldType::Integer);
            // Nor can one with a column named geom be encoded before it is known to be spatial.
            let undecided = schema.geom_type.is_none() && crate::crs::SpatialRef::from_layer(schema).is_unknown();
            let geom = |name: &str| name.eq_ignore_ascii_case("geom");
            if key
                || (undecided
                    && !aspatial.get(i).is_some_and(|a| *a)
                    && (geom(fid) || schema.schema.fields().iter().any(|f| geom(&f.name))))
            {
                return Ok(None);
            }
            builder.claim(&schema.name)?;
            // The columns as rows are encoded; their declared types are settled at the end.
            // A layer that may end up without geometry registers nothing in the file yet.
            let cols = if undecided {
                let mut scratch = crate::drivers::vector::geopackage::Builder::new();
                scratch.set_fid_column(fid);
                // Rows are encoded by position: one known to have no geometry is given other
                // names here, so that a field named `geom` is not reported as renamed.
                let mut columns = schema.clone();
                if aspatial.get(i).is_some_and(|a| *a) {
                    columns = Layer::new(&schema.name);
                    for (k, field) in schema.schema.fields().iter().enumerate() {
                        columns.add_field(crate::vector::FieldDef { name: format!("f{k}"), ..field.clone() });
                    }
                }
                scratch.layer_columns(&columns, false, None, false, None, |_| true)?
            } else {
                builder.layer_columns(schema, false, None, false, None, |_| true)?
            };
            let rows = BufWriter::with_capacity(1 << 20, crate::drivers::vector::spill()?);
            layers.push(SpilledLayer { schema: schema_of(schema), cols, profile: LayerProfile::new(schema), rows, count: 0 });
        }
        // The file is created anew: pages left over from a larger file would remain at its end.
        let out = BufWriter::with_capacity(1 << 20, open()?);
        Ok(Some(Self { out, builder, layers, preserve }))
    }

    /// Adds a chunk of features of layer `i`.
    pub(crate) fn write(&mut self, i: usize, chunk: &Layer) -> Result<()> {
        let l = &mut self.layers[i];
        if self.preserve {
            crate::drivers::vector::profile::validate_geometry_type(l.schema.geom_type, &chunk.features)?;
        }
        l.profile.add(&chunk.features);
        let fields = l.schema.schema.fields();
        let first = l.count as i64 + 1;
        let (cols, features) = (&l.cols, &chunk.features);
        let rows = crate::par::map_range(features.len(), |n| {
            let (rowid, values, bbox) = cols.row(&features[n], first + n as i64, fields);
            let rec = crate::drivers::vector::sqlite::record(&values);
            let mut b = Vec::with_capacity(rec.len() + 45);
            b.extend_from_slice(&rowid.to_le_bytes());
            match bbox {
                Some(bb) => {
                    b.push(1);
                    for v in [bb.min_x, bb.min_y, bb.max_x, bb.max_y] {
                        b.extend_from_slice(&v.to_le_bytes());
                    }
                }
                None => b.push(0),
            }
            b.extend_from_slice(&(rec.len() as u32).to_le_bytes());
            b.extend_from_slice(&rec);
            b
        });
        for r in rows {
            l.rows.write_all(&r)?;
        }
        l.count += features.len();
        Ok(())
    }

    /// Writes the tables, one after another, then the rest of the database.
    pub(crate) fn finish(self) -> Result<()> {
        self.finish_with(|_| Ok(()))
    }

    /// [`Self::finish`], with `more` adding what goes after the layers' tables.
    pub(crate) fn finish_with(self, more: impl FnOnce(&mut crate::drivers::vector::geopackage::Builder) -> Result<()>) -> Result<()> {
        use crate::drivers::vector::geopackage::LayerTable;
        use crate::drivers::vector::sqlite::{BuiltTable, StreamTable};
        let Self { mut out, mut builder, layers, preserve } = self;
        let mut next = 2;
        for l in layers {
            let mut rows = l.rows.into_inner().map_err(|e| Error::Io(e.into_error()))?;
            rows.seek(SeekFrom::Start(0))?;
            let mut rows = BufReader::with_capacity(1 << 20, rows);
            // The schema decisions of the whole-layer writer, from the profile.
            let cols = settled_columns(&mut builder, &l.schema, &l.profile, preserve)?;
            let mut table = StreamTable::starting_at_spilled(&mut out, next)?;
            let mut extent = crate::drivers::vector::geopackage::spilled::Extent::new()?;
            let mut head = [0u8; 9];
            let mut rec = Vec::new();
            for _ in 0..l.count {
                rows.read_exact(&mut head)?;
                let rowid = i64::from_le_bytes(head[..8].try_into().unwrap_or_default());
                let bbox = if head[8] == 1 {
                    let mut b = [0u8; 32];
                    rows.read_exact(&mut b)?;
                    let v = |k: usize| f64::from_le_bytes(b[8 * k..8 * k + 8].try_into().unwrap_or_default());
                    Some(crate::vector::BBox::new(v(0), v(1), v(2), v(3)))
                } else {
                    None
                };
                let mut len = [0u8; 4];
                rows.read_exact(&mut len)?;
                rec.resize(u32::from_le_bytes(len) as usize, 0);
                rows.read_exact(&mut rec)?;
                if !cols.spatial {
                    drop_geometry(&mut rec)?;
                }
                table.push(rowid, &rec)?;
                extent.add(rowid, bbox)?;
            }
            let (root, after) = table.finish()?;
            next = after;
            // The R-tree's tables follow the layer's.
            let mut write = |t, rows: &mut crate::drivers::vector::sqlite::Rows| {
                let (built, after, _) = crate::drivers::vector::sqlite::stream_table_spilled(&mut out, next, t, rows)?;
                next = after;
                Ok(built)
            };
            let extent = extent.finish()?;
            let built = BuiltTable { name: l.schema.name.clone(), sql: cols.sql.clone(), root };
            builder.finish_layer(&l.schema.name, &cols, l.count, l.count as i64, extent, LayerTable::Built(built), Some(&mut write))?;
        }
        more(&mut builder)?;
        let (page1, rest) = builder.finish_parts(next)?;
        out.seek(SeekFrom::Start(u64::from(next - 1) * page1.len() as u64))?;
        out.write_all(&rest)?;
        out.seek(SeekFrom::Start(0))?;
        out.write_all(&page1)?;
        out.flush()?;
        Ok(())
    }
}

/// Takes the geometry out of an encoded row that has none: the second column, after the rowid's.
/// Both are NULL, a serial type of 0 and no body.
#[cfg(feature = "sqlite")]
fn drop_geometry(rec: &mut Vec<u8>) -> Result<()> {
    use crate::drivers::vector::sqlite::{varint, varint_len};
    // The header starts with its own size, as a varint of 7 bits a byte.
    let width = rec
        .iter()
        .position(|b| b & 0x80 == 0)
        .map(|i| i + 1)
        .ok_or_else(|| Error::InvalidData("GeoPackage: malformed spilled SQLite record header".into()))?;
    if rec.len() < width + 2 {
        return Err(Error::InvalidData("GeoPackage: spilled SQLite record is missing its geometry column".into()));
    }
    let size = rec[..width].iter().fold(0usize, |n, b| (n << 7) | usize::from(b & 0x7f));
    if size < width + 2 || size > rec.len() || rec[width + 1] != 0 {
        return Err(Error::InvalidData("GeoPackage: expected a NULL geometry column in spilled record".into()));
    }
    let types = size - width - 1;
    let mut new_size = types + 1;
    while varint_len(new_size as u64) + types != new_size {
        new_size = varint_len(new_size as u64) + types;
    }
    let mut header = Vec::new();
    varint(&mut header, new_size as u64);
    header.push(rec[width]);
    rec.splice(..width + 2, header);
    Ok(())
}

/// Collects the features, written whole at the end.
struct WholeSink {
    layer: Layer,
    path: String,
    options: VectorWriteOptions,
    /// The bytes the collected features are estimated to take, kept only when the output is
    /// sorted: see `WholeSink::hold`.
    held: usize,
}

impl WholeSink {
    /// Counts `features` as collected, refusing when a GeoParquet output sorted by bounding box
    /// would hold more than half the memory the process can use (the sorted write also holds a
    /// copy of a row group, its Arrow batches and the encoded file): it has no way to spill (the
    /// other outputs written whole are as large as their input, as before).
    fn hold(&mut self, features: &[Feature], usable: Option<u64>) -> Result<()> {
        if !self.tracks_held() {
            return Ok(());
        }
        // A refused chunk is not counted, so a later one that fits is still accepted.
        let held = features.iter().map(held_bytes).fold(self.held, usize::saturating_add);
        check_held(held, self.layer.features.len() + features.len(), usable)?;
        self.held = held;
        Ok(())
    }

    fn tracks_held(&self) -> bool {
        self.options.driver == Some(VectorDriver::Parquet) && self.options.parquet.sort_by_bbox
    }

    fn hold_current(&mut self, features: &[Feature]) -> Result<()> {
        if !self.tracks_held() {
            return Ok(());
        }
        self.hold(features, crate::usable_memory())
    }
}

/// The bytes a feature held for sorting is estimated to take, with its copies in the row group and
/// the file: 256 bytes, 40 for each field plus twice the length of its text or blob (for the held
/// layer and the cloned row group), and 96 for each coordinate. As measured with GDAL's 2 million
/// points with four fields (about 330 bytes each, estimated ~530) and 400,000 polygons of 12
/// vertices (about 1,600, estimated ~1,590).
fn held_bytes(f: &Feature) -> usize {
    let coords = f.geometry.as_ref().map_or(0, crate::vector::coord_count);
    let fields = f.attributes.iter().map(|v| match v {
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => 40usize.saturating_add(s.len().saturating_mul(2)),
        FieldValue::Blob(b) => 40usize.saturating_add(b.len().saturating_mul(2)),
        _ => 40,
    });
    fields.fold(256usize.saturating_add(coords.saturating_mul(96)), usize::saturating_add)
}

/// Refuses `held` bytes (of `count` features) that exceed half the memory the process can use.
fn check_held(held: usize, count: usize, usable: Option<u64>) -> Result<()> {
    match usable {
        Some(most) if held as u64 > most / 2 => Err(Error::ResourceLimit(format!(
            "SORT_BY_BBOX holds every feature in memory to sort them: the {count} read so far take about {held} bytes, more than half of the {most} bytes of memory the process can use"
        ))),
        _ => Ok(()),
    }
}

impl FeatureSink for WholeSink {
    fn has_output(&self) -> bool {
        false
    }
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        self.hold_current(&chunk.features)?;
        self.layer.features.extend(chunk.features.iter().cloned());
        Ok(())
    }

    fn write_owned(&mut self, chunk: Layer) -> Result<()> {
        self.hold_current(&chunk.features)?;
        self.layer.features.extend(chunk.features);
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        crate::write_vector(std::slice::from_ref(&self.layer), &self.path, &self.options)
    }
}

struct GeoJsonSink {
    out: BufWriter<File>,
    enc: geojson::CollectionEncoder,
}

impl FeatureSink for GeoJsonSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        let mut text = String::new();
        self.enc.features(chunk, &mut text)?;
        self.out.write_all(text.as_bytes())?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.out.write_all(geojson::CollectionEncoder::TAIL.as_bytes())?;
        self.out.flush()?;
        Ok(())
    }
}

struct SeqSink {
    out: BufWriter<File>,
    enc: geojson::SeqEncoder,
}

impl FeatureSink for SeqSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        let mut text = String::new();
        self.enc.features(chunk, &mut text)?;
        self.out.write_all(text.as_bytes())?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.out.flush()?;
        Ok(())
    }
}

struct CsvSink {
    out: BufWriter<File>,
    enc: csv::CsvEncoder,
}

impl FeatureSink for CsvSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        let mut text = String::new();
        self.enc.rows(&chunk.features, &mut text);
        self.out.write_all(text.as_bytes())?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.out.flush()?;
        Ok(())
    }
}

struct ShpSink {
    shp: BufWriter<File>,
    shx: BufWriter<File>,
    dbf: BufWriter<File>,
    enc: shapefile::ShpEncoder,
    total: shapefile::Bounds,
    count: u64,
    shp_len: u64,
    shx_len: u64,
}

impl ShpSink {
    fn create(path: &str, layer: &Layer, profile: &LayerProfile) -> Result<Self> {
        let enc = shapefile::ShpEncoder::new(layer, profile)?;
        let geometry_path = shapefile::output_path(path);
        let base = geometry_path.as_path();
        let open = |ext: &str| -> Result<BufWriter<File>> {
            let component = if ext == "shp" { base.to_path_buf() } else { base.with_extension(ext) };
            Ok(BufWriter::with_capacity(1 << 20, File::create(component)?))
        };
        let (mut shp, mut shx, mut dbf) = (open("shp")?, open("shx")?, open("dbf")?);
        shp.write_all(&[0u8; 100])?;
        shx.write_all(&[0u8; 100])?;
        dbf.write_all(&enc.dbf_header(0))?;
        std::fs::write(base.with_extension("cpg"), "UTF-8")?;
        let prj_path = base.with_extension("prj");
        let prj = shapefile::prj_wkt(layer);
        let has_prj = prj.is_some();
        match prj {
            Some(wkt) => std::fs::write(prj_path, wkt)?,
            None if prj_path.exists() => std::fs::remove_file(prj_path)?,
            None => {}
        }
        shapefile::remove_stale_components(base, has_prj)?;
        Ok(Self { shp, shx, dbf, enc, total: shapefile::Bounds::empty(), count: 0, shp_len: 100, shx_len: 100 })
    }
}

impl FeatureSink for ShpSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        let mut dbf = Vec::new();
        for f in &chunk.features {
            let (rec, idx) = self.enc.record(self.count, f, self.shp_len, &mut self.total)?;
            self.shp.write_all(&rec)?;
            self.shx.write_all(&idx)?;
            self.shp_len += rec.len() as u64;
            self.shx_len += 8;
            self.enc.dbf_record(f, &mut dbf);
            self.count += 1;
        }
        self.dbf.write_all(&dbf)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let s = *self;
        let patch = |w: BufWriter<File>, head: &[u8], tail: &[u8]| -> Result<()> {
            let mut f = w.into_inner().map_err(|e| e.into_error())?;
            f.write_all(tail)?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(head)?;
            f.flush()?;
            Ok(())
        };
        patch(s.shp, &s.enc.header(s.shp_len, &s.total), &[])?;
        patch(s.shx, &s.enc.header(s.shx_len, &s.total), &[])?;
        patch(s.dbf, &s.enc.dbf_header(s.count), &[0x1A])?;
        Ok(())
    }
}

/// Record batches are built as chunks come, and encoded on a thread of their own (in WebAssembly,
/// right away), so that reading goes on while row groups are encoded.
#[cfg(feature = "parquet")]
struct ParquetSink {
    enc: geoparquet::ParquetEncoder,
    /// The temporary file written in place of an object, sent when the file is complete.
    remote: Option<crate::vsi::RemoteFile>,
    /// Set when a chunk or the encoder failed: the file lacks rows, so later chunks and `finish` fail too.
    failed: bool,
    #[cfg(not(target_family = "wasm"))]
    encoder: Option<(std::sync::mpsc::SyncSender<geoparquet::EncodedBatch>, std::thread::JoinHandle<Result<()>>)>,
    /// Set when the sink is dropped unfinished: the file is left without its footer.
    #[cfg(not(target_family = "wasm"))]
    abort: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_family = "wasm")]
    writer: geoparquet::ParquetFileWriter<BufWriter<File>>,
}

#[cfg(feature = "parquet")]
impl ParquetSink {
    fn new(
        mut writer: geoparquet::ParquetFileWriter<BufWriter<File>>,
        enc: geoparquet::ParquetEncoder,
        remote: Option<crate::vsi::RemoteFile>,
    ) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            // Two batches in flight at most.
            let (tx, rx) = std::sync::mpsc::sync_channel::<geoparquet::EncodedBatch>(2);
            let abort = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let aborted = abort.clone();
            // The thread writing row groups encodes them on the pool: it takes the caller's thread limit and options.
            let settings = crate::par::CallerSettings::capture();
            let handle = std::thread::spawn(move || {
                settings.run(|| {
                    #[cfg(test)]
                    crate::par::note_helper("TERRIO_TEST_HELPER");
                    for batch in rx {
                        // Dropped unfinished: the rest is not encoded.
                        if aborted.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        writer.push(batch)?;
                    }
                    if !aborted.load(std::sync::atomic::Ordering::SeqCst) {
                        writer.close()?.flush()?;
                    }
                    Ok(())
                })
            });
            Self { enc, remote, failed: false, encoder: Some((tx, handle)), abort }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = &mut writer;
            Self { enc, remote, failed: false, writer }
        }
    }
}

#[cfg(feature = "parquet")]
impl FeatureSink for ParquetSink {
    fn write(&mut self, chunk: &Layer) -> Result<()> {
        if self.failed {
            return Err(failed_write());
        }
        let written = self.write_chunk(chunk);
        self.failed = written.is_err();
        written
    }

    fn finish(self: Box<Self>) -> Result<()> {
        if self.failed {
            return Err(failed_write());
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let mut s = self;
            s.stop()?;
            s.remote.take().map_or(Ok(()), crate::vsi::RemoteFile::send)
        }
        #[cfg(target_family = "wasm")]
        {
            self.writer.close()?.flush()?;
            self.remote.map_or(Ok(()), crate::vsi::RemoteFile::send)
        }
    }
}

#[cfg(feature = "parquet")]
fn failed_write() -> Error {
    Error::InvalidData("GeoParquet: an earlier chunk could not be written, so the file is incomplete".into())
}

#[cfg(feature = "parquet")]
impl ParquetSink {
    fn write_chunk(&mut self, chunk: &Layer) -> Result<()> {
        #[cfg(not(target_family = "wasm"))]
        {
            let Some((tx, _)) = &self.encoder else { return Ok(()) };
            for batch in self.enc.batches(&chunk.features)? {
                if tx.send(batch).is_err() {
                    // The encoder stopped on an error.
                    return self.stop();
                }
            }
            Ok(())
        }
        #[cfg(target_family = "wasm")]
        {
            self.enc.write(&mut self.writer, &chunk.features)
        }
    }
}

#[cfg(all(feature = "parquet", not(target_family = "wasm")))]
impl ParquetSink {
    /// Ends the encoder thread: the file is complete, or its error.
    fn stop(&mut self) -> Result<()> {
        let Some((tx, handle)) = self.encoder.take() else { return Ok(()) };
        drop(tx);
        handle.join().map_err(|_| Error::InvalidData("Parquet: the encoder thread panicked".into()))?
    }
}

#[cfg(all(feature = "parquet", not(target_family = "wasm")))]
impl Drop for ParquetSink {
    /// An unfinished sink waits for its encoder, which leaves the file without a footer.
    fn drop(&mut self) {
        self.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.stop();
    }
}

// Arrow

/// The lists of reals of a GeoParquet layer, kept as the file stores them beside its features: see
/// [`FeatureReader::take_real_lists`].
#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
#[derive(Debug)]
pub struct RealLists {
    stored: StoredColumns,
    fields: Vec<usize>,
}

#[cfg(feature = "parquet")]
impl RealLists {
    /// The fields read so, by their index in the layer.
    pub fn fields(&self) -> &[usize] {
        &self.fields
    }

    /// The lists of `features`, read by that reader and in its order, though some may have been left
    /// out. For each run of features read together, an array for each of [`Self::fields`], with a list
    /// (`List`, `LargeList` or `FixedSizeList`) of `Float32` or `Float64` a feature. The lists are handed
    /// out once: a layer read in chunks does not keep those of the chunks before.
    ///
    /// # Errors
    ///
    /// If a feature is not one of that reader, or its lists were handed out.
    pub fn arrays(&self, features: &[Feature]) -> Result<Vec<Vec<arrow_array::ArrayRef>>> {
        let arrays = self.stored.split(features).into_iter().map(|run| self.stored.columns(run)).collect::<Result<_>>()?;
        if let Some(last) = features.last() {
            self.stored.drop_before(last.fid + 1);
        }
        Ok(arrays)
    }
}

/// Whether `t` is a list of reals that [`RealLists::arrays`] gives.
#[cfg(feature = "parquet")]
fn holds_reals(t: &arrow_schema::DataType) -> bool {
    use arrow_schema::DataType::{FixedSizeList, Float32, Float64, LargeList, List};
    matches!(t, List(f) | LargeList(f) | FixedSizeList(f, _) if matches!(f.data_type(), Float32 | Float64))
}

/// A layer read as a stream of Arrow record batches (an `arrow_array::RecordBatchReader`), for
/// Arrow consumers: the C stream interface, IPC streams, Parquet writers.
#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
pub struct ArrowStream {
    reader: FeatureReader,
    enc: crate::arrow::ArrowEncoder,
    batch: usize,
    started: bool,
}

#[cfg(feature = "parquet")]
impl ArrowStream {
    /// Encodes the features of `reader`. When the schema depends on the values
    /// ([`crate::arrow::ArrowEncoder::needs_profile`]), `profile` must describe all the features
    /// the reader will give.
    pub fn new(reader: FeatureReader, profile: Option<&LayerProfile>, options: &crate::arrow::ArrowWriteOptions) -> Result<Self> {
        let empty = LayerProfile::new(reader.layer());
        let enc = crate::arrow::ArrowEncoder::new(reader.layer(), profile.unwrap_or(&empty), options)?;
        Ok(Self { reader, enc, batch: options.batch_size.max(1), started: false })
    }

    /// Opens the layer `layer` (or the first) of a dataset as record batches, reading it twice
    /// when the schema depends on the values (once for the profile), except a remote FlatGeobuf
    /// file (downloaded once without a spatial filter) and a layer read whole and not wrapped
    /// (profiled where it is).
    pub fn open(path: &str, layer: Option<&str>, options: &VectorOpenOptions, arrow: &crate::arrow::ArrowWriteOptions) -> Result<Self> {
        let pick = |mut readers: Vec<FeatureReader>| -> Result<FeatureReader> {
            let i = match layer {
                Some(name) => readers
                    .iter()
                    .position(|r| r.layer().name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::InvalidArgument(format!("no layer named {name}")))?,
                None if readers.is_empty() => return Err(Error::InvalidArgument("the dataset has no vector layers".into())),
                None => 0,
            };
            Ok(readers.swap_remove(i))
        };
        let batch = arrow.batch_size.max(1);
        let reader = pick(open_layers(path, options, batch)?)?;
        let profile = if crate::arrow::ArrowEncoder::needs_profile(reader.layer(), arrow) {
            Some(reader.profile(batch, || pick(open_layers(path, options, batch)?))?)
        } else {
            None
        };
        Self::new(reader, profile.as_ref(), arrow)
    }

    /// The layer, without its features.
    pub fn layer(&self) -> &Layer {
        self.reader.layer()
    }

    /// The schema of the record batches.
    pub fn schema(&self) -> arrow_schema::SchemaRef {
        self.enc.schema()
    }

    /// The next record batch; `None` at the end. A layer without features gives one empty batch.
    pub fn next_batch(&mut self) -> Result<Option<arrow_array::RecordBatch>> {
        let result = match self.reader.next_record_batch(&self.enc, self.batch) {
            Some(batch) => batch,
            None => self.reader.read_chunk(self.batch).and_then(|c| c.map(|c| self.enc.encode(&c.features)).transpose()),
        };
        let batch = match result {
            Ok(batch) => batch,
            Err(e) => {
                self.started = true;
                return Err(e);
            }
        };
        match batch {
            Some(batch) => {
                self.started = true;
                Ok(Some(batch))
            }
            None if !self.started => {
                self.started = true;
                self.enc.encode(&[]).map(Some)
            }
            None => Ok(None),
        }
    }
}

#[cfg(feature = "parquet")]
impl Iterator for ArrowStream {
    type Item = std::result::Result<arrow_array::RecordBatch, arrow_schema::ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_batch().map_err(|e| arrow_schema::ArrowError::ExternalError(Box::new(e))).transpose()
    }
}

#[cfg(feature = "parquet")]
impl arrow_array::RecordBatchReader for ArrowStream {
    fn schema(&self) -> arrow_schema::SchemaRef {
        self.enc.schema()
    }
}

// Conversion

/// Options for [`convert`].
#[derive(Debug, Clone)]
pub struct ConvertOptions {
    /// How to open the input.
    pub open: VectorOpenOptions,
    /// The `ogr2ogr`-style options (`--sql` is not available on streams).
    pub translate: VectorTranslateOptions,
    /// How to write the output.
    pub write: VectorWriteOptions,
    /// The number of features read, translated and written at a time (fewer when they take
    /// more than [`CHUNK_BYTES`]).
    pub chunk_size: usize,
    /// How to treat an existing output.
    pub mode: WriteMode,
    /// Write the features of each layer in this order (see [`crate::ops::vector_geom::sort`]): they
    /// are held in memory to be sorted, with all their attributes. For a GeoParquet output with
    /// `SORT_BY_BBOX=YES` (`ParquetOptions::sort_by_bbox`), `SORT_BY_BBOX` (Hilbert order) takes
    /// precedence.
    pub sort: Option<crate::ops::vector_geom::SortMethod>,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            open: VectorOpenOptions::default(),
            translate: VectorTranslateOptions::default(),
            write: VectorWriteOptions::default(),
            chunk_size: DEFAULT_CHUNK,
            mode: WriteMode::Create,
            sort: None,
        }
    }
}

/// Whether [`convert`] streams a conversion from `src` to `dst`, rather than reading the layers
/// whole: both formats are read and written as streams, and no option needs the whole layer.
/// An append never streams, and an overwrite does when nothing of the existing file is kept.
/// OpenStreetMap PBF files (`.pbf`) stream when their header says they are sorted by type then id,
/// as most are; files that turn out not to be are then converted whole.
pub fn can_convert_stream(src: &str, dst: &str, options: &ConvertOptions) -> bool {
    let out = options.write.driver.or_else(|| VectorDriver::for_extension(dst));
    let ext = crate::formats::extension(src);
    let location = crate::vfs::Location::parse(src);
    // A GeoPackage URL by its file name, a query string aside, as its stream takes it.
    #[cfg(remote)]
    let remote_gpkg = || location.remote().is_some() && VectorDriver::for_extension(&location.file_name()) == Some(VectorDriver::GPKG);
    #[cfg(not(remote))]
    let remote_gpkg = || false;
    let remote_fgb = remote_flatgeobuf(src, &options.open);
    let remote_text = remote_text_driver(src);
    let input = VectorDriver::for_extension(src)
        .or_else(|| remote_gpkg().then_some(VectorDriver::GPKG))
        .or_else(|| remote_fgb.then_some(VectorDriver::FlatGeobuf))
        .or(remote_text)
        .filter(|_| ext.as_deref() != Some("json"));
    let pbf = || input == Some(VectorDriver::OSM) && ext.as_deref() == Some("pbf") && osm_sorted(src);
    // Last: for a remote file, it reads the file.
    let raster_only_gpkg = || input == Some(VectorDriver::GPKG) && gpkg_is_raster_only(src);
    let replaces = match options.mode {
        WriteMode::Create => true,
        WriteMode::Overwrite => overwrite_replaces_file(dst, options.write.driver),
        WriteMode::Append => false,
    };
    replaces
        && options.translate.sql.is_none()
        && !options.write.preserve_fid
        && out.is_some_and(can_write_stream)
        && (input.is_some_and(can_read_stream) || pbf())
        && (location.is_local() || {
            // Remote files these drivers read in place. A GeoPackage only for outputs written
            // without a profile: those that need one read the stream twice, the file twice over
            // the network, where the whole conversion downloads it once. GeoParquet needs one for
            // integer and date fields, which are not known before the file is opened, so every
            // GeoParquet output is converted whole. A FlatGeobuf is read in place, as it
            // arrives, and from one copy, downloaded once without its index, when a profile needs
            // a second pass (see `remote_flatgeobuf`). A GeoJSON, GeoJSON text
            // sequence or CSV file is read from a copy too (see `remote_text_copy`).
            #[cfg(remote)]
            {
                (remote_fgb
                    || remote_text.is_some()
                    || (cfg!(feature = "parquet") && input == Some(VectorDriver::Parquet))
                    || (cfg!(feature = "sqlite")
                        && input == Some(VectorDriver::GPKG)
                        && !out.is_some_and(|d| {
                            matches!(d, VectorDriver::CSV | VectorDriver::Shapefile | VectorDriver::GPKG | VectorDriver::Parquet)
                        })))
                    && location.remote().is_some()
            }
            #[cfg(not(remote))]
            {
                false
            }
        })
        && !same_dataset(src, dst, output_driver(dst, options))
        && !raster_only_gpkg()
        && (input != Some(VectorDriver::Interlis) || starts_as_transfer(src))
}

/// Whether `src` is a GeoPackage, local or a URL (read by range requests), containing only raster
/// tables and no vector layers.
fn gpkg_is_raster_only(src: &str) -> bool {
    #[cfg(all(feature = "sqlite", not(target_family = "wasm")))]
    {
        // A remote file is read in place, as its stream would read it: its header, schema and
        // GeoPackage tables, which the stream then reads from the cache.
        #[cfg(remote)]
        if let Some(remote) = crate::vfs::Location::parse(src).remote() {
            // Not read when the allowed drivers refuse it: its stream reports that.
            if crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector)).is_err() {
                return false;
            }
            let db = open_remote_gpkg(&remote).and_then(|(reader, http)| sqlite::FileDb::open_remote(reader, &http));
            return matches!(db.and_then(|db| gpkg_read::contents(&db)), Ok((layers, rasters)) if layers.is_empty() && !rasters.is_empty());
        }
        let path = std::path::Path::new(src);
        if !path.is_file() {
            return false;
        }
        let Ok(db) = crate::drivers::sqlite::Db::open(path) else {
            return false;
        };
        matches!(gpkg_read::contents(&db), Ok((layers, rasters)) if layers.is_empty() && !rasters.is_empty())
    }
    #[cfg(not(all(feature = "sqlite", not(target_family = "wasm"))))]
    {
        let _ = src;
        false
    }
}

/// Whether `src` is an OpenStreetMap PBF file sorted by type then id.
fn osm_sorted(src: &str) -> bool {
    #[cfg(all(feature = "osm", not(target_family = "wasm")))]
    return File::open(src).is_ok_and(|mut f| crate::drivers::vector::osm::is_sorted_pbf(&mut f));
    #[cfg(not(all(feature = "osm", not(target_family = "wasm"))))]
    {
        let _ = src;
        false
    }
}

/// Whether writing `dst` would overwrite `src` (the same file, under any name or hard link, or the
/// same shapefile through another of its files): such conversions read the input whole before
/// writing.
pub(crate) fn same_dataset(src: &str, dst: &str, output: VectorDriver) -> bool {
    let path = if output == VectorDriver::Shapefile { shapefile::output_path(dst) } else { dst.into() };
    let dst = path.to_string_lossy();
    let key = |p: &str| {
        let p = std::path::Path::new(p);
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
        let shp = matches!(VectorDriver::for_extension(&p.to_string_lossy()), Some(VectorDriver::Shapefile));
        let name = if shp { p.file_stem() } else { p.file_name() };
        Some((std::fs::canonicalize(dir).ok()?, name?.to_os_string(), shp))
    };
    // The same file under another name (a symbolic link, say).
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst.as_ref()))
        && a == b
    {
        return true;
    }
    // A hard link to it. A Shapefile is written into the files that are there, any of which may be
    // one the input is read from.
    let linked = if output == VectorDriver::Shapefile {
        let input = std::path::Path::new(src);
        let shapefile_input = VectorDriver::for_extension(src) == Some(VectorDriver::Shapefile);
        let parts = ["shp", "shx", "dbf"].iter().filter(|_| shapefile_input).filter_map(|ext| shapefile::sidecar(input, ext));
        let written = ["shp", "shx", "dbf", "cpg", "prj"].map(|ext| if ext == "shp" { path.clone() } else { path.with_extension(ext) });
        parts.chain([input.to_path_buf()]).any(|read| written.iter().any(|file| crate::ops::same_file(&read, file)))
    } else {
        crate::ops::same_file(src, dst.as_ref())
    };
    if linked {
        return true;
    }
    match (key(src), key(&dst)) {
        (Some((a, x, s)), Some((b, y, t))) => a == b && x == y && s == t,
        _ => false,
    }
}

/// Converts a vector dataset, as `terrio convert` does, a chunk of features at a time when
/// [`can_convert_stream`] says so (and otherwise reading the layers whole). Formats whose writers
/// [`needs_profile`] read the input twice: once for the profile, then to write. Several layers
/// written to a GeoPackage go one after another, and OpenStreetMap PBF files sorted by type then
/// id (as osmium, Geofabrik and the planet write them) are read a block at a time.
pub fn convert(src: &str, dst: &str, options: &ConvertOptions) -> Result<()> {
    options.open.oapif.validate_source(src)?;
    let dst_driver = options.write.driver.or_else(|| VectorDriver::for_extension(dst));
    crate::dataset::ensure_vector_options_apply(&options.write, dst_driver)?;
    crate::dataset::ensure_vector_output(dst, dst_driver)?;

    // The source is read by the driver its name points to (OpenStreetMap files by a reader of their
    // own), as `open_vector` reads it: judged as that open judges a dataset.
    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    if options.mode != WriteMode::Create && can_convert_stream(src, dst, options) {
        // An overwrite that keeps nothing of the file: a new one, written under the lock of updates.
        #[cfg(fs)]
        let _lock = crate::update_lock::UpdateLock::beside(dst)?;
        return convert(src, dst, &ConvertOptions { mode: WriteMode::Create, ..options.clone() });
    }
    if options.write.preserve_fid || options.mode != WriteMode::Create {
        return convert_whole(src, dst, options);
    }
    // Between GeoParquet files, only the features and the stored columns are held.
    if options.sort.is_some() && [VectorDriver::for_extension(src), dst_driver] != [Some(VectorDriver::Parquet); 2] {
        return convert_whole(src, dst, options);
    }
    if let Some(done) = convert_osm(src, dst, options) {
        return done;
    }
    if !can_convert_stream(src, dst, options) || VectorDriver::for_extension(src) == Some(VectorDriver::OSM) {
        return convert_whole(src, dst, options);
    }
    // A remote FlatGeobuf is read in place, its features as they arrive (from one copy, downloaded
    // once without its index, for outputs that need a profile), unless the conversion is filtered
    // by a rectangle in the layer's CRS that selects a small part of a file with an index: then the
    // features are those `open_vector` reads through it (the index nodes on the way and the
    // features found), translated and written as it does.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    if remote_flatgeobuf(src, &options.open) {
        let t = &options.translate;
        if let Some(bbox) = t.spatial_filter.filter(|_| t.spatial_filter_srs.is_none() && t.src_srs.is_none())
            && !options.open.has_range()
            && options.open.spatial_filter.is_none()
            && crate::drivers::vector::flatgeobuf::remote_index_selects(src, bbox)
        {
            let open = VectorOpenOptions { spatial_filter: Some(bbox), ..options.open.clone() };
            return convert_whole(src, dst, &ConvertOptions { open, ..options.clone() });
        }
    }
    // A remote GeoJSON, GeoJSON text sequence or CSV file is downloaded once and read from the copy,
    // twice or thrice; one that may be STAC is converted whole.
    if remote_text_driver(src).is_some() {
        return match remote_text_copy(src)? {
            Some(copy) => convert(copy.as_str(), dst, options).map_err(|e| crate::dataset::naming_resolved_dataset(e, src, &copy)),
            None => convert_whole(src, dst, options),
        };
    }
    let driver = output_driver(dst, options);
    let chunk = options.chunk_size.max(1);
    let mut readers = open_layers(src, &options.open, chunk)?;
    options.translate.check_layers(readers.len())?;
    // Whole-layer fallback so MultiCurve uniform single-part type inference matches
    // `ops::geometry::singleparts` and `vector_filter::translate_layer`.
    if options.translate.geometry_op == Some(crate::ops::vector_geom::GeometryOp::Singlepart)
        && options.translate.geometry_type.is_none()
        && readers.iter().any(|r| r.layer().geom_type == Some(crate::GeometryType::MultiCurve))
    {
        drop(readers);
        return convert_whole(src, dst, options);
    }
    // `Vertices` expands each coordinate into a Point feature with copied attributes and four
    // provenance fields, so cap input chunk bytes to keep expanded chunks bounded.
    let vertices_scale = if options.translate.geometry_op == Some(crate::ops::vector_geom::GeometryOp::Vertices) { 8 } else { 1 };
    match readers.len() {
        0 => return Err(Error::InvalidArgument("no layers to write".into())),
        1 => {}
        #[cfg(feature = "sqlite")]
        _ if driver == VectorDriver::GPKG => {
            for r in &mut readers {
                r.set_chunk_bytes(AHEAD_CHUNK_BYTES / vertices_scale);
            }
            let mut translators = readers.iter().map(|r| Translator::new(r.layer(), &options.translate)).collect::<Result<Vec<_>>>()?;
            let schemas: Vec<Layer> = translators.iter().map(|t| t.schema().clone()).collect();
            let staged = match prepare_staged_output(dst, driver)? {
                StagedDestination::Direct => None,
                StagedDestination::Staged(s) => Some(s),
                StagedDestination::UnsafeExisting => {
                    drop(readers);
                    return convert_whole(src, dst, options);
                }
            };
            let Some(mut sink) = GpkgLayersSink::create(
                written_path(&staged, dst),
                &schemas,
                options.write.preserve_declared_geometry_type,
                gpkg_fid(&options.write),
            )?
            else {
                drop((readers, staged));
                return convert_whole(src, dst, options);
            };
            let written = (|| {
                for (k, (reader, translator)) in readers.iter_mut().zip(&mut translators).enumerate() {
                    let next =
                        || if translator.is_done() { Ok(None) } else { reader.read_chunk(chunk)?.map(|c| translator.apply(c)).transpose() };
                    write_ahead(next, |c| sink.write(k, &c))?;
                }
                sink.finish()
            })();
            return finish_output(dst, driver, staged, written);
        }
        #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
        _ if matches!(driver, VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT) => {
            for r in &mut readers {
                r.set_chunk_bytes(AHEAD_CHUNK_BYTES / vertices_scale);
                select_early(r, &options.translate)?;
            }
            let mut translators = readers.iter().map(|r| Translator::new(r.layer(), &options.translate)).collect::<Result<Vec<_>>>()?;
            let schemas: Vec<Layer> = translators.iter().map(|t| t.schema().clone()).collect();
            let mut writer = crate::tiles::vector_stream::VectorTileStreamWriter::create(dst, driver, &schemas, &options.write.tiles)?;
            let written = (|| {
                for (k, (reader, translator)) in readers.iter_mut().zip(&mut translators).enumerate() {
                    let next =
                        || if translator.is_done() { Ok(None) } else { reader.read_chunk(chunk)?.map(|c| translator.apply(c)).transpose() };
                    write_ahead(next, |c| writer.write_chunk(k, c))?;
                }
                writer.finish()
            })();
            return written;
        }
        _ => return Err(one_layer_only(driver)),
    }
    let chunk_bytes = (if writes_ahead(driver) { AHEAD_CHUNK_BYTES } else { CHUNK_BYTES }) / vertices_scale;
    let mut reader = readers.remove(0);
    let write = with_list_types(options, reader.list_types());
    // A layer that needs a profile is read again from the source it was opened from (a GML layer
    // without the first pass that found its fields, a remote FlatGeobuf file from its one download),
    // before the selection below narrows it; one that cannot is opened again. A layer that needs no
    // profile is not reopened.
    // Between GeoParquet files, neither: the columns are written as the source stores them. Only a
    // GeoArrow geometry column takes its type from the features.
    #[cfg(feature = "parquet")]
    let stores = driver == VectorDriver::Parquet && options.translate.keeps_rows();
    #[cfg(not(feature = "parquet"))]
    let stores = false;
    let unprofiled = stores && options.write.parquet.geometry_encoding == Default::default();
    let profiled = !(unprofiled && VectorDriver::for_extension(src) == Some(VectorDriver::Parquet))
        && Translator::new(reader.layer(), &options.translate).is_ok_and(|t| profile_first(driver, t.schema(), &options.write));
    let again = if profiled { reader.reopen().and_then(Result::ok) } else { None };
    reader.set_chunk_bytes(chunk_bytes);
    select_early(&mut reader, &options.translate)?;
    let mut translator = Translator::new(reader.layer(), &options.translate)?;
    #[cfg(feature = "parquet")]
    let stored = if stores { store_columns(&mut reader, &translator, options)? } else { None };
    #[cfg(feature = "parquet")]
    if stored.is_some() {
        translator.keep_rows();
    }
    // Features sorted alone, by the writer, are written from their values.
    #[cfg(feature = "parquet")]
    let joins = stores && (stored.is_some() || !options.write.parquet.sort_by_bbox);
    #[cfg(feature = "parquet")]
    let joined = if joins { translator.take_joined_columns() } else { None };
    #[cfg(feature = "parquet")]
    let unprofiled = unprofiled && stored.is_some();
    let profile = if !unprofiled && profile_first(driver, translator.schema(), &options.write) {
        let mut first = match again {
            Some(again) => again,
            None => open_layers(src, &options.open, chunk)?.remove(0),
        };
        first.set_chunk_bytes(chunk_bytes);
        select_early(&mut first, &options.translate)?;
        let mut t = Translator::new(first.layer(), &options.translate)?;
        #[cfg(feature = "parquet")]
        if joined.is_some() {
            t.take_joined_columns();
        }
        let mut p = LayerProfile::new(t.schema());
        while !t.is_done()
            && let Some(c) = first.read_chunk(chunk)?
        {
            p.add(&t.apply(c)?.features);
        }
        Some(p)
    } else {
        None
    };
    let schema = translator.schema().clone();
    #[cfg(feature = "parquet")]
    let mut profile = match &stored {
        Some(stored) => {
            let mut p = profile.unwrap_or_else(|| LayerProfile::new(&schema));
            #[cfg(feature = "vector-ops")]
            if let Some(join) = &options.translate.join {
                let first = p.fields.len() - stored.joined;
                p.fields.splice(first.., join.profile().iter().cloned());
            }
            p.stored = Some(stored.clone());
            Some(p)
        }
        None => profile,
    };
    #[cfg(feature = "parquet")]
    if joined.is_some() {
        profile.get_or_insert_with(|| LayerProfile::new(&schema)).joined = joined;
    }
    // Sorted here, with the stored columns: the writer would sort the features alone.
    #[cfg(feature = "parquet")]
    let mut write = write;
    #[cfg(feature = "parquet")]
    let by_bbox = stored.is_some() && std::mem::take(&mut write.parquet.sort_by_bbox);
    #[cfg(not(feature = "parquet"))]
    let by_bbox = false;
    let sort = if by_bbox { Some(crate::ops::vector_geom::SortMethod::Hilbert) } else { options.sort };
    let mut next = move || {
        if translator.is_done() {
            return Ok(None);
        }
        let Some(c) = reader.read_chunk(chunk)? else { return Ok(None) };
        // The chunks before this one are written.
        #[cfg(feature = "parquet")]
        if let (Some(stored), Some(f), None) = (&stored, c.features.first(), sort) {
            stored.drop_before(f.fid);
        }
        translator.apply(c).map(Some)
    };
    let written = if let Some(method) = sort {
        let mut features = Vec::new();
        #[cfg(feature = "parquet")]
        let mut stored = profile.as_mut().and_then(|p| p.stored.as_mut()).filter(|_| by_bbox);
        #[cfg(feature = "parquet")]
        let mut held = 0usize;
        while let Some(c) = next()? {
            #[cfg(feature = "parquet")]
            if let Some(stored) = &mut stored {
                // As `WholeSink::hold`, the columns counted twice as the text of a feature is.
                held = c.features.iter().map(held_bytes).fold(held, usize::saturating_add);
                let count = features.len() + c.features.len();
                check_held(held.saturating_add(stored.bytes().saturating_mul(2)), count, crate::usable_memory())?;
                if options.write.parquet.geometry_encoding == Default::default() {
                    for g in c.features.iter().filter_map(|f| f.geometry.as_ref()) {
                        options.write.parquet.add_listed_type(&mut stored.type_names, g);
                    }
                }
            }
            features.extend(c.features);
        }
        drop(next);
        #[cfg(feature = "parquet")]
        if let Some(stored) = profile.as_mut().and_then(|p| p.stored.as_mut()) {
            let can_sort = stored.write_in_any_order()?;
            if can_sort && by_bbox {
                check_held(held.saturating_add(stored.bytes().saturating_mul(2)), features.len(), crate::usable_memory())?;
            }
            if !can_sort {
                drop(features);
                drop(profile);
                return convert_whole(src, dst, options);
            }
        }
        let mut sorted = crate::ops::vector_geom::sorted(features, method).peekable();
        let next = || {
            Ok(sorted.peek().is_some().then(|| {
                let mut c = schema.clone();
                c.features = sorted.by_ref().take(chunk).collect();
                c
            }))
        };
        write_layer(dst, driver, &schema, profile.as_ref(), &write, next)?
    } else {
        write_layer(dst, driver, &schema, profile.as_ref(), &write, next)?
    };
    if written {
        return Ok(());
    }
    convert_whole(src, dst, options)
}

/// The write options with the list types of the source's layer, which the GeoParquet writer cannot
/// tell from other JSON text: not those of the fields left out, whose names others can take.
fn with_list_types(options: &ConvertOptions, lists: &BTreeMap<String, OgrType>) -> VectorWriteOptions {
    let mut write = options.write.clone();
    if write.parquet.list_types.is_empty() {
        write.parquet.list_types = lists.clone();
        if let Some(select) = &options.translate.select {
            write.parquet.list_types.retain(|name, _| select.iter().any(|s| s.trim().eq_ignore_ascii_case(name)));
        }
    }
    write
}

/// Whether the writer takes its chunks from a thread that reads the next one meanwhile.
fn writes_ahead(driver: VectorDriver) -> bool {
    matches!(driver, VectorDriver::GPKG | VectorDriver::FlatGeobuf | VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT)
}

/// Writes the chunks `next` gives, until it gives `None`, to a new dataset `dst` of one layer with
/// the fields, geometry type and CRS of `schema`. `profile` is that of all the features, for a
/// driver that needs one ([`profile_first`]). A write that fails leaves no output, or the file that
/// was there. `false`, with nothing read or written, when a file there could not be kept: the
/// caller then makes sure of the features before it writes.
pub(crate) fn write_layer(
    dst: &str,
    driver: VectorDriver,
    schema: &Layer,
    profile: Option<&LayerProfile>,
    options: &VectorWriteOptions,
    mut next: impl FnMut() -> Result<Option<Layer>> + Send,
) -> Result<bool> {
    let staged = match prepare_staged_output(dst, driver)? {
        StagedDestination::Direct => None,
        StagedDestination::Staged(s) => Some(s),
        StagedDestination::UnsafeExisting => return Ok(false),
    };
    let write = staged_options(&staged, dst, driver, options);
    let mut writer = FeatureWriter::create(written_path(&staged, dst), schema, profile, &write)?;
    let has_output = writer.sink.has_output();
    let written = (|| {
        if writes_ahead(driver) {
            write_ahead(next, |c| writer.write_owned(c))?;
        } else {
            while let Some(c) = next()? {
                writer.write_owned(c)?;
            }
        }
        writer.finish()
    })();
    #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
    if matches!(driver, VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT) {
        return written.map(|()| true);
    }
    if staged.is_none() && (!has_output || driver == VectorDriver::FlatGeobuf) {
        // Buffered writers own their whole-write errors; FlatGeobuf publishes a staged file.
        return written.map(|()| true);
    }
    finish_output(dst, driver, staged, written).map(|()| true)
}

/// Writes the chunks `next` gives with `write` until `next` gives `None`: the next chunk is read
/// on another thread while one is written (in turn on WebAssembly), so that writing, often
/// serial, does not keep the threads reading idle. At most one chunk waits to be written.
pub(crate) fn write_ahead(
    mut next: impl FnMut() -> Result<Option<Layer>> + Send,
    mut write: impl FnMut(Layer) -> Result<()>,
) -> Result<()> {
    #[cfg(target_family = "wasm")]
    {
        while let Some(c) = next()? {
            write(c)?;
        }
        Ok(())
    }
    #[cfg(not(target_family = "wasm"))]
    std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let settings = crate::par::CallerSettings::capture();
        s.spawn(move || {
            loop {
                // Warnings are kept per thread: the caller's takes those of the reading.
                let (c, warnings) = crate::warnings::capture(|| settings.run(&mut next));
                let end = !matches!(c, Ok(Some(_)));
                // The receiver is gone when writing failed.
                if tx.send((c, warnings)).is_err() || end {
                    return;
                }
            }
        });
        loop {
            let (c, warnings) = rx.recv().map_err(|_| Error::InvalidData("the chunk reader stopped".into()))?;
            warnings.into_iter().for_each(crate::warnings::warn);
            match c? {
                Some(c) => write(c)?,
                None => return Ok(()),
            }
        }
    })
}

fn convert_whole(src: &str, dst: &str, options: &ConvertOptions) -> Result<()> {
    let ds = crate::open_vector(src, &options.open)?;
    // A KML or KMZ output holds the shared styles; elsewhere each feature gets its style.
    let output = options.write.driver.or_else(|| crate::formats::VectorDriver::for_extension(dst));
    if output.is_some_and(|d| d.holds_style_table()) {
        let write = crate::VectorWriteOptions { style_table: ds.style_table, ..options.write.clone() };
        let layers = sorted_layers(crate::ops::vector_filter::translate_owned(ds.layers, &options.translate)?, options);
        return write_vector_with_mode(&layers, dst, &write, options.mode);
    }
    let (layers, lists) = translate_dataset(ds, &options.translate)?;
    let layers = sorted_layers(layers, options);
    let write = with_list_types(options, &lists);
    write_vector_with_mode(&layers, dst, &write, options.mode)
}

/// `layers`, their features in the order of [`ConvertOptions::sort`].
fn sorted_layers(mut layers: Vec<crate::Layer>, options: &ConvertOptions) -> Vec<crate::Layer> {
    if let Some(method) = options.sort {
        for l in &mut layers {
            l.features = crate::ops::vector_geom::sorted(std::mem::take(&mut l.features), method).collect();
        }
    }
    layers
}

/// The layers `options` make of a dataset read whole, their style references resolved, and the
/// list types to write them with (`ParquetOptions::list_types`): those all the layers agree on.
///
/// # Errors
///
/// As [`crate::ops::vector_filter::translate_owned`].
pub fn translate_dataset(
    mut ds: crate::VectorDataset,
    options: &VectorTranslateOptions,
) -> Result<(Vec<crate::Layer>, BTreeMap<String, OgrType>)> {
    let source_names: Vec<String> = ds.layers.iter().map(|l| l.name.clone()).collect();
    let source_lists = std::mem::take(&mut ds.list_types);
    let layers = crate::ops::vector_filter::translate_owned(ds.into_resolved_layers(), options)?;
    // An SQL statement can give the name of a list field to other values.
    let lists = if options.sql.is_none() { combined_list_types(&layers, &source_names, &source_lists) } else { BTreeMap::new() };
    Ok((layers, lists))
}

/// List types agreed on by every translated layer of a dataset: for a single layer, its own; for
/// several layers (such as a multi-layer GML source appended to a single-layer GeoParquet file),
/// only fields whose normalized list type is consistent across every layer carrying non-empty
/// values (resolved with the same field lookup as append).
fn combined_list_types(
    layers: &[crate::Layer],
    source_names: &[String],
    source_lists: &BTreeMap<String, BTreeMap<String, OgrType>>,
) -> BTreeMap<String, OgrType> {
    if layers.len() <= 1 {
        return source_names.first().and_then(|name| source_lists.get(name)).cloned().unwrap_or_default();
    }
    let mut combined = BTreeMap::new();
    for source_name in source_names {
        let Some(types) = source_lists.get(source_name) else { continue };
        for (name, &t) in types {
            if combined.contains_key(name) {
                continue;
            }
            let Some(want) = crate::ops::vector_filter::normalize_parquet_list_type(t) else { continue };
            let mut exact = true;
            let consistent = layers.iter().zip(source_names).all(|(other, other_source)| {
                let Some(i) = crate::ops::sql::field_index(&other.schema, name) else { return true };
                let other_name = &other.schema.fields()[i].name;
                let raw = source_lists.get(other_source).and_then(|m| m.get(other_name)).copied();
                if raw.and_then(crate::ops::vector_filter::normalize_parquet_list_type) == Some(want) {
                    if raw != Some(t) {
                        exact = false;
                    }
                    true
                } else {
                    other.features.iter().all(|f| f.attributes.get(i).is_none_or(crate::ops::vector_filter::is_null_or_empty_list))
                }
            });
            if consistent {
                combined.insert(name.clone(), if exact { t } else { want });
            }
        }
    }
    combined
}

fn output_driver(dst: &str, options: &ConvertOptions) -> VectorDriver {
    options.write.driver.or_else(|| VectorDriver::for_extension(dst)).unwrap_or(VectorDriver::GeoJSON)
}

fn one_layer_only(driver: VectorDriver) -> Error {
    Error::InvalidArgument(format!("the {} format holds one layer: choose a layer, or write a GeoPackage", driver.name()))
}

fn is_staged_single_file(driver: VectorDriver) -> bool {
    matches!(driver, VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq | VectorDriver::CSV | VectorDriver::GPKG | VectorDriver::Parquet)
}

/// Whether an output can be written again from its start: not a pipe or a device.
pub(crate) fn can_start_over(dst: &str) -> bool {
    let crate::vfs::Location::Local(local) = crate::vfs::Location::parse(dst) else { return true };
    std::fs::metadata(local).map_or(true, |m| m.is_file())
}

enum StagedDestination {
    Direct,
    Staged(Staged),
    UnsafeExisting,
}

/// Prepares staging for a single-file output that already exists. If an existing non-empty local
/// file cannot be staged (for example, a hard-linked file, owner mismatch, or non-writable parent
/// directory), returns [`StagedDestination::UnsafeExisting`] so the caller can fall back to
/// whole-layer conversion and complete validation before touching `dst`.
fn prepare_staged_output(dst: &str, driver: VectorDriver) -> Result<StagedDestination> {
    if !is_staged_single_file(driver) {
        return Ok(StagedDestination::Direct);
    }
    if let Some(staged) = stage_existing(dst)? {
        return Ok(StagedDestination::Staged(staged));
    }
    let existing_non_empty = matches!(
        crate::vfs::Location::parse(dst),
        crate::vfs::Location::Local(local) if std::fs::metadata(&local).is_ok_and(|m| m.is_file() && m.len() > 0)
    );
    if existing_non_empty { Ok(StagedDestination::UnsafeExisting) } else { Ok(StagedDestination::Direct) }
}

/// A layer written to a file in chunks, by an operation that finishes its features one after another
/// and whose features are all alike: their geometry type, their dimensions and the types of their
/// values are those of the first chunk, which stands for the profile ([`needs_profile`]) of all. An
/// integer past 32 bits after a first chunk without one is refused where the columns declared from
/// that chunk may not hold it (GeoParquet, Shapefile).
pub(crate) struct ChunkedOutput<'a> {
    dst: &'a str,
    driver: VectorDriver,
    staged: Option<Staged>,
    write: VectorWriteOptions,
}

impl<'a> ChunkedOutput<'a> {
    /// `None` when the layer must be written whole: by its format or options, or because a write
    /// that fails partway would lose what is at `dst`. Vector tiles are always written whole.
    pub(crate) fn new(dst: &'a str, options: &VectorWriteOptions) -> Result<Option<Self>> {
        let Some(driver) = options.driver.or_else(|| VectorDriver::for_extension(dst)) else { return Ok(None) };
        let staged_by_writer = driver == VectorDriver::FlatGeobuf;
        let shapefile = driver == VectorDriver::Shapefile;
        let sorted = driver == VectorDriver::Parquet && options.parquet.sort_by_bbox;
        if options.preserve_fid || sorted || !can_write_stream(driver) || !(staged_by_writer || shapefile || is_staged_single_file(driver))
        {
            return Ok(None);
        }
        crate::dataset::ensure_vector_output(dst, Some(driver))?;
        crate::dataset::ensure_vector_options_apply(options, Some(driver))?;
        if let crate::vfs::Location::Local(local) = crate::vfs::Location::parse(dst) {
            let existing = |path: &std::path::Path| std::fs::metadata(path).ok();
            // A pipe or a device cannot be removed or written again from its start.
            if existing(&local).is_some_and(|m| !m.is_file()) || shapefile && shapefile::any_component_exists(dst) {
                return Ok(None);
            }
        }
        let staged = match prepare_staged_output(dst, driver)? {
            StagedDestination::Direct => None,
            StagedDestination::Staged(s) => Some(s),
            StagedDestination::UnsafeExisting => return Ok(None),
        };
        let write = VectorWriteOptions { driver: Some(driver), ..staged_options(&staged, dst, driver, options) };
        Ok(Some(Self { dst, driver, staged, write }))
    }

    /// Writes the chunks `produce` passes to its callback, to a layer of the fields, geometry type
    /// and CRS of `schema`. `produce` runs on another thread, ahead of the
    /// writing by a chunk (on WebAssembly, on the caller's thread). The output is created with the first chunk, so a failure before it
    /// leaves none, and a later one removes it; a file already there is replaced only once the new
    /// one is complete.
    pub(crate) fn write(
        self,
        schema: &Layer,
        produce: impl FnOnce(&mut dyn FnMut(Vec<Feature>) -> Result<()>) -> Result<()> + Send,
    ) -> Result<()> {
        let Self { dst, driver, staged, write } = self;
        let path = written_path(&staged, dst);
        let mut writer: Option<FeatureWriter> = None;
        let mut has_output = false;
        let beyond_int32 = |chunk: &Layer| {
            let mut values = chunk.features.iter().flat_map(|f| &f.attributes);
            values.any(|v| matches!(v, FieldValue::Integer(x) if i32::try_from(*x).is_err()))
        };
        let mut narrow = false;
        // The other writers need no profile, or gather their own as they write (GeoPackage).
        let profiled = profile_first(driver, schema, &write);
        let mut create = |chunk: &Layer| -> Result<FeatureWriter> {
            let profile = profiled.then(|| LayerProfile::of(chunk));
            // A Shapefile is several files, some of which are there when creating another fails.
            has_output = driver == VectorDriver::Shapefile;
            let writer = FeatureWriter::create(path, schema, profile.as_ref(), &write)?;
            has_output = writer.sink.has_output();
            Ok(writer)
        };
        let mut push = |features: Vec<Feature>| -> Result<()> {
            let mut chunk = schema_of(schema);
            chunk.features = features;
            let w = match &mut writer {
                Some(_) if narrow && beyond_int32(&chunk) => {
                    return Err(Error::ResourceLimit("an integer past 32 bits comes after the output's columns were declared".into()));
                }
                Some(w) => w,
                None => {
                    // CSV columns have no width.
                    narrow = profiled && driver != VectorDriver::CSV && !beyond_int32(&chunk);
                    writer.insert(create(&chunk)?)
                }
            };
            w.write_owned(chunk)
        };
        #[cfg(target_family = "wasm")]
        let pushed = produce(&mut push);
        #[cfg(not(target_family = "wasm"))]
        let pushed = std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            let settings = crate::par::CallerSettings::capture();
            let producer = s.spawn(move || {
                let mut send = |features| tx.send(features).map_err(|_| Error::InvalidData("the feature writer stopped".into()));
                settings.run(|| produce(&mut send))
            });
            // Writing that fails drops the receiver, which stops the producer.
            for features in rx {
                push(features)?;
            }
            producer.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        let written = pushed.and_then(|()| match writer {
            Some(w) => w.finish(),
            None => create(&schema_of(schema))?.finish(),
        });
        if staged.is_none() && (!has_output || driver == VectorDriver::FlatGeobuf) {
            // Nothing was created, or the writer stages the file itself.
            return written;
        }
        finish_output(dst, driver, staged, written)
    }
}

/// Where a conversion to `dst` writes: the staged file, when there is one.
fn written_path<'a>(staged: &'a Option<Staged>, dst: &'a str) -> &'a str {
    staged.as_ref().and_then(|s| s.path().to_str()).unwrap_or(dst)
}

/// The write options of a conversion whose output is at the staged file, which names neither the
/// driver nor a `.tsv`'s separator.
fn staged_options(staged: &Option<Staged>, dst: &str, driver: VectorDriver, options: &VectorWriteOptions) -> VectorWriteOptions {
    if staged.is_none() {
        return options.clone();
    }
    VectorWriteOptions { driver: Some(driver), csv: csv::file_options(dst, &options.csv), ..options.clone() }
}

/// Ends a streamed write to `dst`: a staged file is renamed over it when the write succeeded and
/// removed when it failed, leaving what was there; otherwise a conversion that fails partway
/// leaves no truncated output behind (one that fails before the output is created leaves what
/// was there).
fn finish_output(dst: &str, driver: VectorDriver, staged: Option<Staged>, written: Result<()>) -> Result<()> {
    match staged {
        Some(staged) => written.and_then(|()| staged.persist().map_err(|e| replace_failed(dst, e))),
        // A failed upload leaves the object that was there.
        None if crate::vsi::Node::writable_prefix(dst).is_some() => written,
        None => remove_on_error(dst, driver, written),
    }
}

/// A conversion that fails partway leaves no truncated output behind (one that fails before the
/// output is created leaves what was there). Non-regular files (such as symlinks like
/// `/dev/stdout`, pipes, or devices) are never unlinked.
fn remove_on_error(dst: &str, driver: VectorDriver, written: Result<()>) -> Result<()> {
    if written.is_err() {
        let remove = |p: &std::path::Path| {
            if std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) {
                let _ = std::fs::remove_file(p);
            }
        };
        let path = if driver == VectorDriver::Shapefile { shapefile::output_path(dst) } else { dst.into() };
        remove(&path);
        if driver == VectorDriver::Shapefile {
            for ext in ["shx", "dbf", "prj", "cpg"] {
                remove(&path.with_extension(ext));
            }
        }
    }
    written
}

/// Converts an OpenStreetMap PBF file sorted by type then id a block at a time (see
/// [`read_sorted_pbf`](crate::drivers::vector::osm::read_sorted_pbf)). `None` for other inputs
/// and outputs, which are converted whole.
fn convert_osm(src: &str, dst: &str, options: &ConvertOptions) -> Option<Result<()>> {
    #[cfg(not(all(feature = "osm", not(target_family = "wasm"))))]
    {
        let _ = (src, dst, options);
        None
    }
    #[cfg(all(feature = "osm", not(target_family = "wasm")))]
    {
        let local = crate::vfs::Location::parse(src).is_local();
        if options.translate.sql.is_some()
            || options.open.has_range()
            || VectorDriver::for_extension(src) != Some(VectorDriver::OSM)
            || !local
            || !can_write_stream(output_driver(dst, options))
            || same_dataset(src, dst, output_driver(dst, options))
        {
            return None;
        }
        let mut file = match File::open(src) {
            Ok(f) => f,
            Err(e) => return Some(Err(e.into())),
        };
        // Other files (unsorted, or not OpenStreetMap: vector tiles are `.pbf` files too) are
        // converted whole, as are files not sorted as their header says (the partial output
        // removed).
        if !crate::drivers::vector::osm::is_sorted_pbf(&mut file) {
            return None;
        }
        match convert_sorted_osm(&mut file, src, dst, options) {
            Err(e) if crate::drivers::vector::osm::is_unsorted(&e) => None,
            r => Some(r),
        }
    }
}

#[cfg(all(feature = "osm", not(target_family = "wasm")))]
#[cfg_attr(not(feature = "sqlite"), allow(unused_variables))]
fn convert_sorted_osm(data: &mut File, src: &str, dst: &str, options: &ConvertOptions) -> Result<()> {
    use crate::drivers::vector::osm;
    let driver = output_driver(dst, options);
    let schemas = osm::layer_schemas();
    // The layers asked for, as `open_vector` selects them.
    let names: Vec<&str> = schemas.iter().map(|layer| layer.name.as_str()).collect();
    let selected: Vec<usize> = crate::dataset::layer_selection(&options.open.layers, &names, Some(src), false)?
        .into_iter()
        .enumerate()
        .filter_map(|(index, keep)| keep.then_some(index))
        .collect();
    options.translate.check_layers(selected.len())?;
    let mut wanted = [false; 5];
    for &i in &selected {
        wanted[i] = true;
    }
    let chunk_of = |l: usize, features: Vec<Feature>| {
        let mut c = schema_of(&schemas[l]);
        c.features = features;
        c
    };
    let mut translators = selected.iter().map(|&i| Translator::new(&schemas[i], &options.translate)).collect::<Result<Vec<_>>>()?;
    #[cfg(feature = "sqlite")]
    if driver == VectorDriver::GPKG {
        let out: Vec<Layer> = translators.iter().map(|t| t.schema().clone()).collect();
        let staged = match prepare_staged_output(dst, driver)? {
            StagedDestination::Direct => None,
            StagedDestination::Staged(s) => Some(s),
            StagedDestination::UnsafeExisting => return convert_whole(src, dst, options),
        };
        let Some(mut sink) = GpkgLayersSink::create(
            written_path(&staged, dst),
            &out,
            options.write.preserve_declared_geometry_type,
            gpkg_fid(&options.write),
        )?
        else {
            drop(staged);
            return convert_whole(src, dst, options);
        };
        let written = (|| {
            osm::read_sorted_pbf(data, wanted, &mut |l, features| {
                let Some(k) = selected.iter().position(|&s| s == l) else { return Ok(()) };
                if translators[k].is_done() {
                    return Ok(());
                }
                let c = translators[k].apply(chunk_of(l, features))?;
                sink.write(k, &c)
            })?;
            sink.finish()
        })();
        return finish_output(dst, driver, staged, written);
    }
    #[cfg(all(feature = "tiles", not(target_family = "wasm")))]
    if matches!(driver, VectorDriver::PMTiles | VectorDriver::MBTiles | VectorDriver::MVT) {
        let out: Vec<Layer> = translators.iter().map(|t| t.schema().clone()).collect();
        let mut writer = crate::tiles::vector_stream::VectorTileStreamWriter::create(dst, driver, &out, &options.write.tiles)?;
        let written = (|| {
            osm::read_sorted_pbf(data, wanted, &mut |l, features| {
                let Some(k) = selected.iter().position(|&s| s == l) else { return Ok(()) };
                if translators[k].is_done() {
                    return Ok(());
                }
                let c = translators[k].apply(chunk_of(l, features))?;
                writer.write_chunk(k, c)
            })?;
            writer.finish()
        })();
        return written;
    }
    let [l] = selected[..] else { return Err(one_layer_only(driver)) };
    let profile = if profile_first(driver, translators[0].schema(), &options.write) {
        let mut t = Translator::new(&schemas[l], &options.translate)?;
        let mut p = LayerProfile::new(t.schema());
        osm::read_sorted_pbf(data, wanted, &mut |_, features| {
            if !t.is_done() {
                p.add(&t.apply(chunk_of(l, features))?.features);
            }
            Ok(())
        })?;
        Some(p)
    } else {
        None
    };
    let translator = &mut translators[0];
    let staged = match prepare_staged_output(dst, driver)? {
        StagedDestination::Direct => None,
        StagedDestination::Staged(s) => Some(s),
        StagedDestination::UnsafeExisting => return convert_whole(src, dst, options),
    };
    let write = staged_options(&staged, dst, driver, &options.write);
    let mut writer = FeatureWriter::create(written_path(&staged, dst), translator.schema(), profile.as_ref(), &write)?;
    let has_output = writer.sink.has_output();
    let written = (|| {
        osm::read_sorted_pbf(data, wanted, &mut |_, features| {
            if translator.is_done() {
                return Ok(());
            }
            writer.write_owned(translator.apply(chunk_of(l, features))?)
        })?;
        writer.finish()
    })();
    if staged.is_none() && (!has_output || driver == VectorDriver::FlatGeobuf) {
        // Buffered writers own their whole-write errors; FlatGeobuf publishes a staged file.
        return written;
    }
    finish_output(dst, driver, staged, written)
}

#[cfg(test)]
pub(crate) mod tests;
