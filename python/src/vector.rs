//! The `VectorDataset` and `Layer` classes.

use crate::Detach;
use crate::{PyResultExt, crs_string, invalid};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString};
use terrio::crs::SpatialRef;
use terrio::{FieldValue, Layer, VectorDataset};

/// A vector layer: features with geometries and attributes, in memory.
#[pyclass(module = "terrio", name = "Layer")]
pub struct PyLayer {
    pub(crate) inner: Layer,
    /// The KML style table of the dataset the layer came from, for its `@id` style references.
    pub(crate) style_table: StyleTable,
    /// The OGR types of the fields that hold lists, by name, as the dataset the layer came from
    /// records them (`terrio::VectorDataset::list_types`).
    pub(crate) list_types: ListTypes,
}

/// The OGR types of a layer's list fields, by field name.
pub(crate) type ListTypes = std::sync::Arc<std::collections::BTreeMap<String, terrio::ops::vector_schema::OgrType>>;

/// The list fields of a layer that still hold JSON text, with their OGR type names
/// (`IntegerList`, `Integer64List`, `RealList`, `StringList`, with a subtype in parentheses:
/// `IntegerList(Boolean)`, `RealList(Float32)`).
fn list_type_names(layer: &Layer, types: &ListTypes) -> Vec<(String, String)> {
    layer
        .schema
        .fields()
        .iter()
        .filter(|f| f.field_type == terrio::FieldType::Json)
        .filter_map(|f| Some((f.name.clone(), types.get(&f.name)?.to_string())))
        .collect()
}

/// A dataset's shared styles: each id with its OGR style string.
pub(crate) type StyleTable = std::sync::Arc<Vec<(String, String)>>;

/// The shared GeoJSON writer's naming policy for a dataframe's CRS.
///
/// Args:
///     crs: The dataframe's WKT definition.
///
/// Returns:
///     str | None: Its GeoJSON CRS name, omitted for WGS 84 or an unknown CRS.
///
/// Raises:
///     UnsupportedError: The retained definition cannot be named in GeoJSON.
#[pyfunction(name = "_geojson_crs_name")]
pub(crate) fn geojson_crs_name(crs: &str) -> PyResult<Option<String>> {
    let mut layer = Layer::new("crs");
    SpatialRef::parse_literal(crs).py()?.apply_to_layer(&mut layer);
    terrio::GeoJsonOptions::default().crs_name(&layer).py()
}

impl From<Layer> for PyLayer {
    fn from(inner: Layer) -> Self {
        Self { inner, style_table: StyleTable::default(), list_types: ListTypes::default() }
    }
}

/// Apply the same optional consumer-side parser as pyogrio without changing stored CRS.
pub(crate) fn dataframe_crs(py: Python<'_>, crs: Option<&str>, fallback: Option<&str>, normalize: bool) -> PyResult<Option<String>> {
    py.import("terrio._crs")?.call_method1("dataframe_crs", (crs, normalize, fallback))?.extract()
}

/// Whether a stored CRS definition has an `init` that names a file, which PROJ would open.
pub(crate) fn names_init_file(py: Python<'_>, definition: &str) -> PyResult<bool> {
    py.import("terrio._crs")?.call_method1("names_init_file", (definition,))?.extract()
}

impl PyLayer {
    /// The layer with each `@id` style reference replaced by its definition: borrowed when the
    /// dataset it came from has no style table.
    pub(crate) fn resolved(&self) -> std::borrow::Cow<'_, Layer> {
        if self.style_table.is_empty() {
            return std::borrow::Cow::Borrowed(&self.inner);
        }
        let mut layers = resolve_styles(vec![self.inner.clone()], &self.style_table);
        layers.pop().map_or(std::borrow::Cow::Borrowed(&self.inner), std::borrow::Cow::Owned)
    }

    /// The layer to write: a KML or KMZ output takes the style table (the one given, else the
    /// layer's own), and other outputs get each feature's style. A table given for other outputs is
    /// refused by the writer.
    fn prepare_write(
        &self,
        options: &mut terrio::VectorWriteOptions,
        given: Option<Vec<(String, String)>>,
        name: &str,
    ) -> std::borrow::Cow<'_, Layer> {
        options.parquet.list_types = self.list_types.as_ref().clone();
        let output = options.driver.or_else(|| terrio::formats::VectorDriver::for_extension(name));
        let kml = output.is_some_and(|d| d.holds_style_table());
        match (given, kml) {
            (Some(table), true) => {
                options.style_table = table;
                std::borrow::Cow::Borrowed(&self.inner)
            }
            (None, true) => {
                options.style_table = self.style_table.as_ref().clone();
                std::borrow::Cow::Borrowed(&self.inner)
            }
            (given, false) => {
                options.style_table = given.unwrap_or_default();
                self.resolved()
            }
        }
    }
}

/// Layers with each `@id` style reference replaced by its definition in a style table.
fn resolve_styles(layers: Vec<Layer>, table: &[(String, String)]) -> Vec<Layer> {
    VectorDataset { style_table: table.to_vec(), ..VectorDataset::new(layers, terrio::formats::VectorDriver::GeoJSON) }
        .into_resolved_layers()
}

/// A vector dataset: one or more layers.
#[pyclass(module = "terrio", name = "VectorDataset")]
pub struct PyVectorDataset {
    layers: Vec<Py<PyLayer>>,
    driver: String,
    style_table: StyleTable,
}

impl PyVectorDataset {
    /// Wraps a vector dataset read by terrio.
    pub(crate) fn new(py: Python<'_>, ds: VectorDataset) -> PyResult<Self> {
        let table: StyleTable = std::sync::Arc::new(ds.style_table);
        let lists = ds.list_types;
        let layers = ds
            .layers
            .into_iter()
            .map(|l| {
                let list_types = ListTypes::new(lists.get(&l.name).cloned().unwrap_or_default());
                Py::new(py, PyLayer { inner: l, style_table: table.clone(), list_types })
            })
            .collect::<PyResult<_>>()?;
        Ok(Self { layers, driver: ds.driver.name().to_string(), style_table: table })
    }

    /// Borrow one selected layer while a read-only binding operation runs.
    pub(crate) fn with_layer<T>(&self, py: Python<'_>, name: Option<&str>, apply: impl FnOnce(&Layer) -> PyResult<T>) -> PyResult<T> {
        let layer = match name {
            Some(name) => self
                .layers
                .iter()
                .find(|layer| layer.borrow(py).inner.name == name)
                .ok_or_else(|| invalid(format!("no layer named {name}")))?,
            None => self.layers.first().ok_or_else(|| invalid("no layer"))?,
        };
        let borrowed = layer.borrow(py);
        apply(&borrowed.inner)
    }

    /// The layer of a dataset of one, to be used where it is rather than copied.
    pub(crate) fn sole_layer(&self, py: Python<'_>) -> Option<Py<PyLayer>> {
        match self.layers.as_slice() {
            [layer] => Some(layer.clone_ref(py)),
            _ => None,
        }
    }

    /// The name of the driver that read the dataset.
    pub(crate) fn driver_name(&self) -> String {
        self.driver.clone()
    }

    /// Copies of the layers as they are, with `@id` style references.
    fn raw_layer_copies(&self, py: Python<'_>) -> Vec<Layer> {
        self.layers.iter().map(|l| l.borrow(py).inner.clone()).collect()
    }

    /// Resolved layer copies paired with each layer's typed list-field metadata.
    pub(crate) fn layer_copies_with_list_types(&self, py: Python<'_>) -> Vec<(Layer, ListTypes)> {
        self.layers
            .iter()
            .map(|l| {
                let b = l.borrow(py);
                (b.resolved().into_owned(), b.list_types.clone())
            })
            .collect()
    }

    /// Copies of the layers, each style reference replaced by the style table's definition, since
    /// the table does not travel with bare layers.
    pub(crate) fn layer_copies(&self, py: Python<'_>) -> Vec<Layer> {
        resolve_styles(self.raw_layer_copies(py), &self.style_table)
    }
}

/// Converts an attribute value to a Python object.
pub(crate) fn value_to_py<'py>(py: Python<'py>, v: &FieldValue) -> PyResult<Bound<'py, PyAny>> {
    Ok(match v {
        FieldValue::Integer(i) => i.into_pyobject(py)?.into_any(),
        FieldValue::Float(f) => f.into_pyobject(py)?.into_any(),
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => PyString::new(py, s).into_any(),
        FieldValue::Boolean(b) => b.into_pyobject(py)?.to_owned().into_any(),
        FieldValue::Blob(b) => PyBytes::new(py, b).into_any(),
        FieldValue::Null => py.None().into_bound(py),
    })
}

/// Parses geometries as text (GeoJSON, a JSON list or box, or WKT) into a layer; `given` when the
/// text is the caller's own string, which may have been meant as a path.
fn layer_from_geojson_text(text: &str, name: Option<&str>, crs: Option<&str>, given: bool) -> PyResult<Layer> {
    let parse = if given { terrio::memory::parse_geometry_text } else { terrio::memory::parse_geometries };
    let mut layer = parse(text, "layer").py()?;
    layer.name = name.unwrap_or("layer").to_string();
    let crs = match crs {
        Some(c) => SpatialRef::parse_literal(c).py()?,
        None => SpatialRef::from_epsg(4326).py()?,
    };
    layer.set_crs_epsg(crs.epsg);
    layer.set_crs_wkt(crs.to_wkt());
    Ok(layer)
}

/// An object's GeoJSON-like value: its `__geo_interface__` (Shapely, GeoPandas...), a NumPy
/// array as a list, or itself.
fn geo_interface<'py>(obj: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    if obj.hasattr("__geo_interface__")? {
        obj.getattr("__geo_interface__")
    } else if obj.hasattr("__array__")? && obj.hasattr("tolist")? {
        obj.call_method0("tolist")
    } else {
        Ok(obj.clone())
    }
}

/// The CRS given, else that of a GeoDataFrame or GeoSeries, which knows its own.
fn object_crs(obj: &Bound<'_, PyAny>, crs: Option<&str>) -> Option<String> {
    match crs {
        Some(c) => Some(c.to_string()),
        None => match obj.getattr("crs") {
            Ok(c) if !c.is_none() => c.call_method0("to_wkt").ok().and_then(|w| w.extract::<String>().ok()),
            _ => None,
        },
    }
}

/// A GeoDataFrame as an Arrow table, which keeps its dates, arrays and bytes, as JSON does not, and its
/// CRS (see `terrio._frames.arrow_table`). `None` for another object.
fn frame_table<'py>(obj: &Bound<'py, PyAny>, crs: Option<&str>, any_type: bool) -> PyResult<Option<(Bound<'py, PyAny>, String)>> {
    let table = obj.py().import("terrio._frames")?.call_method1("arrow_table", (obj, any_type))?;
    Ok((!table.is_none()).then(|| (table, object_crs(obj, crs).unwrap_or_else(|| "EPSG:4326".into()))))
}

/// Arrow data, or a GeoDataFrame as such, for an output that keeps its types, and the CRS to give it
/// in place of its own. `None` for another object.
pub(crate) fn arrow_data<'py>(obj: &Bound<'py, PyAny>, crs: Option<&str>) -> PyResult<Option<(Bound<'py, PyAny>, Option<String>)>> {
    if let Some((table, crs)) = frame_table(obj, crs, true)? {
        return Ok(Some((table, Some(crs))));
    }
    let arrow = !obj.hasattr("__geo_interface__")? && crate::arrow::is_arrow(obj)?;
    Ok(arrow.then(|| (obj.clone(), crs.map(str::to_string))))
}

/// Converts geometries given as data into a layer: a GeoJSON mapping or text, an object with
/// `__geo_interface__` (a Shapely geometry, a GeoDataFrame or GeoSeries), WKT, a sequence of
/// geometries or Features, or `(xmin, ymin, xmax, ymax)` bounds.
pub(crate) fn layer_from_object(obj: &Bound<'_, PyAny>, name: Option<&str>, crs: Option<&str>) -> PyResult<Layer> {
    let py = obj.py();
    if let Some((table, crs)) = frame_table(obj, crs, false)? {
        return crate::arrow::layer_from_object(&table, name, Some(&crs));
    }
    let crs = object_crs(obj, crs);
    let given = obj.extract::<String>().ok();
    let text: String = if let Some(s) = given.clone() {
        s
    } else {
        let mut value = geo_interface(obj)?;
        if value.cast::<PyList>().is_ok() || value.cast::<pyo3::types::PyTuple>().is_ok() {
            // Each item as GeoJSON (a Shapely geometry...), numbers (bounds) as floats.
            let items = value
                .try_iter()?
                .map(|item| {
                    let item = item?;
                    match item.extract::<f64>() {
                        Ok(v) => Ok(v.into_pyobject(py)?.into_any()),
                        Err(_) => geo_interface(&item),
                    }
                })
                .collect::<PyResult<Vec<_>>>()?;
            value = PyList::new(py, items)?.into_any();
        }
        py.import("json")?.call_method1("dumps", (value,))?.extract()?
    };
    // Bounds put in order are reported as warnings.
    let _ = terrio::warnings::take();
    let layer = layer_from_geojson_text(&text, name, crs.as_deref(), given.is_some());
    crate::issue_warnings(py, terrio::warnings::take())?;
    layer
}

/// One geometry as WKT or GeoJSON text: a `str` as given, bounds or a Shapely geometry as WKT
/// (in the CRS the caller assumes for WKT), or a GeoJSON mapping or `__geo_interface__` as JSON.
pub(crate) fn geometry_text(obj: &Bound<'_, PyAny>) -> PyResult<String> {
    if let Ok(text) = obj.extract::<String>() {
        return Ok(text);
    }
    // `(xmin, ymin, xmax, ymax)` bounds: their box as WKT (in the caller's CRS for WKT), by the
    // core's rule for boxes (across the antimeridian, corners put in order), with its warnings.
    if let Ok(bounds) = obj.extract::<[f64; 4]>() {
        let _ = terrio::warnings::take();
        let wkt = terrio::memory::bounds_wkt(bounds).py();
        crate::issue_warnings(obj.py(), terrio::warnings::take())?;
        return wkt;
    }
    if !obj.is_instance_of::<PyDict>() && obj.hasattr("wkt")? {
        return obj.getattr("wkt")?.extract();
    }
    obj.py().import("json")?.call_method1("dumps", (geo_interface(obj)?,))?.extract()
}

/// A vector source given as a path: an `os.PathLike`, or a `str` that is not geometries as text
/// (GeoJSON or WKT).
pub(crate) fn vector_path(src: &Bound<'_, PyAny>) -> PyResult<Option<String>> {
    if src.extract::<String>().is_ok_and(|s| terrio::memory::is_geometry_text(&s)) {
        return Ok(None);
    }
    match src.extract::<std::path::PathBuf>() {
        Ok(path) => path.into_os_string().into_string().map(Some).map_err(|_| invalid("paths must be UTF-8")),
        Err(_) => Ok(None),
    }
}

/// The layers in a Python object: a `Layer`, a `VectorDataset`, a sequence of layers, or
/// geometries as data (see [`layer_from_object`]).
pub(crate) fn layers_from_object(obj: &Bound<'_, PyAny>, name: Option<&str>, crs: Option<&str>) -> PyResult<Vec<Layer>> {
    if let Ok(l) = obj.cast::<PyLayer>() {
        return Ok(vec![l.borrow().resolved().into_owned()]);
    }
    if let Ok(ds) = obj.cast::<PyVectorDataset>() {
        return Ok(ds.borrow().layer_copies(obj.py()));
    }
    if obj.cast::<PyList>().is_ok() || obj.cast::<pyo3::types::PyTuple>().is_ok() {
        let items: Vec<Bound<'_, PyAny>> = obj.extract()?;
        if !items.is_empty() && items.iter().all(|i| i.cast::<PyLayer>().is_ok()) {
            return items.iter().map(|i| Ok(i.cast::<PyLayer>()?.borrow().resolved().into_owned())).collect();
        }
    }
    // Arrow data (a pyarrow Table, a Polars data frame...); `layer_from_object` makes that of a
    // GeoDataFrame.
    if !obj.hasattr("__geo_interface__")? && crate::arrow::is_arrow(obj)? {
        return Ok(vec![crate::arrow::layer_from_object(obj, name, crs)?]);
    }
    Ok(vec![layer_from_object(obj, name, crs)?])
}

#[pymethods]
impl PyLayer {
    /// The layer name.
    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[setter]
    fn set_name(&mut self, name: String) {
        self.inner.name = name;
    }

    /// The CRS: `"EPSG:xxxx"` (or `"ESRI:xxxx"`) when its code is known, otherwise its WKT, or
    /// `None`.
    #[getter]
    fn crs(&self) -> Option<String> {
        crs_string(&SpatialRef::from_layer(&self.inner))
    }

    /// The CRS as WKT, or `None` when it is unknown.
    #[getter]
    fn crs_wkt(&self) -> Option<String> {
        SpatialRef::from_layer(&self.inner).to_wkt()
    }

    /// The geometry type, such as `"Polygon"`, `"MultiLineString Z"`, `"Point M"`, `"Point ZM"`,
    /// `"Unknown"` or `"None"`.
    #[getter]
    fn geometry_type(&self) -> String {
        terrio::vector::geometry_type_name(&self.inner)
    }

    /// The fields that hold lists, as a dict of field name to OGR list type: `"IntegerList"`,
    /// `"Integer64List"`, `"RealList"` or `"StringList"`, with a subtype in parentheses
    /// (`"IntegerList(Boolean)"`, `"RealList(Float32)"`). Their values are JSON arrays of that
    /// type (`"Json"` fields). Lists are typed as GDAL types them when the layer is read from
    /// GeoJSON, GeoJSON text sequences, TopoJSON, GML, GeoParquet, OGC API Features or through
    /// GDAL; other `"Json"` fields are not listed.
    #[getter]
    fn list_types<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        for (name, t) in list_type_names(&self.inner, &self.list_types) {
            d.set_item(name, t)?;
        }
        Ok(d)
    }

    /// The attribute fields, as a dict of field name to type name (`"Integer"`, `"Float"`,
    /// `"Text"`, `"Boolean"`, `"Date"`, `"DateTime"`, `"Blob"`, `"Json"`).
    #[getter]
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        for f in self.inner.schema.fields() {
            d.set_item(&f.name, f.field_type.as_str())?;
        }
        Ok(d)
    }

    /// The extent `(min_x, min_y, max_x, max_y)` of the geometries, or `None` when there are none.
    #[getter]
    fn bounds(&self) -> Option<(f64, f64, f64, f64)> {
        terrio::vector::layer_extent(&self.inner)
    }

    fn __len__(&self) -> usize {
        self.inner.features.len()
    }

    fn __repr__(&self) -> String {
        format!(
            "<terrio.Layer '{}' {} features, {} crs={}>",
            self.inner.name,
            self.inner.features.len(),
            self.geometry_type(),
            SpatialRef::from_layer(&self.inner).label()
        )
    }

    /// The layer as a GeoJSON FeatureCollection, in the layer's CRS.
    ///
    /// A KML shared style's `@id` in `OGR_STYLE` is replaced by the style it names.
    ///
    /// Returns:
    ///     dict: The FeatureCollection.
    fn to_geojson<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let text = terrio::vector::to_geojson_string(self.resolved().as_ref());
        py.import("json")?.call_method1("loads", (text,))
    }

    /// The GeoJSON FeatureCollection of the layer (the geo interface protocol).
    #[getter]
    fn __geo_interface__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.to_geojson(py)
    }

    /// The geometries as Well-Known Binary.
    ///
    /// Returns:
    ///     list[bytes | None]: One WKB geometry per feature, `None` for features without one.
    fn to_wkb<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let items: Vec<Bound<'py, PyAny>> = self
            .inner
            .features
            .iter()
            .map(|f| match &f.geometry {
                Some(g) => PyBytes::new(py, &terrio::vector::to_wkb(g)).into_any(),
                None => py.None().into_bound(py),
            })
            .collect();
        PyList::new(py, items)
    }

    /// The attribute values, by column.
    ///
    /// Returns:
    ///     dict[str, list]: A list of values per field, in field order. Dates and times are ISO
    ///     8601 strings; missing values are `None`.
    fn columns<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        for (i, f) in self.inner.schema.fields().iter().enumerate() {
            let values: Vec<Bound<'py, PyAny>> = self
                .inner
                .features
                .iter()
                .map(|feat| value_to_py(py, feat.attributes.get(i).unwrap_or(&FieldValue::Null)))
                .collect::<PyResult<_>>()?;
            d.set_item(&f.name, PyList::new(py, values)?)?;
        }
        Ok(d)
    }

    /// Converts the layer to a GeoDataFrame, through WKB geometries. Needs geopandas.
    ///
    /// Returns:
    ///     geopandas.GeoDataFrame: The features, with the layer's CRS when usable.
    ///         An unparseable definition is omitted with a warning.
    ///
    /// Raises:
    ///     ImportError: If geopandas is not installed.
    fn to_geopandas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let gpd = py.import("geopandas")?;
        let kwargs = PyDict::new(py);
        let crs = crs_string(&SpatialRef::from_layer(&self.inner));
        kwargs.set_item("crs", dataframe_crs(py, crs.as_deref(), self.inner.crs_wkt(), true)?)?;
        let geometry = gpd.getattr("GeoSeries")?.call_method("from_wkb", (self.to_wkb(py)?,), Some(&kwargs))?;
        let kwargs = PyDict::new(py);
        kwargs.set_item("geometry", geometry)?;
        gpd.getattr("GeoDataFrame")?.call((self.columns(py)?,), Some(&kwargs))
    }

    /// The layer as Arrow data, with the geometries in a GeoArrow column.
    ///
    /// The result takes the Arrow PyCapsule interface: `pyarrow.table(t)`,
    /// `geopandas.GeoDataFrame.from_arrow(t)`, `polars.DataFrame(t)`, DuckDB and GDAL read it
    /// without copying through Python, and pyarrow is not needed to create it.
    ///
    /// Args:
    ///     geometry_encoding: `"wkb"` (the default: `geoarrow.wkb`, any geometry) or
    ///         `"geoarrow"`: the native encodings (`geoarrow.point`, `geoarrow.multipolygon`...),
    ///         for layers whose geometries share one type (a type and its multi-part form are
    ///         written as the multi-part form).
    ///     coordinates: The layout of native coordinates: `"separated"` (a struct of `x`, `y`
    ///         arrays, the default) or `"interleaved"` (fixed-size lists).
    ///     geometry_column: The name of the geometry column.
    ///     fid_column: When given, a first column of this name holds the feature ids.
    ///
    /// Returns:
    ///     ArrowTable: The attributes as typed columns and the geometry column last, its CRS as
    ///     PROJJSON in the GeoArrow extension metadata.
    ///
    /// Raises:
    ///     UnsupportedError: If native encodings are asked for geometries of mixed types or
    ///         geometry collections.
    #[pyo3(signature = (geometry_encoding="wkb", coordinates="separated", geometry_column="geometry", fid_column=None))]
    fn to_arrow(
        &self,
        py: Python<'_>,
        geometry_encoding: &str,
        coordinates: &str,
        geometry_column: &str,
        fid_column: Option<&str>,
    ) -> PyResult<crate::arrow::PyArrowTable> {
        let options = crate::arrow::write_options(geometry_encoding, coordinates, geometry_column, fid_column)?;
        crate::arrow::layer_to_table(py, &self.inner, &options)
    }

    /// Exports the layer as an Arrow C stream, with WKB geometries (the Arrow PyCapsule
    /// interface), so that `pyarrow.table(layer)` and the like take a layer directly.
    ///
    /// Args:
    ///     requested_schema: A schema capsule the consumer would like. Ignored.
    ///
    /// Returns:
    ///     PyCapsule: An `arrow_array_stream` capsule.
    #[pyo3(signature = (requested_schema=None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
        let _ = requested_schema;
        crate::arrow::layer_stream(py, &self.inner)
    }

    /// Creates a layer from Arrow data.
    ///
    /// Args:
    ///     data: Any object exporting Arrow data through the PyCapsule interface (a
    ///         `pyarrow.Table`, `GeoDataFrame.to_arrow()`, a Polars data frame, a GDAL layer...).
    ///     name: The layer name.
    ///     crs: The CRS, overriding the one in the geometry column's metadata.
    ///
    /// Returns:
    ///     Layer: The layer.
    #[staticmethod]
    #[pyo3(signature = (data, name=None, crs=None))]
    fn from_arrow(data: &Bound<'_, PyAny>, name: Option<&str>, crs: Option<&str>) -> PyResult<Self> {
        Ok(Self::from(crate::arrow::layer_from_object(data, name, crs)?))
    }

    /// Creates a layer from arrays: the coordinates of every geometry, one after another, and the
    /// offsets that part them.
    ///
    /// Args:
    ///     coords: The coordinates: shape `(n, 2)`, or `(n, 3)` with heights, parted by `offsets`;
    ///         or `(n, k, 2)` or `(n, k, 3)` for `n` geometries of `k` vertices each, such as
    ///         triangles (a LineString, Polygon or MultiPoint each).
    ///     offsets: Integers from 0 to the number of coordinates: ring `i` of a Polygon holds the
    ///         coordinates `offsets[i]:offsets[i + 1]`, and is a polygon of its own. A tuple gives
    ///         one array a level, from the coordinates outwards, as `shapely.from_ragged_array`
    ///         takes them: rings then polygons for polygons with holes, rings, polygons then
    ///         geometries for a MultiPolygon, lines then geometries for a MultiLineString. None
    ///         for a Point.
    ///     fields: The attributes: one value a geometry by field name, as integers, reals,
    ///         booleans or text. Masked values and None in text become null.
    ///     geometry_type: `"Point"`, `"LineString"`, `"Polygon"`, `"MultiPoint"`,
    ///         `"MultiLineString"` or `"MultiPolygon"`.
    ///     name: The layer name.
    ///     crs: The coordinates' CRS: `"EPSG:3857"`, WKT or a PROJ string. None by default.
    ///
    /// Returns:
    ///     Layer: The layer, its features numbered from 0. Rings may be closed or not.
    ///         Points with both X and Y set to NaN are stored as null geometries.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the offsets do not part the coordinates, a field does not have
    ///         one value a geometry, or an array has another shape or type.
    #[staticmethod]
    #[pyo3(signature = (coords, offsets=None, fields=None, *, geometry_type="Polygon", name="layer", crs=None))]
    fn from_arrays(
        coords: &Bound<'_, PyAny>,
        offsets: Option<&Bound<'_, PyAny>>,
        fields: Option<&Bound<'_, PyDict>>,
        geometry_type: &str,
        name: &str,
        crs: Option<&str>,
    ) -> PyResult<Self> {
        let crs = crs.map(SpatialRef::parse_literal).transpose().py()?;
        let mut layer = crate::layer_arrays::layer_from_arrays(coords, offsets, fields, geometry_type, name)?;
        if let Some(crs) = crs {
            crs.apply_to_layer(&mut layer);
        }
        Ok(Self::from(layer))
    }

    /// Reprojects the layer.
    ///
    /// Args:
    ///     crs: The target CRS: `"EPSG:3857"`, WKT or a PROJ string.
    ///
    /// Returns:
    ///     Layer: A new, reprojected layer.
    ///
    /// Raises:
    ///     CRSError: If a CRS is unknown or cannot be parsed.
    fn to_crs(&self, py: Python<'_>, crs: &str) -> PyResult<Self> {
        let dst = SpatialRef::parse_literal(crs).py()?;
        let inner = &self.inner;
        Ok(Self {
            inner: py.detach_result(|| terrio::vector::reproject_layer(inner, &dst)).py()?,
            style_table: self.style_table.clone(),
            list_types: self.list_types.clone(),
        })
    }

    /// Creates a layer from GeoJSON.
    ///
    /// Args:
    ///     data: A GeoJSON FeatureCollection, Feature or geometry, as a dict or a JSON string, or
    ///         any object with `__geo_interface__` (such as a GeoDataFrame).
    ///     name: The layer name.
    ///     crs: The coordinates' CRS. By default, that of a GeoDataFrame, otherwise EPSG:4326.
    ///
    /// Returns:
    ///     Layer: The layer.
    #[staticmethod]
    #[pyo3(signature = (data, name=None, crs=None))]
    fn from_geojson(data: &Bound<'_, PyAny>, name: Option<&str>, crs: Option<&str>) -> PyResult<Self> {
        Ok(Self::from(layer_from_object(data, name, crs)?))
    }

    /// Writes the layer to a file.
    ///
    /// Args:
    ///     path: The output path. Its extension tells the format unless `driver` is given.
    ///     preserve_declared_geometry_type: GPKG: retain the declared type, including Unknown.
    ///     preserve_fid: GPKG: use feature IDs as primary keys. Conflicting keys raise an error.
    ///     driver: The format's short name, such as `"GeoJSON"`, `"GPKG"` or `"ESRI Shapefile"`.
    ///     cityjson_version: CityJSON output: "1.1" or "2.0" (the default).
    ///     citygml_version: CityGML output: "2.0" or "3.0" (the default).
    ///     citygml_lod0_surface: CityGML 2.0 LoD 0 fallback: "footprint" or "roof-edge".
    ///     kmz_resources: KMZ output: files packed into the archive, such as icon images, by the
    ///         relative path the styles refer to them with (`{"icons/pin.png": png_bytes}`).
    ///     options: Layer creation options, as GDAL names them and `terrio convert --lco` takes
    ///         them (a mapping), such as CSV `{"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"}`,
    ///         GeoJSON `RFC7946`, XLSX `HEADER_STYLE`, GML `SRSNAME_FORMAT` or `COMPOUND_CURVE`,
    ///         GeoParquet `COMPRESSION`, `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`,
    ///         `GEOMETRY_ENCODING`, `SORT_BY_BBOX`, `GEOMETRY_NAME`, `WRITE_COVERING_BBOX`,
    ///         `COVERING_BBOX_NAME`, `USE_PARQUET_GEO_TYPES` or `GEOPARQUET_VERSION`
    ///         (`ZSTD` in every build; levels outside -7 to 4 are written at the nearest of them
    ///         without the `libzstd` feature), FlatGeobuf `SPATIAL_INDEX`, `TITLE` or `DESCRIPTION`, or vector
    ///         tile `MAXZOOM`. A name no writer of the output takes raises
    ///         `InvalidArgumentError` (outputs other than XLSX and vector tiles take
    ///         the CSV and GeoJSON names, each for its own format).
    ///     style_table: KML and KMZ output: shared styles, by id, as OGR style strings, for the
    ///         features whose `OGR_STYLE` is `@id`. By default, the table of the dataset the layer
    ///         came from; other formats get each feature's style.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (path, driver=None, *, kmz_resources=None, style_table=None, preserve_declared_geometry_type=false, preserve_fid=false, cityjson_version=None, citygml_version=None, citygml_lod0_surface=None, options=None))]
    fn write(
        &self,
        py: Python<'_>,
        path: &str,
        driver: Option<&str>,
        kmz_resources: Option<std::collections::BTreeMap<String, pyo3::pybacked::PyBackedBytes>>,
        style_table: Option<Vec<(String, String)>>,
        preserve_declared_geometry_type: bool,
        preserve_fid: bool,
        cityjson_version: Option<&str>,
        citygml_version: Option<&str>,
        citygml_lod0_surface: Option<&str>,
        options: Option<std::collections::BTreeMap<String, String>>,
    ) -> PyResult<()> {
        let mut options = crate::ops::layer_write_options(driver, path, options)?;
        options.preserve_declared_geometry_type = preserve_declared_geometry_type;
        options.preserve_fid = preserve_fid;
        options.cityjson_version = crate::ops::parse_cityjson_version(cityjson_version)?;
        options.citygml_version = crate::ops::parse_citygml_version(citygml_version)?;
        options.citygml_lod0_surface = crate::ops::parse_citygml_lod0_surface(citygml_lod0_surface)?;
        options.kmz.resources = kmz_resources.into_iter().flatten().map(|(path, bytes)| (path, bytes.to_vec())).collect();
        let layer = self.prepare_write(&mut options, style_table, path);
        crate::with_warnings(py, || terrio::write_vector(std::slice::from_ref(layer.as_ref()), path, &options))
    }

    /// Encodes the layer in a file format, in memory.
    ///
    /// Args:
    ///     filename: A file name whose extension tells the format, such as `"out.fgb"`.
    ///     preserve_declared_geometry_type: GPKG: retain the declared type, including Unknown.
    ///     preserve_fid: GPKG: use feature IDs as primary keys. Conflicting keys raise an error.
    ///     driver: The format's short name, overriding the extension.
    ///     cityjson_version: CityJSON output: "1.1" or "2.0" (the default).
    ///     citygml_version: CityGML output: "2.0" or "3.0" (the default).
    ///     citygml_lod0_surface: CityGML 2.0 LoD 0 fallback: "footprint" or "roof-edge".
    ///     kmz_resources: KMZ output: files packed into the archive, such as icon images, by the
    ///         relative path the styles refer to them with (`{"icons/pin.png": png_bytes}`).
    ///     options: Layer creation options, as GDAL names them and `terrio convert --lco` takes
    ///         them (a mapping), such as CSV `{"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"}`,
    ///         GeoJSON `RFC7946`, XLSX `HEADER_STYLE`, GML `SRSNAME_FORMAT` or `COMPOUND_CURVE`,
    ///         GeoParquet `COMPRESSION`, `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`,
    ///         `GEOMETRY_ENCODING`, `SORT_BY_BBOX`, `GEOMETRY_NAME`, `WRITE_COVERING_BBOX`,
    ///         `COVERING_BBOX_NAME`, `USE_PARQUET_GEO_TYPES` or `GEOPARQUET_VERSION`
    ///         (`ZSTD` in every build; levels outside -7 to 4 are written at the nearest of them
    ///         without the `libzstd` feature), FlatGeobuf `SPATIAL_INDEX`, `TITLE` or `DESCRIPTION`, or vector
    ///         tile `MAXZOOM`. A name no writer of the output takes raises
    ///         `InvalidArgumentError` (outputs other than XLSX and vector tiles take
    ///         the CSV and GeoJSON names, each for its own format).
    ///
    /// Returns:
    ///     bytes: The file's contents. Shapefiles require a `.shp.zip` filename and
    ///     return a ZIP archive (MIME `application/zip`) with geometry, index, attributes,
    ///     encoding and CRS members. Bare `.shp` names and unsupported DBF values
    ///     (including text over 254 UTF-8 bytes) raise an error.
    ///     GML is a standalone XML document without its XSD sidecar. Readers infer
    ///     field types, so typed round trips (including Integer64, dates and booleans)
    ///     are not guaranteed. Use filesystem writing to retain the schema. Native MapInfo
    ///     output requires `.mif.zip` or `.tab.zip`; bare `.mif` and `.tab` are refused.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (filename="layer.geojson", driver=None, *, kmz_resources=None, style_table=None, preserve_declared_geometry_type=false, preserve_fid=false, cityjson_version=None, citygml_version=None, citygml_lod0_surface=None, options=None))]
    fn to_bytes<'py>(
        &self,
        py: Python<'py>,
        filename: &str,
        driver: Option<&str>,
        kmz_resources: Option<std::collections::BTreeMap<String, pyo3::pybacked::PyBackedBytes>>,
        style_table: Option<Vec<(String, String)>>,
        preserve_declared_geometry_type: bool,
        preserve_fid: bool,
        cityjson_version: Option<&str>,
        citygml_version: Option<&str>,
        citygml_lod0_surface: Option<&str>,
        options: Option<std::collections::BTreeMap<String, String>>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let mut options = crate::ops::layer_write_options(driver, filename, options)?;
        options.preserve_declared_geometry_type = preserve_declared_geometry_type;
        options.preserve_fid = preserve_fid;
        options.cityjson_version = crate::ops::parse_cityjson_version(cityjson_version)?;
        options.citygml_version = crate::ops::parse_citygml_version(citygml_version)?;
        options.citygml_lod0_surface = crate::ops::parse_citygml_lod0_surface(citygml_lod0_surface)?;
        options.kmz.resources = kmz_resources.into_iter().flatten().map(|(path, bytes)| (path, bytes.to_vec())).collect();
        let layer = self.prepare_write(&mut options, style_table, filename);
        let bytes =
            crate::with_warnings(py, || terrio::memory::write_vector_bytes(std::slice::from_ref(layer.as_ref()), filename, &options))?;
        Ok(PyBytes::new(py, &bytes))
    }
}

#[pymethods]
impl PyVectorDataset {
    /// The layers.
    #[getter]
    fn layers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        PyList::new(py, &self.layers)
    }

    /// The layer names.
    #[getter]
    fn layer_names(&self, py: Python<'_>) -> Vec<String> {
        self.layers.iter().map(|l| l.borrow(py).inner.name.clone()).collect()
    }

    /// The name of the format driver that read the dataset, such as `"GPKG"`.
    #[getter]
    fn driver(&self) -> &str {
        &self.driver
    }

    /// The shared styles of a KML or KMZ document: `(id, OGR style string)` pairs, in document
    /// order. Features using one have `@id` in their `OGR_STYLE` field. Empty for other formats.
    #[getter]
    fn style_table(&self) -> Vec<(String, String)> {
        self.style_table.as_ref().clone()
    }

    /// The fields that hold lists, by layer name, then field name, as each layer's `list_types`
    /// gives them: `{"roads": {"lanes": "IntegerList"}}`. Layers without one are left out.
    #[getter]
    fn list_types<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        for layer in &self.layers {
            let layer = layer.borrow(py);
            let names = list_type_names(&layer.inner, &layer.list_types);
            if !names.is_empty() {
                d.set_item(&layer.inner.name, PyDict::from_sequence(&PyList::new(py, names)?.into_any())?)?;
            }
        }
        Ok(d)
    }

    fn __len__(&self) -> usize {
        self.layers.len()
    }

    fn __getitem__(&self, py: Python<'_>, key: &Bound<'_, PyAny>) -> PyResult<Py<PyLayer>> {
        if let Ok(i) = key.extract::<isize>() {
            let n = self.layers.len() as isize;
            let j = if i < 0 { i + n } else { i };
            if !(0..n).contains(&j) {
                return Err(pyo3::exceptions::PyIndexError::new_err(format!("layer index {i} out of range")));
            }
            return Ok(self.layers[j as usize].clone_ref(py));
        }
        let name: String = key.extract().map_err(|_| invalid("layers are indexed by position or name"))?;
        self.layers
            .iter()
            .find(|l| l.borrow(py).inner.name == name)
            .map(|l| l.clone_ref(py))
            .ok_or_else(|| pyo3::exceptions::PyKeyError::new_err(name))
    }

    fn __iter__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(PyList::new(py, &self.layers)?.try_iter()?.into_any())
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        format!("<terrio.VectorDataset driver={} layers={:?}>", self.driver, self.layer_names(py))
    }

    /// Writes the layers to a file. Only GeoPackage holds several layers.
    ///
    /// Args:
    ///     path: The output path. Its extension tells the format unless `driver` is given.
    ///     driver: The format's short name.
    ///     preserve_fid: GPKG: use feature IDs as primary keys. Conflicting keys raise an error.
    ///     cityjson_version: CityJSON output: "1.1" or "2.0" (the default).
    ///     citygml_version: CityGML output: "2.0" or "3.0" (the default).
    ///     citygml_lod0_surface: CityGML 2.0 LoD 0 fallback: "footprint" or "roof-edge".
    ///     kmz_resources: KMZ output: files packed into the archive, such as icon images, by the
    ///         relative path the styles refer to them with (`{"icons/pin.png": png_bytes}`).
    ///     options: Layer creation options, as GDAL names them and `terrio convert --lco` takes
    ///         them (a mapping), such as CSV `{"GEOMETRY": "AS_XY", "SEPARATOR": "SEMICOLON"}`,
    ///         GeoJSON `RFC7946`, XLSX `HEADER_STYLE`, GML `SRSNAME_FORMAT` or `COMPOUND_CURVE`,
    ///         GeoParquet `COMPRESSION`, `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`,
    ///         `GEOMETRY_ENCODING`, `SORT_BY_BBOX`, `GEOMETRY_NAME`, `WRITE_COVERING_BBOX`,
    ///         `COVERING_BBOX_NAME`, `USE_PARQUET_GEO_TYPES` or `GEOPARQUET_VERSION`
    ///         (`ZSTD` in every build; levels outside -7 to 4 are written at the nearest of them
    ///         without the `libzstd` feature), FlatGeobuf `SPATIAL_INDEX`, `TITLE` or `DESCRIPTION`, or vector
    ///         tile `MAXZOOM`. A name no writer of the output takes raises
    ///         `InvalidArgumentError` (outputs other than XLSX and vector tiles take
    ///         the CSV and GeoJSON names, each for its own format).
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (path, driver=None, *, kmz_resources=None, preserve_declared_geometry_type=false, preserve_fid=false, cityjson_version=None, citygml_version=None, citygml_lod0_surface=None, options=None))]
    fn write(
        &self,
        py: Python<'_>,
        path: &str,
        driver: Option<&str>,
        kmz_resources: Option<std::collections::BTreeMap<String, pyo3::pybacked::PyBackedBytes>>,
        preserve_declared_geometry_type: bool,
        preserve_fid: bool,
        cityjson_version: Option<&str>,
        citygml_version: Option<&str>,
        citygml_lod0_surface: Option<&str>,
        options: Option<std::collections::BTreeMap<String, String>>,
    ) -> PyResult<()> {
        let mut options = crate::ops::layer_write_options(driver, path, options)?;
        options.preserve_declared_geometry_type = preserve_declared_geometry_type;
        options.preserve_fid = preserve_fid;
        options.cityjson_version = crate::ops::parse_cityjson_version(cityjson_version)?;
        options.citygml_version = crate::ops::parse_citygml_version(citygml_version)?;
        options.citygml_lod0_surface = crate::ops::parse_citygml_lod0_surface(citygml_lod0_surface)?;
        options.kmz.resources = kmz_resources.into_iter().flatten().map(|(path, bytes)| (path, bytes.to_vec())).collect();
        // A KML or KMZ output holds the shared styles; elsewhere each feature gets its style.
        let output = options.driver.or_else(|| terrio::formats::VectorDriver::for_extension(path));
        let layers = if output.is_some_and(|d| d.holds_style_table()) {
            options.style_table = self.style_table.as_ref().clone();
            self.raw_layer_copies(py)
        } else {
            self.layer_copies(py)
        };
        if let [layer] = &self.layers[..] {
            options.parquet.list_types = layer.borrow(py).list_types.as_ref().clone();
        }
        crate::with_warnings(py, || terrio::write_vector(&layers, path, &options))
    }
}
