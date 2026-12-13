//! Vector layers read as streams: `open_stream` and the `FeatureStream` class.

use crate::Detach;
use crate::vector::PyLayer;
use crate::{PyResultExt, crs_string, invalid};
use arrow_array::ffi_stream::FFI_ArrowArrayStream;
use arrow_array::{RecordBatch, RecordBatchIterator, RecordBatchReader};
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict};
use std::sync::Mutex;
use terrio::VectorOpenOptions;
use terrio::crs::SpatialRef;
use terrio::stream::{ArrowStream, FeatureReader};

/// Registers the functions and classes in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyFeatureStream>()?;
    m.add_function(wrap_pyfunction!(open_stream, m)?)?;
    Ok(())
}

/// A vector layer read as a stream: its features come a chunk at a time, so that layers larger
/// than memory can be read, filtered and converted.
///
/// Iterating gives `Layer` chunks of at most `batch_size` features. The stream also exports
/// Arrow record batches through the Arrow PyCapsule interface (`__arrow_c_stream__`), read as
/// the consumer asks for them: `pyarrow.RecordBatchReader.from_stream(stream)`.
#[pyclass(module = "terrio", name = "FeatureStream")]
pub struct PyFeatureStream {
    reader: Mutex<Option<FeatureReader>>,
    layer: terrio::Layer,
    path: String,
    options: VectorOpenOptions,
    columns: Option<Vec<String>>,
    batch_size: usize,
    started: bool,
    /// A GeoParquet file with a bbox: its reader, which chooses the rows when it opens, is opened
    /// when features are read, not for the Arrow export, which reads the file itself.
    deferred: bool,
}

impl PyFeatureStream {
    fn take(&mut self, py: Python<'_>) -> PyResult<FeatureReader> {
        self.open_deferred(py)?;
        self.reader.lock().map_err(|_| invalid("the stream is in use"))?.take().ok_or_else(|| invalid("the stream has been consumed"))
    }

    /// Opens the reader of a deferred stream, once.
    fn open_deferred(&mut self, py: Python<'_>) -> PyResult<()> {
        if !self.deferred {
            return Ok(());
        }
        let (path, options, name, columns, batch_size) = (&self.path, &self.options, &self.layer.name, &self.columns, self.batch_size);
        let reader = crate::with_warnings(py, || open_reader(path, options, Some(name), columns.as_deref(), batch_size))?;
        *self.reader.lock().map_err(|_| invalid("the stream is in use"))? = Some(reader);
        self.deferred = false;
        Ok(())
    }
}

/// Opens a layer with its fields `columns` (all by default).
fn open_reader(
    path: &str,
    options: &VectorOpenOptions,
    layer: Option<&str>,
    columns: Option<&[String]>,
    batch_size: usize,
) -> terrio::Result<FeatureReader> {
    // A local OpenStreetMap PBF file opens only the layer named, which it decodes alone, and
    // refuses a name not among its layers before reading it. Its layer names are lowercase: a name
    // in another case is tried in lowercase, as `pick` matches names, and a name matching neither
    // gets the selection's error, which `pick` gives too. Other sources open every layer.
    let osm = terrio::vfs::Location::parse(path).is_local()
        && std::path::Path::new(path).is_file()
        && path.to_ascii_lowercase().ends_with(".osm.pbf");
    let readers = match layer.filter(|_| osm) {
        Some(name) => {
            let open = |name: &str| {
                let only = VectorOpenOptions { layers: vec![name.to_string()], ..options.clone() };
                terrio::stream::open_layers(path, &only, batch_size)
            };
            let lower = name.to_ascii_lowercase();
            match open(name) {
                Err(refused @ terrio::Error::InvalidArgument(_)) if lower != name => match open(&lower) {
                    Err(terrio::Error::InvalidArgument(_)) => return Err(refused),
                    readers => readers?,
                },
                readers => readers?,
            }
        }
        None => terrio::stream::open_layers(path, options, batch_size)?,
    };
    let reader = pick(readers, layer)?;
    match columns {
        Some(columns) => reader.select_fields(columns, batch_size),
        None => Ok(reader),
    }
}

/// Opens a layer of the reader's dataset.
fn pick(readers: Vec<FeatureReader>, layer: Option<&str>) -> terrio::Result<FeatureReader> {
    let mut readers = readers;
    let i = match layer {
        Some(name) => readers.iter().position(|r| r.layer().name.eq_ignore_ascii_case(name)).ok_or_else(|| {
            let names: Vec<&str> = readers.iter().map(|r| r.layer().name.as_str()).collect();
            terrio::Error::InvalidArgument(format!("no layer named {name} (layers: {})", names.join(", ")))
        })?,
        None if readers.is_empty() => return Err(terrio::Error::InvalidArgument("the dataset has no vector layers".into())),
        None => 0,
    };
    Ok(readers.swap_remove(i))
}

/// Opens a vector layer as a stream of features.
///
/// GeoPackage, FlatGeobuf, GeoParquet, Shapefile, GeoJSON, GeoJSON text sequences
/// (`.geojsonl`), CSV and GML files are read a chunk at a time, in bounded memory (GeoJSON, CSV
/// and GML files are read twice: first to infer the fields, as GDAL does); other formats are
/// read whole and handed out in chunks.
/// A GeoParquet bbox filter is opened when features are first read, so read errors can surface
/// from iteration or `read_all()` instead of this call. A failed open can be retried.
///
/// Args:
///     path: The dataset's path or URL.
///     layer: The layer's name. By default, the first layer.
///     batch_size: The most features in a chunk.
///     bbox: Only the features whose bounding box intersects this rectangle
///         `(min_x, min_y, max_x, max_y)`, in the layer's CRS, found through the R-tree of a
///         GeoPackage and the bounding boxes of a GeoParquet file, and by the features' bounding
///         boxes in a FlatGeobuf file (other formats are not filtered).
///     columns: Only these fields, by name (the geometry is always read). A struct column of a
///         GeoParquet file is named as a whole: its members, `name.member` in the chunks.
///     options: Driver open options by their GDAL names, as for `open_vector` (for example
///         `{"ENCODING": "UTF-8"}` for Shapefiles).
///
/// Returns:
///     FeatureStream: The stream.
///
/// Raises:
///     InvalidArgumentError: If the dataset has no such layer, or an open option is unknown or invalid.
///     TerrioIOError: If opening the dataset fails. Deferred GeoParquet reads can raise this
///         when iteration or `read_all()` first opens the filtered reader.
#[pyfunction]
#[pyo3(signature = (path, layer=None, *, batch_size=65536, bbox=None, columns=None, options=None))]
fn open_stream(
    py: Python<'_>,
    path: &str,
    layer: Option<&str>,
    batch_size: usize,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<Vec<String>>,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyFeatureStream> {
    if batch_size == 0 {
        return Err(invalid("batch_size must be positive"));
    }
    let mut open = VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
    crate::ops::set_open_options(&mut open, options)?;
    let options = open;
    // A GeoParquet file's bbox filter reads its geometries when the reader opens: here only the
    // layer is needed, from a reader without the filter.
    let location = terrio::vfs::Location::parse(path);
    let native = (location.is_local() && std::path::Path::new(path).is_file())
        || matches!(location, terrio::vfs::Location::Url(_) | terrio::vfs::Location::S3 { .. });
    // Whole-read fallbacks, including archives, must retain their filtered features.
    let deferred = bbox.is_some() && is_geoparquet(path) && native;
    let probe = if deferred { VectorOpenOptions { spatial_filter: None, ..options.clone() } } else { options.clone() };
    let reader = crate::with_warnings(py, || open_reader(path, &probe, layer, columns.as_deref(), batch_size))?;
    let layer = reader.layer().clone();
    let reader = Mutex::new((!deferred).then_some(reader));
    Ok(PyFeatureStream { reader, layer, path: path.to_string(), options, columns, batch_size, started: false, deferred })
}

/// Whether a stream's path names a GeoParquet file, which its Arrow export reads natively.
fn is_geoparquet(path: &str) -> bool {
    let name = terrio::vfs::Location::parse(path).file_name();
    terrio::formats::VectorDriver::for_extension(&name) == Some(terrio::formats::VectorDriver::Parquet)
}

#[pymethods]
impl PyFeatureStream {
    /// The layer name.
    #[getter]
    fn name(&self) -> &str {
        &self.layer.name
    }

    /// The CRS: `EPSG:xxxx` when the code is known, otherwise WKT; `None` when unknown.
    #[getter]
    fn crs(&self) -> Option<String> {
        crs_string(&SpatialRef::from_layer(&self.layer))
    }

    /// The declared geometry type (`Point`, `MultiPolygon`...), or `Unknown`.
    #[getter]
    fn geometry_type(&self) -> String {
        self.layer.geom_type.map_or("Unknown".to_string(), |t| t.as_str().to_string())
    }

    /// The fields: names mapped to their types (`Integer`, `Real`, `String`...).
    #[getter]
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        for f in self.layer.schema.fields() {
            d.set_item(&f.name, f.field_type.as_str())?;
        }
        Ok(d)
    }

    /// The most features in a chunk.
    #[getter]
    fn batch_size(&self) -> usize {
        self.batch_size
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<PyLayer>> {
        self.open_deferred(py)?;
        let mut guard = self.reader.lock().map_err(|_| invalid("the stream is in use"))?;
        let Some(reader) = guard.as_mut() else { return Ok(None) };
        self.started = true;
        let n = self.batch_size;
        let chunk = py.detach_result(|| reader.read_chunk(n)).py()?;
        Ok(chunk.map(PyLayer::from))
    }

    /// Reads the remaining features into a layer.
    ///
    /// Returns:
    ///     Layer: The features not yet read.
    fn read_all(&mut self, py: Python<'_>) -> PyResult<PyLayer> {
        let reader = self.take(py)?;
        self.started = true;
        Ok(PyLayer::from(py.detach_result(|| reader.read_all()).py()?))
    }

    fn __repr__(&self) -> String {
        format!("<terrio.FeatureStream {:?} ({} fields, batches of {})>", self.layer.name, self.layer.schema.len(), self.batch_size)
    }

    /// Exports the stream as an Arrow C stream of record batches, with WKB geometries (the
    /// Arrow PyCapsule interface), read as the consumer asks for them. The stream is consumed.
    ///
    /// A GeoParquet file hands out the record batches it holds, as GDAL's Arrow stream does:
    /// the columns keep their Arrow types (structs and lists included), the geometry columns are
    /// tagged as GeoArrow extension types with their CRS, and the bounding-box covering column is
    /// left out. Its row groups are decoded in parallel, a window at a time; a URL is read by
    /// range requests. Other formats give the schema `Layer.to_arrow()` gives; a layer with date
    /// fields is read twice, once to choose their Arrow types (a remote FlatGeobuf file without a
    /// bbox is downloaded once).
    ///
    /// Args:
    ///     requested_schema: A schema capsule the consumer would like. Ignored.
    ///
    /// Returns:
    ///     PyCapsule: An `arrow_array_stream` capsule.
    ///
    /// Raises:
    ///     InvalidArgumentError: If features have already been read from the stream.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(&mut self, py: Python<'py>, requested_schema: Option<Bound<'py, PyAny>>) -> PyResult<Bound<'py, PyCapsule>> {
        let _ = requested_schema;
        if self.started {
            return Err(invalid("features have been read from the stream: open it again to export it"));
        }
        if is_geoparquet(&self.path) {
            // The file is read again below: a reader opened for the stream is only consumed, and
            // a deferred one is never opened.
            if !std::mem::take(&mut self.deferred) {
                drop(self.take(py)?);
            }
            self.started = true;
            let options = terrio::arrow::GeoParquetReadOptions {
                columns: self.columns.clone(),
                bbox: self.options.spatial_filter,
                batch_size: self.batch_size,
            };
            let batches = py.detach_result(|| terrio::arrow::open_geoparquet(&self.path, &options)).py()?;
            let schema = crate::arrow::validated_geoparquet_schema(py, &batches.schema())?;
            let batch_schema = schema.clone();
            let batches = batches.map(move |batch| {
                let batch = batch?;
                RecordBatch::try_new(batch_schema.clone(), batch.columns().to_vec())
            });
            let reader = RecordBatchIterator::new(batches, schema);
            let ffi = FFI_ArrowArrayStream::new(Box::new(reader));
            return PyCapsule::new_with_value(py, ffi, c"arrow_array_stream");
        }
        let reader = self.take(py)?;
        self.started = true;
        let arrow = terrio::arrow::ArrowWriteOptions { batch_size: self.batch_size, ..Default::default() };
        let (path, options, name, columns) = (self.path.clone(), self.options.clone(), self.layer.name.clone(), self.columns.clone());
        let stream = py
            .detach_result(|| -> terrio::Result<ArrowStream> {
                let profile = if terrio::arrow::ArrowEncoder::needs_profile(reader.layer(), &arrow) {
                    // A reader that can start over does so on the copy of a remote file it holds, which is
                    // then downloaded once.
                    let mut first = match reader.reopen() {
                        Some(first) => first?,
                        None => open_reader(&path, &options, Some(&name), columns.as_deref(), arrow.batch_size)?,
                    };
                    let mut p = terrio::stream::LayerProfile::new(first.layer());
                    while let Some(c) = first.read_chunk(arrow.batch_size)? {
                        p.add(&c.features);
                    }
                    Some(p)
                } else {
                    None
                };
                ArrowStream::new(reader, profile.as_ref(), &arrow)
            })
            .py()?;
        let schema = crate::arrow::validated_schema(py, &self.layer, &stream.schema())?;
        let batch_schema = schema.clone();
        let batches = stream.map(move |batch| {
            let batch = batch?;
            RecordBatch::try_new(batch_schema.clone(), batch.columns().to_vec())
        });
        let reader = RecordBatchIterator::new(batches, schema);
        let ffi = FFI_ArrowArrayStream::new(Box::new(reader));
        PyCapsule::new_with_value(py, ffi, c"arrow_array_stream")
    }
}
