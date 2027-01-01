//! Single-geometry class (`Geometry`) and WKB-in/WKB-out functions for GML 3.2, GeoJSON /
//! JSON-FG, PostGIS EWKB, reprojection, curve conversion, bounds, and single <-> multi.

use crate::simplify_wkb::{collect_arrow_binary, export_binary_arrow, read_array};
use crate::{PyResultExt, invalid, with_warnings};
use numpy::{PyArray1, PyReadonlyArray1};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList, PyString, PyTuple};
use terrio::arrow::arrow_schema::Field;
use terrio::crs::{CoordinateOperation, GridUse, SpatialRef, TransformOptions};
use terrio::ops::geometry::{
    encode_wkb_optional_srid, is_identity_reprojection, map_opt_many, reproject_wkb_many_with_options, reproject_wkb_many_with_transformer,
};
use terrio::ops::vector_geom::GeometryTypeSpec;
use terrio::vector::cf::CfPolygons;
use terrio::{
    GeoJsonGeometryOptions, Geometry, GmlCompoundCurve, GmlGeometryOptions, GmlGeometryReadOptions, GmlSrsNameFormat, GmlSwapCoordinates,
    WkbReadOptions,
};

/// Registers `Geometry`, `Transformer`, and the WKB-in/WKB-out geometry functions on the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyGeometry>()?;
    m.add_class::<PyTransformer>()?;
    m.add_function(wrap_pyfunction!(gml_to_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(wkb_to_gml, m)?)?;
    m.add_function(wrap_pyfunction!(geojson_to_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(wkb_to_geojson, m)?)?;
    m.add_function(wrap_pyfunction!(reproject_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(to_linear_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(to_curve_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(is_curved_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(wkb_bounds, m)?)?;
    m.add_function(wrap_pyfunction!(to_multi_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(to_single_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(force_to_wkb, m)?)?;
    m.add_function(wrap_pyfunction!(wkb_to_ewkb, m)?)?;
    m.add_function(wrap_pyfunction!(_polygons_to_cf, m)?)?;
    m.add_function(wrap_pyfunction!(_polygons_from_cf, m)?)?;
    Ok(())
}

/// Extracts bytes from any Python bytes-like object (`bytes`, `bytearray`, `memoryview`, or
/// 1D unsigned-byte buffer-protocol object). Compatible with `abi3-py310`.
fn as_single_bytes(py: Python<'_>, obj: &Bound<'_, PyAny>) -> Option<Vec<u8>> {
    if let Ok(b) = obj.cast::<PyBytes>() {
        return Some(b.as_bytes().to_vec());
    }
    if let Ok(b) = obj.cast::<PyByteArray>() {
        return Some(b.to_vec());
    }
    if obj.is_instance_of::<PyString>() || obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
        return None;
    }
    let builtins = py.import("builtins").ok()?;
    let mv = builtins.getattr("memoryview").ok()?.call1((obj,)).ok()?;
    let ndim: isize = mv.getattr("ndim").ok()?.extract().ok()?;
    let format: String = mv.getattr("format").ok()?.extract().ok()?;
    let out = if ndim == 1 && format == "B" {
        mv.call_method0("tobytes").ok().and_then(|raw| raw.cast::<PyBytes>().ok().map(|b| b.as_bytes().to_vec()))
    } else {
        None
    };
    let _ = mv.call_method0("release");
    out
}

fn extract_bytes_like(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    as_single_bytes(py, obj).ok_or_else(|| invalid("data must be a bytes-like object (bytes, bytearray, or memoryview)"))
}

enum WkbInput {
    Single(Vec<u8>),
    Arrow(Field, Vec<Option<Vec<u8>>>),
    Seq(Vec<Option<Vec<u8>>>),
}

fn read_wkb_input(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<WkbInput> {
    if let Some(bytes) = as_single_bytes(py, obj) {
        return Ok(WkbInput::Single(bytes));
    }
    if let Some((field, array)) = read_array(obj)? {
        let items = collect_arrow_binary(&array, field.data_type())?;
        return Ok(WkbInput::Arrow(field, items));
    }
    if obj.is_instance_of::<PyString>() {
        return Err(invalid("wkb must be a bytes-like object, an Arrow binary array, or a sequence of bytes"));
    }
    let mut owned = Vec::new();
    for item in obj.try_iter().map_err(|_| invalid("wkb must be a bytes-like object, an Arrow binary array, or a sequence of bytes"))? {
        let item = item?;
        if item.is_none() {
            owned.push(None);
        } else if let Some(b) = as_single_bytes(py, &item) {
            owned.push(Some(b));
        } else {
            return Err(invalid("wkb sequence must hold bytes-like objects or None"));
        }
    }
    Ok(WkbInput::Seq(owned))
}

enum StrInput {
    Single(String),
    Seq(Vec<Option<String>>),
}

fn read_str_input(obj: &Bound<'_, PyAny>, name: &str) -> PyResult<StrInput> {
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(StrInput::Single(s.to_str()?.to_owned()));
    }
    let mut owned = Vec::new();
    for item in obj.try_iter().map_err(|_| invalid(format!("{name} must be a str or a sequence of str")))? {
        let item = item?;
        if item.is_none() {
            owned.push(None);
        } else if let Ok(s) = item.cast::<PyString>() {
            owned.push(Some(s.to_str()?.to_owned()));
        } else {
            return Err(invalid(format!("{name} sequence must hold str or None")));
        }
    }
    Ok(StrInput::Seq(owned))
}

fn bytes_list<'py>(py: Python<'py>, items: Vec<Option<Vec<u8>>>) -> PyResult<Bound<'py, PyAny>> {
    let list = PyList::empty(py);
    for item in items {
        match item {
            Some(b) => list.append(PyBytes::new(py, &b))?,
            None => list.append(py.None())?,
        }
    }
    Ok(list.into_any())
}

fn str_list<'py>(py: Python<'py>, items: Vec<Option<String>>) -> PyResult<Bound<'py, PyAny>> {
    let list = PyList::empty(py);
    for item in items {
        match item {
            Some(s) => list.append(s)?,
            None => list.append(py.None())?,
        }
    }
    Ok(list.into_any())
}

fn run_wkb_to_wkb<'py, F>(py: Python<'py>, wkb: &Bound<'py, PyAny>, f: F) -> PyResult<Bound<'py, PyAny>>
where
    F: Fn(&[u8]) -> terrio::Result<Vec<u8>> + Send + Sync,
{
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let out = with_warnings(py, move || f(&bytes))?;
            Ok(PyBytes::new(py, &out).into_any())
        }
        WkbInput::Arrow(field, items) => {
            let out = with_warnings(py, move || map_opt_many(&items, |b| f(b)))?;
            export_binary_arrow(py, field, out)
        }
        WkbInput::Seq(items) => {
            let out = with_warnings(py, move || map_opt_many(&items, |b| f(b)))?;
            bytes_list(py, out)
        }
    }
}

fn parse_gml_write_options(
    crs: Option<&str>,
    srs_name_format: &str,
    gml_id: Option<String>,
    namespace_decl: bool,
    compound_curve: &str,
) -> PyResult<GmlGeometryOptions> {
    Ok(GmlGeometryOptions {
        gml_id,
        namespace_decl,
        crs: crs.map(SpatialRef::parse_literal).transpose().py()?,
        srs_name_format: GmlSrsNameFormat::parse(srs_name_format).py()?,
        compound_curve: GmlCompoundCurve::parse(compound_curve).py()?,
    })
}

fn parse_geojson_options(allow_curve: bool, rfc7946: bool, max_angle_step_deg: Option<f64>) -> PyResult<GeoJsonGeometryOptions> {
    validate_step(max_angle_step_deg)?;
    Ok(GeoJsonGeometryOptions { allow_curve, rfc7946, max_angle_step_deg })
}

fn validate_step(max_angle_step_deg: Option<f64>) -> PyResult<Option<f64>> {
    if let Some(step) = max_angle_step_deg
        && (!step.is_finite() || step <= 0.0)
    {
        return Err(invalid("max_angle_step_deg must be a positive finite number"));
    }
    Ok(max_angle_step_deg)
}

/// A single vector geometry (OGC Simple Features and ISO SQL/MM circular-arc curve types).
#[pyclass(module = "terrio", name = "Geometry", frozen)]
pub struct PyGeometry {
    inner: Geometry,
}

#[pymethods]
impl PyGeometry {
    /// Parses a single GML 2 or GML 3.2 geometry element (`<gml:Point>`, `<gml:Curve>`,
    /// `<gml:Polygon>`, `<gml:Surface>`, `<gml:MultiCurve>`, `<gml:MultiSurface>`, ...),
    /// preserving circular-arc curves.
    ///
    /// Args:
    ///     gml: The GML geometry XML fragment.
    ///     swap_coordinates: `"auto"` (default: swap XY when `srsName` declares north/east
    ///         authority order, unless `invert_axis_order_if_lat_long` is `False`), `"yes"`, or
    ///         `"no"` (keep file order, matching `OGR_G_CreateFromGML`).
    ///     invert_axis_order_if_lat_long: With `swap_coordinates="auto"`, whether north/east
    ///         authority CRSs swap coordinates to east/north (default `True`).
    ///
    /// Returns:
    ///     Geometry: The decoded geometry.
    #[staticmethod]
    #[pyo3(signature = (gml, *, swap_coordinates="auto", invert_axis_order_if_lat_long=true, accept_unclosed_ring=true))]
    fn from_gml(
        py: Python<'_>,
        gml: &str,
        swap_coordinates: &str,
        invert_axis_order_if_lat_long: bool,
        accept_unclosed_ring: bool,
    ) -> PyResult<Self> {
        let options = GmlGeometryReadOptions {
            swap_coordinates: GmlSwapCoordinates::parse(swap_coordinates).py()?,
            invert_axis_order_if_lat_long,
            accept_unclosed_ring,
        };
        let owned = gml.to_owned();
        let inner = with_warnings(py, move || Geometry::from_gml_with_options(&owned, &options))?;
        Ok(Self { inner })
    }

    /// Parses a single GeoJSON or JSON-FG geometry JSON string (including `CircularString`,
    /// `CompoundCurve`, `CurvePolygon`, `MultiCurve`, and `MultiSurface`), raising `ValueError`
    /// with a descriptive reason on invalid input (matching GDAL's `OGR_G_CreateGeometryFromJson`).
    ///
    /// Args:
    ///     geojson: The GeoJSON or JSON-FG geometry JSON text.
    ///
    /// Returns:
    ///     Geometry: The decoded geometry.
    #[staticmethod]
    fn from_geojson(geojson: &str) -> PyResult<Self> {
        let inner = Geometry::from_geojson(geojson).py()?;
        Ok(Self { inner })
    }

    /// Decodes a geometry from ISO WKB or EWKB bytes-like data (`bytes`, `bytearray`, or
    /// `memoryview`), preserving circular-arc curves and Z/M.
    ///
    /// Args:
    ///     data: The WKB bytes-like payload.
    ///
    /// Returns:
    ///     Geometry: The decoded geometry.
    #[staticmethod]
    #[pyo3(signature = (data, *, warn_unclosed_ring=true))]
    fn from_wkb(py: Python<'_>, data: &Bound<'_, PyAny>, warn_unclosed_ring: bool) -> PyResult<Self> {
        let bytes = extract_bytes_like(py, data)?;
        let opts = WkbReadOptions { warn_unclosed_ring };
        let inner = with_warnings(py, move || Geometry::from_wkb_with_options(&bytes, &opts).map_err(terrio::Error::from))?;
        Ok(Self { inner })
    }

    /// Decodes a geometry and optional SRID from ISO WKB or PostGIS EWKB bytes-like data.
    ///
    /// Args:
    ///     data: The WKB or EWKB bytes-like payload.
    ///     warn_unclosed_ring: Whether to warn when a ring does not close on its opening vertex
    ///         (default `True`).
    ///
    /// Returns:
    ///     tuple[Geometry, int | None]: The decoded geometry and embedded SRID (or `None`).
    #[staticmethod]
    #[pyo3(signature = (data, *, warn_unclosed_ring=true))]
    fn from_ewkb(py: Python<'_>, data: &Bound<'_, PyAny>, warn_unclosed_ring: bool) -> PyResult<(Self, Option<i32>)> {
        let bytes = extract_bytes_like(py, data)?;
        let opts = WkbReadOptions { warn_unclosed_ring };
        let (inner, srid) = with_warnings(py, move || Geometry::from_ewkb_with_options(&bytes, &opts).map_err(terrio::Error::from))?;
        Ok((Self { inner }, srid))
    }

    /// Parses a geometry from WKT / ISO WKT text (including circular-arc curve types).
    ///
    /// Args:
    ///     wkt: The WKT string.
    ///
    /// Returns:
    ///     Geometry: The decoded geometry.
    #[staticmethod]
    fn from_wkt(wkt: &str) -> PyResult<Self> {
        let inner = Geometry::from_wkt(wkt).py()?;
        Ok(Self { inner })
    }

    /// Serializes this geometry to a GML 3.2 element (matching GDAL's `OGR_G_ExportToGML` with
    /// `FORMAT=GML32`).
    ///
    /// Args:
    ///     crs: Optional CRS (such as `"EPSG:25832"` or `"EPSG:4326"`). When given, emits
    ///         `srsName` formatted per `srs_name_format` and swaps XY for north/east CRSs under
    ///         `"ogc_urn"` / `"ogc_url"`.
    ///     srs_name_format: How `srsName` is formatted when `crs` is given: `"ogc_urn"` (default),
    ///         `"ogc_url"`, or `"short"` (`"EPSG:25832"`, no axis swap).
    ///     gml_id: Optional `gml:id` for the root element (nested members get `{gml_id}.0`, ...).
    ///         Omitted when `None`.
    ///     namespace_decl: Whether to add `xmlns:gml="http://www.opengis.net/gml/3.2"` on the
    ///         root element (default `False`).
    ///     compound_curve: How `CompoundCurve` geometries and curved polygon boundaries are
    ///         written: `"composite_curve"` (default, matching GDAL) or `"curve"` (a single
    ///         `<gml:Curve>` with `<gml:segments>`).
    ///
    /// Returns:
    ///     str: The GML 3.2 geometry element.
    #[pyo3(signature = (*, crs=None, srs_name_format="ogc_urn", gml_id=None, namespace_decl=false, compound_curve="composite_curve"))]
    fn to_gml(
        &self,
        py: Python<'_>,
        crs: Option<&str>,
        srs_name_format: &str,
        gml_id: Option<String>,
        namespace_decl: bool,
        compound_curve: &str,
    ) -> PyResult<String> {
        let options = parse_gml_write_options(crs, srs_name_format, gml_id, namespace_decl, compound_curve)?;
        let geom = self.inner.clone();
        with_warnings(py, move || geom.to_gml(&options))
    }

    /// Serializes this geometry to a GeoJSON or JSON-FG JSON string (matching GDAL's
    /// `OGR_G_ExportToJson`).
    ///
    /// Args:
    ///     allow_curve: When `True` (GDAL's `ALLOW_CURVE=YES`), emit JSON-FG curve geometries
    ///         (`CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`).
    ///         When `False` (default), linearize curves to RFC 7946 GeoJSON types.
    ///     rfc7946: Enforce RFC 7946 polygon ring winding (exterior CCW, holes CW; default `False`).
    ///     max_angle_step_deg: Maximum angular step in degrees when linearizing arcs.
    ///
    /// Returns:
    ///     str: The GeoJSON or JSON-FG geometry JSON string.
    #[pyo3(signature = (*, allow_curve=false, rfc7946=false, max_angle_step_deg=None))]
    fn to_geojson(&self, allow_curve: bool, rfc7946: bool, max_angle_step_deg: Option<f64>) -> PyResult<String> {
        let options = parse_geojson_options(allow_curve, rfc7946, max_angle_step_deg)?;
        self.inner.to_geojson(&options).py()
    }

    /// Serializes this geometry to a JSON-FG JSON string, preserving circular-arc curve types
    /// (shorthand for `to_geojson(allow_curve=True)`).
    ///
    /// Returns:
    ///     str: The JSON-FG geometry JSON string.
    fn to_jsonfg(&self) -> PyResult<String> {
        self.inner.to_jsonfg().py()
    }

    /// Encodes this geometry as little-endian ISO WKB bytes, preserving circular-arc curves and
    /// Z/M dimensions.
    ///
    /// Returns:
    ///     bytes: The ISO WKB payload.
    fn to_wkb<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.to_wkb())
    }

    /// Encodes this geometry as little-endian PostGIS EWKB bytes with an optional SRID on the
    /// outermost header, preserving circular-arc curves and Z/M dimensions.
    ///
    /// Args:
    ///     srid: Optional integer SRID (e.g. `25832`). Omitted from the header when `None`.
    ///
    /// Returns:
    ///     bytes: The PostGIS EWKB payload.
    #[pyo3(signature = (srid=None))]
    fn to_ewkb<'py>(&self, py: Python<'py>, srid: Option<i32>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.to_ewkb(srid))
    }

    /// Formats this geometry as ISO WKT text (including circular-arc curve types).
    ///
    /// Returns:
    ///     str: The WKT representation.
    fn to_wkt(&self) -> String {
        self.inner.to_wkt()
    }

    /// Returns a linear OGC Simple Features equivalent, interpolating any circular arcs.
    ///
    /// Args:
    ///     max_angle_step_deg: Maximum angular step in degrees for arc interpolation (default 4.0,
    ///         matching GDAL).
    ///
    /// Returns:
    ///     Geometry: The linearized geometry.
    #[pyo3(signature = (max_angle_step_deg=None))]
    fn to_linear(&self, max_angle_step_deg: Option<f64>) -> PyResult<Self> {
        let inner = match validate_step(max_angle_step_deg)? {
            Some(step) => self.inner.to_linear_with_step(step),
            None => self.inner.to_linear(),
        };
        Ok(Self { inner })
    }

    /// Promotes a linear geometry to its curved counterpart (`LineString` -> `CompoundCurve`,
    /// `Polygon` -> `CurvePolygon`, `MultiLineString` -> `MultiCurve`, `MultiPolygon` ->
    /// `MultiSurface`).
    ///
    /// Returns:
    ///     Geometry: The curved geometry.
    fn to_curve(&self) -> Self {
        Self { inner: self.inner.to_curve() }
    }

    /// Promotes a single-part geometry to its multi-part counterpart, preserving circular arcs and
    /// Z/M dimensions (`CircularString` / `CompoundCurve` -> `MultiCurve`, `CurvePolygon` ->
    /// `MultiSurface`, etc.).
    ///
    /// Returns:
    ///     Geometry: The multi-part geometry.
    fn to_multi(&self) -> Self {
        Self { inner: self.inner.to_multi() }
    }

    /// Unwraps a single-member multi-part geometry to its single-part member, preserving circular
    /// arcs and Z/M dimensions. Multi-part geometries with two or more members remain unchanged.
    ///
    /// Returns:
    ///     Geometry: The single-part geometry (or unchanged multi-part geometry).
    fn to_single(&self) -> Self {
        Self { inner: self.inner.to_single() }
    }

    /// Converts this geometry toward `geometry_type` (such as `"MultiCurve"`, `"CurvePolygon"`,
    /// `"MultiPolygon"`), matching GDAL's `OGRGeometryFactory::forceTo` while preserving existing
    /// Z/M dimensions and circular arcs when the target supports them.
    ///
    /// Args:
    ///     geometry_type: Target OGC / ISO SQL/MM geometry type name.
    ///
    /// Returns:
    ///     Geometry: The converted geometry.
    fn force_to(&self, geometry_type: &str) -> PyResult<Self> {
        let spec = GeometryTypeSpec::parse(geometry_type).py()?;
        Ok(Self { inner: self.inner.force_to_spec(spec) })
    }

    /// Reprojects every coordinate (including circular-arc control points) from `src_crs` to
    /// `dst_crs`.
    ///
    /// Args:
    ///     src_crs: Source CRS definition (e.g. `"EPSG:31467"`).
    ///     dst_crs: Target CRS definition (e.g. `"EPSG:25832"`).
    ///     s_coord_epoch: Optional source coordinate epoch (decimal year).
    ///     t_coord_epoch: Optional target coordinate epoch (decimal year).
    ///     allow_ballpark: Whether to allow ballpark datum operations (`None` uses default).
    ///     only_best: Require the best operation assuming all grids were available (default `False`).
    ///     promote_to_3d: Treat 2D CRS heights as ellipsoidal heights during datum transforms.
    ///
    /// Returns:
    ///     Geometry: The reprojected geometry.
    #[pyo3(signature = (src_crs, dst_crs, *, s_coord_epoch=None, t_coord_epoch=None, allow_ballpark=None, only_best=false, promote_to_3d=false))]
    #[allow(clippy::too_many_arguments)]
    fn reproject(
        &self,
        py: Python<'_>,
        src_crs: &str,
        dst_crs: &str,
        s_coord_epoch: Option<f64>,
        t_coord_epoch: Option<f64>,
        allow_ballpark: Option<bool>,
        only_best: bool,
        promote_to_3d: bool,
    ) -> PyResult<Self> {
        let src = SpatialRef::parse_literal(src_crs).py()?;
        let dst = SpatialRef::parse_literal(dst_crs).py()?;
        let opts = TransformOptions {
            source_coordinate_epoch: s_coord_epoch,
            target_coordinate_epoch: t_coord_epoch,
            allow_ballpark,
            only_best,
            promote_to_3d,
        };
        let geom = self.inner.clone();
        let inner = with_warnings(py, move || geom.reproject(&src, &dst, &opts))?;
        Ok(Self { inner })
    }

    /// The geometry type name (`"Point"`, `"CircularString"`, `"CompoundCurve"`,
    /// `"CurvePolygon"`, `"MultiCurve"`, `"MultiSurface"`, ...).
    #[getter]
    fn geometry_type(&self) -> &'static str {
        self.inner.geom_type().as_str()
    }

    /// Whether this geometry is a curve type or contains a curve member
    /// (matching GDAL 3.13.3's `HasCurveGeometry(False)`).
    #[getter]
    fn is_curved(&self) -> bool {
        self.inner.is_curved()
    }

    /// Whether this geometry is or contains a circular arc (`CircularString`),
    /// matching GDAL 3.13.3's `HasCurveGeometry(True)`.
    #[getter]
    fn has_arcs(&self) -> bool {
        self.inner.has_arcs()
    }

    /// Whether this geometry has no coordinates or components.
    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Whether any coordinate has a Z value.
    #[getter]
    fn has_z(&self) -> bool {
        self.inner.has_z()
    }

    /// Whether any coordinate has an M (measure) value.
    #[getter]
    fn has_m(&self) -> bool {
        self.inner.has_m()
    }

    /// Exact axis-aligned bounding box `(min_x, min_y, max_x, max_y)`, including circular-arc
    /// cardinal extrema, or `None` when empty.
    #[getter]
    fn bounds(&self) -> Option<(f64, f64, f64, f64)> {
        self.inner.bbox().map(|b| (b.min_x, b.min_y, b.max_x, b.max_y))
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.inner == other.inner
    }

    fn __repr__(&self) -> String {
        format!("<terrio.Geometry {}>", self.inner.geom_type().as_str())
    }
}

/// Parses one GML 2 / 3.2 geometry element (`str`) or a sequence of GML strings into ISO WKB
/// (or PostGIS EWKB when `srid` is set), preserving circular arcs.
#[pyfunction]
#[pyo3(signature = (gml, *, swap_coordinates="auto", invert_axis_order_if_lat_long=true, accept_unclosed_ring=true, srid=None))]
fn gml_to_wkb<'py>(
    py: Python<'py>,
    gml: &Bound<'py, PyAny>,
    swap_coordinates: &str,
    invert_axis_order_if_lat_long: bool,
    accept_unclosed_ring: bool,
    srid: Option<i32>,
) -> PyResult<Bound<'py, PyAny>> {
    let options = GmlGeometryReadOptions {
        swap_coordinates: GmlSwapCoordinates::parse(swap_coordinates).py()?,
        invert_axis_order_if_lat_long,
        accept_unclosed_ring,
    };
    match read_str_input(gml, "gml")? {
        StrInput::Single(s) => {
            let out = with_warnings(py, move || {
                let geom = Geometry::from_gml_with_options(&s, &options)?;
                Ok(encode_wkb_optional_srid(&geom, srid))
            })?;
            Ok(PyBytes::new(py, &out).into_any())
        }
        StrInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |s| {
                    let geom = Geometry::from_gml_with_options(s, &options)?;
                    Ok(encode_wkb_optional_srid(&geom, srid))
                })
            })?;
            bytes_list(py, out)
        }
    }
}

/// Formats one WKB/EWKB geometry (`bytes`), a sequence of `bytes | None`, or an Arrow binary
/// array into GML 3.2 geometry element(s).
#[pyfunction]
#[pyo3(signature = (wkb, *, crs=None, srs_name_format="ogc_urn", gml_id=None, namespace_decl=false, compound_curve="composite_curve", warn_unclosed_ring=true))]
#[allow(clippy::too_many_arguments)]
fn wkb_to_gml<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    crs: Option<&str>,
    srs_name_format: &str,
    gml_id: Option<String>,
    namespace_decl: bool,
    compound_curve: &str,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let options = parse_gml_write_options(crs, srs_name_format, gml_id, namespace_decl, compound_curve)?;
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let out = with_warnings(py, move || {
                let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                geom.to_gml(&options)
            })?;
            Ok(PyString::new(py, &out).into_any())
        }
        WkbInput::Arrow(_, items) | WkbInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |b| {
                    let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
                    geom.to_gml(&options)
                })
            })?;
            str_list(py, out)
        }
    }
}

/// Parses one GeoJSON / JSON-FG geometry string (`str`) or a sequence of JSON strings into ISO WKB
/// (or PostGIS EWKB when `srid` is set), preserving circular arcs.
#[pyfunction]
#[pyo3(signature = (geojson, *, srid=None))]
fn geojson_to_wkb<'py>(py: Python<'py>, geojson: &Bound<'py, PyAny>, srid: Option<i32>) -> PyResult<Bound<'py, PyAny>> {
    match read_str_input(geojson, "geojson")? {
        StrInput::Single(s) => {
            let out = with_warnings(py, move || {
                let geom = Geometry::from_geojson(&s)?;
                Ok(encode_wkb_optional_srid(&geom, srid))
            })?;
            Ok(PyBytes::new(py, &out).into_any())
        }
        StrInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |s| {
                    let geom = Geometry::from_geojson(s)?;
                    Ok(encode_wkb_optional_srid(&geom, srid))
                })
            })?;
            bytes_list(py, out)
        }
    }
}

/// Formats one WKB/EWKB geometry (`bytes`), a sequence of `bytes | None`, or an Arrow binary
/// array into GeoJSON or JSON-FG (`allow_curve=True`) JSON string(s).
#[pyfunction]
#[pyo3(signature = (wkb, *, allow_curve=false, rfc7946=false, max_angle_step_deg=None, warn_unclosed_ring=true))]
fn wkb_to_geojson<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    allow_curve: bool,
    rfc7946: bool,
    max_angle_step_deg: Option<f64>,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let options = parse_geojson_options(allow_curve, rfc7946, max_angle_step_deg)?;
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let out = with_warnings(py, move || {
                let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                geom.to_geojson(&options)
            })?;
            Ok(PyString::new(py, &out).into_any())
        }
        WkbInput::Arrow(_, items) | WkbInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |b| {
                    let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
                    geom.to_geojson(&options)
                })
            })?;
            str_list(py, out)
        }
    }
}

/// A reusable coordinate operation between two CRSs, built once and applied to many geometries
/// (`Geometry`, single WKB/EWKB bytes, sequences of WKB, or GeoArrow binary arrays).
///
/// Instances are immutable and safe to share across threads for coordinate transformations.
/// Once-per-transformer advisory diagnostics (such as ballpark or outside-area warnings) share
/// state on the instance, so warning attribution across simultaneous calls from multiple threads
/// is best-effort: a call that fails while another succeeds can clear that call's unflushed
/// warning, which is then reported only if a later call on the same instance records it again.
/// Create one `Transformer` per thread if strict per-call warning delivery is required.
#[pyclass(module = "terrio", name = "Transformer", frozen)]
pub struct PyTransformer {
    /// `None` when the transform is an exact identity operation.
    inner: Option<terrio::crs::Transformer>,
    src: SpatialRef,
    dst: SpatialRef,
    src_crs: String,
    dst_crs: String,
}

#[pymethods]
impl PyTransformer {
    /// Builds a coordinate operation from `src_crs` to `dst_crs` once so repeated calls to
    /// `transform_wkb` or `transform_geometry` avoid re-resolving the CRSs and operation.
    #[new]
    #[pyo3(signature = (src_crs, dst_crs, *, s_coord_epoch=None, t_coord_epoch=None, allow_ballpark=None, only_best=false, promote_to_3d=false))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        src_crs: &str,
        dst_crs: &str,
        s_coord_epoch: Option<f64>,
        t_coord_epoch: Option<f64>,
        allow_ballpark: Option<bool>,
        only_best: bool,
        promote_to_3d: bool,
    ) -> PyResult<Self> {
        let src = SpatialRef::parse_literal(src_crs).py()?;
        let dst = SpatialRef::parse_literal(dst_crs).py()?;
        let opts = TransformOptions {
            source_coordinate_epoch: s_coord_epoch,
            target_coordinate_epoch: t_coord_epoch,
            allow_ballpark,
            only_best,
            promote_to_3d,
        };
        opts.validate().py()?;
        let inner = if is_identity_reprojection(&src, &dst, &opts) {
            None
        } else {
            let t = with_warnings(py, || terrio::crs::Transformer::with_options(&src, &dst, &opts))?;
            Some(t)
        };
        Ok(Self { inner, src, dst, src_crs: src_crs.to_owned(), dst_crs: dst_crs.to_owned() })
    }

    /// Source CRS definition string passed at construction.
    #[getter]
    fn src_crs(&self) -> &str {
        &self.src_crs
    }

    /// Target CRS definition string passed at construction.
    #[getter]
    fn dst_crs(&self) -> &str {
        &self.dst_crs
    }

    /// Whether this transformer is an exact identity operation.
    #[getter]
    fn is_identity(&self) -> bool {
        self.inner.is_none()
    }

    /// Returns the inverse transformer (`dst_crs` -> `src_crs`) with the same options and swapped
    /// coordinate epochs.
    fn inverse(&self, py: Python<'_>) -> PyResult<Self> {
        let inner = match &self.inner {
            Some(t) => Some(with_warnings(py, || t.inverse())?),
            None => None,
        };
        Ok(Self { inner, src: self.dst.clone(), dst: self.src.clone(), src_crs: self.dst_crs.clone(), dst_crs: self.src_crs.clone() })
    }

    /// Returns the datum and vertical transformations applied at `(x, y, z)` (`None` when the
    /// CRSs share one datum without a vertical change), matching PROJ's
    /// `proj_trans_get_last_used_operation`.
    #[pyo3(signature = (x, y, z=0.0))]
    fn operation_at<'py>(&self, py: Python<'py>, x: f64, y: f64, z: f64) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(t) = &self.inner else {
            check_identity_point(&self.src, x, y, z)?;
            return Ok(None);
        };
        let op = with_warnings(py, || t.operation_at(x, y, z))?;
        op.map(|op| coordinate_operation_dict(py, op)).transpose()
    }

    /// Returns the horizontal and compound vertical datum shift grids required by the best
    /// operation at `(x, y, z)` (missing grids included), with download URLs, licensing and
    /// availability metadata as PROJ's `proj_coordoperation_get_grid_used` reports them.
    #[pyo3(signature = (x, y, z=0.0))]
    fn best_operation_grids_at<'py>(&self, py: Python<'py>, x: f64, y: f64, z: f64) -> PyResult<Bound<'py, PyList>> {
        let Some(t) = &self.inner else {
            check_identity_point(&self.src, x, y, z)?;
            return Ok(PyList::empty(py));
        };
        let grids = with_warnings(py, || t.best_operation_grids_at(x, y, z))?;
        grid_use_list(py, grids)
    }

    /// Returns the grids required by a 3D transformation at `(x, y, z)` (missing grids included),
    /// including geoid model grids and horizontal routes through a geoid model's CRS. Query a
    /// `Transformer` built without `allow_ballpark=False` when all geoid grids are missing, as
    /// `allow_ballpark=False` refuses construction on a ballpark-only geoid pair.
    #[pyo3(signature = (x, y, z=0.0))]
    fn best_operation_grids_3d_at<'py>(&self, py: Python<'py>, x: f64, y: f64, z: f64) -> PyResult<Bound<'py, PyList>> {
        let Some(t) = &self.inner else {
            check_identity_point(&self.src, x, y, z)?;
            return Ok(PyList::empty(py));
        };
        let grids = with_warnings(py, || t.best_operation_grids_3d_at(x, y, z))?;
        grid_use_list(py, grids)
    }

    /// Transforms a single `Geometry`, preserving circular-arc control points and Z/M dimensions.
    fn transform_geometry(&self, py: Python<'_>, geometry: &PyGeometry) -> PyResult<PyGeometry> {
        let inner = &self.inner;
        let geom = &geometry.inner;
        let out = with_warnings(py, || match inner {
            Some(t) => t.transform_geometry(geom),
            None => Ok(geom.clone()),
        })?;
        Ok(PyGeometry { inner: out })
    }

    /// Reprojects one WKB/EWKB geometry (`bytes`), a sequence of `bytes | None`, or an Arrow
    /// binary array using this transformer, preserving circular-arc control points and Z/M.
    #[pyo3(signature = (wkb, *, srid=None, warn_unclosed_ring=true))]
    fn transform_wkb<'py>(
        &self,
        py: Python<'py>,
        wkb: &Bound<'py, PyAny>,
        srid: Option<i32>,
        warn_unclosed_ring: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = &self.inner;
        let wkb_opts = WkbReadOptions { warn_unclosed_ring };
        match read_wkb_input(py, wkb)? {
            WkbInput::Single(bytes) => {
                let out = with_warnings(py, || {
                    let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                    let projected = match inner {
                        Some(t) => t.transform_geometry(&geom)?,
                        None => geom,
                    };
                    Ok(encode_wkb_optional_srid(&projected, srid))
                })?;
                Ok(PyBytes::new(py, &out).into_any())
            }
            WkbInput::Arrow(field, items) => {
                let updated_field = update_geoarrow_crs_metadata(field, &self.dst);
                let out = with_warnings(py, || match inner {
                    Some(t) => reproject_wkb_many_with_transformer(&items, t, srid, &wkb_opts),
                    None => map_opt_many(&items, |bytes| {
                        let geom = Geometry::from_wkb_with_options(bytes.as_ref(), &wkb_opts).map_err(terrio::Error::from)?;
                        Ok(encode_wkb_optional_srid(&geom, srid))
                    }),
                })?;
                export_binary_arrow(py, updated_field, out)
            }
            WkbInput::Seq(items) => {
                let out = with_warnings(py, || match inner {
                    Some(t) => reproject_wkb_many_with_transformer(&items, t, srid, &wkb_opts),
                    None => map_opt_many(&items, |bytes| {
                        let geom = Geometry::from_wkb_with_options(bytes.as_ref(), &wkb_opts).map_err(terrio::Error::from)?;
                        Ok(encode_wkb_optional_srid(&geom, srid))
                    }),
                })?;
                bytes_list(py, out)
            }
        }
    }

    fn __repr__(&self) -> String {
        format!("Transformer({:?}, {:?})", self.src_crs, self.dst_crs)
    }
}

// Matches `terrio_crs::Transformer::transform_at` for exact-identity pairs: geographic identities
// run no projection or datum shift (PROJ's `noop` passes latitudes through unchanged), whereas
// geocentric endpoints require finite Cartesian ordinates.
fn check_identity_point(src: &SpatialRef, x: f64, y: f64, z: f64) -> PyResult<()> {
    if src.is_geocentric() && (!x.is_finite() || !y.is_finite() || !z.is_finite()) {
        return Err(terrio::Error::Crs(format!("cannot transform ({x}, {y}, {z})"))).py();
    }
    Ok(())
}

fn coordinate_operation_dict<'py>(py: Python<'py>, op: CoordinateOperation) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("name", op.name)?;
    dict.set_item("accuracy", op.accuracy)?;
    dict.set_item("grids", op.grids)?;
    dict.set_item("ballpark", op.ballpark)?;
    Ok(dict)
}

fn grid_use_list<'py>(py: Python<'py>, grids: Vec<GridUse>) -> PyResult<Bound<'py, PyList>> {
    let out = PyList::empty(py);
    for grid in grids {
        let dict = PyDict::new(py);
        dict.set_item("name", grid.name)?;
        dict.set_item("url", grid.url)?;
        dict.set_item("direct_download", grid.direct_download)?;
        dict.set_item("open_license", grid.open_license)?;
        dict.set_item("available", grid.available)?;
        dict.set_item("optional", grid.optional)?;
        out.append(dict)?;
    }
    Ok(out)
}

/// Reprojects one WKB/EWKB geometry (`bytes`), a sequence of `bytes | None`, or an Arrow binary
/// array from `src_crs` to `dst_crs` in parallel, preserving circular-arc control points and Z/M.
#[pyfunction]
#[pyo3(signature = (wkb, src_crs, dst_crs, *, s_coord_epoch=None, t_coord_epoch=None, allow_ballpark=None, only_best=false, promote_to_3d=false, srid=None, warn_unclosed_ring=true))]
#[allow(clippy::too_many_arguments)]
fn reproject_wkb<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    src_crs: &str,
    dst_crs: &str,
    s_coord_epoch: Option<f64>,
    t_coord_epoch: Option<f64>,
    allow_ballpark: Option<bool>,
    only_best: bool,
    promote_to_3d: bool,
    srid: Option<i32>,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let src = SpatialRef::parse_literal(src_crs).py()?;
    let dst = SpatialRef::parse_literal(dst_crs).py()?;
    let opts = TransformOptions {
        source_coordinate_epoch: s_coord_epoch,
        target_coordinate_epoch: t_coord_epoch,
        allow_ballpark,
        only_best,
        promote_to_3d,
    };
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let out = with_warnings(py, move || {
                let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                let projected = geom.reproject(&src, &dst, &opts)?;
                Ok(encode_wkb_optional_srid(&projected, srid))
            })?;
            Ok(PyBytes::new(py, &out).into_any())
        }
        WkbInput::Arrow(field, items) => {
            let updated_field = update_geoarrow_crs_metadata(field, &dst);
            let out = with_warnings(py, move || reproject_wkb_many_with_options(&items, &src, &dst, &opts, srid, &wkb_opts))?;
            export_binary_arrow(py, updated_field, out)
        }
        WkbInput::Seq(items) => {
            let out = with_warnings(py, move || reproject_wkb_many_with_options(&items, &src, &dst, &opts, srid, &wkb_opts))?;
            bytes_list(py, out)
        }
    }
}

/// Linearizes circular arcs in one WKB/EWKB geometry (`bytes`), a sequence, or an Arrow binary
/// array, returning ISO WKB (or EWKB when `srid` is set).
#[pyfunction]
#[pyo3(signature = (wkb, max_angle_step_deg=None, *, srid=None, warn_unclosed_ring=true))]
fn to_linear_wkb<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    max_angle_step_deg: Option<f64>,
    srid: Option<i32>,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let step = validate_step(max_angle_step_deg)?;
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        let lin = match step {
            Some(s) => geom.to_linear_with_step(s),
            None => geom.to_linear(),
        };
        Ok(encode_wkb_optional_srid(&lin, srid))
    })
}

/// Promotes linear WKB/EWKB geometry/geometries to their curved counterparts.
#[pyfunction]
#[pyo3(signature = (wkb, *, srid=None, warn_unclosed_ring=true))]
fn to_curve_wkb<'py>(py: Python<'py>, wkb: &Bound<'py, PyAny>, srid: Option<i32>, warn_unclosed_ring: bool) -> PyResult<Bound<'py, PyAny>> {
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        Ok(encode_wkb_optional_srid(&geom.to_curve(), srid))
    })
}

/// Returns whether one WKB/EWKB geometry (`bytes`) is curved, or a `list[bool | None]` for a
/// sequence or Arrow binary array.
///
/// Args:
///     wkb: WKB/EWKB bytes-like payload, sequence of `bytes | None`, or Arrow binary array.
///     arcs_only: When `False` (default, matching GDAL 3.13.3's `HasCurveGeometry(False)`), returns
///         `True` for any curve geometry type (`CircularString`, `CompoundCurve`, `CurvePolygon`,
///         `MultiCurve`, `MultiSurface`). When `True` (matching GDAL 3.13.3's
///         `HasCurveGeometry(True)`), returns `True` only when the geometry is or contains a
///         `CircularString` arc.
///     warn_unclosed_ring: Whether to warn when a ring does not close on its opening vertex
///         (default `True`).
#[pyfunction]
#[pyo3(signature = (wkb, *, arcs_only=false, warn_unclosed_ring=true))]
fn is_curved_wkb<'py>(py: Python<'py>, wkb: &Bound<'py, PyAny>, arcs_only: bool, warn_unclosed_ring: bool) -> PyResult<Bound<'py, PyAny>> {
    let check = move |g: &Geometry| if arcs_only { g.has_arcs() } else { g.is_curved() };
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let curved = with_warnings(py, move || {
                let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                Ok(check(&geom))
            })?;
            Ok(curved.into_pyobject(py)?.to_owned().into_any())
        }
        WkbInput::Arrow(_, items) | WkbInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |b| {
                    let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
                    Ok(check(&geom))
                })
            })?;
            let list = PyList::empty(py);
            for item in out {
                match item {
                    Some(v) => list.append(v)?,
                    None => list.append(py.None())?,
                }
            }
            Ok(list.into_any())
        }
    }
}

/// Returns the exact axis-aligned bounding box `(min_x, min_y, max_x, max_y)` (including
/// circular-arc cardinal extrema) of one WKB/EWKB geometry (`bytes`), or a list of bounds for a
/// sequence or Arrow binary array. Empty or `None` geometries produce `None`.
#[pyfunction]
#[pyo3(signature = (wkb, *, warn_unclosed_ring=true))]
fn wkb_bounds<'py>(py: Python<'py>, wkb: &Bound<'py, PyAny>, warn_unclosed_ring: bool) -> PyResult<Bound<'py, PyAny>> {
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    match read_wkb_input(py, wkb)? {
        WkbInput::Single(bytes) => {
            let bounds = with_warnings(py, move || {
                let geom = Geometry::from_wkb_with_options(&bytes, &wkb_opts).map_err(terrio::Error::from)?;
                Ok(geom.bbox().map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)))
            })?;
            match bounds {
                Some((x0, y0, x1, y1)) => Ok(PyTuple::new(py, [x0, y0, x1, y1])?.into_any()),
                None => Ok(py.None().into_bound(py)),
            }
        }
        WkbInput::Arrow(_, items) | WkbInput::Seq(items) => {
            let out = with_warnings(py, move || {
                map_opt_many(&items, |b| {
                    let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
                    Ok(geom.bbox().map(|bb| (bb.min_x, bb.min_y, bb.max_x, bb.max_y)))
                })
            })?;
            let list = PyList::empty(py);
            for item in out {
                match item.flatten() {
                    Some((x0, y0, x1, y1)) => list.append(PyTuple::new(py, [x0, y0, x1, y1])?)?,
                    None => list.append(py.None())?,
                }
            }
            Ok(list.into_any())
        }
    }
}

/// Promotes single-part WKB/EWKB geometry/geometries to their multi-part counterparts, preserving
/// circular arcs and Z/M dimensions.
#[pyfunction]
#[pyo3(signature = (wkb, *, srid=None, warn_unclosed_ring=true))]
fn to_multi_wkb<'py>(py: Python<'py>, wkb: &Bound<'py, PyAny>, srid: Option<i32>, warn_unclosed_ring: bool) -> PyResult<Bound<'py, PyAny>> {
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        Ok(encode_wkb_optional_srid(&geom.to_multi(), srid))
    })
}

/// Unwraps single-member multi-part WKB/EWKB geometry/geometries to their single-part member,
/// preserving circular arcs and Z/M dimensions.
#[pyfunction]
#[pyo3(signature = (wkb, *, srid=None, warn_unclosed_ring=true))]
fn to_single_wkb<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    srid: Option<i32>,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        Ok(encode_wkb_optional_srid(&geom.to_single(), srid))
    })
}

/// Converts WKB/EWKB geometry/geometries toward `geometry_type` (such as `"MultiCurve"`,
/// `"CurvePolygon"`, `"MultiPolygon"`), matching GDAL's `OGRGeometryFactory::forceTo`.
#[pyfunction]
#[pyo3(signature = (wkb, geometry_type, *, srid=None, warn_unclosed_ring=true))]
fn force_to_wkb<'py>(
    py: Python<'py>,
    wkb: &Bound<'py, PyAny>,
    geometry_type: &str,
    srid: Option<i32>,
    warn_unclosed_ring: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let spec = GeometryTypeSpec::parse(geometry_type).py()?;
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        Ok(encode_wkb_optional_srid(&geom.force_to_spec(spec), srid))
    })
}

/// Replaces GeoArrow CRS metadata on `field` with `dst` while preserving unrelated metadata keys.
fn update_geoarrow_crs_metadata(field: Field, dst: &SpatialRef) -> Field {
    let mut metadata = field.metadata().clone();
    let is_geoarrow =
        metadata.get(terrio::arrow::EXTENSION_NAME).is_some_and(|name| name.starts_with("geoarrow.") || name.starts_with("ogc."));
    let has_ext_meta = metadata.contains_key(terrio::arrow::EXTENSION_METADATA);
    let has_terrio_meta = metadata.contains_key("terrio:geoarrow:metadata");
    if !is_geoarrow && !has_ext_meta && !has_terrio_meta {
        return field;
    }
    let update_json = |raw: Option<&String>| -> String {
        let mut obj = raw
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.remove("crs");
        obj.remove("crs_type");
        if let Some(dst_obj) = terrio::arrow::crs_metadata_value(dst).as_object() {
            for (k, v) in dst_obj {
                obj.insert(k.clone(), v.clone());
            }
        }
        serde_json::Value::Object(obj).to_string()
    };
    if is_geoarrow || has_ext_meta {
        let updated = update_json(metadata.get(terrio::arrow::EXTENSION_METADATA));
        metadata.insert(terrio::arrow::EXTENSION_METADATA.to_string(), updated.clone());
        if has_terrio_meta {
            metadata.insert("terrio:geoarrow:metadata".to_string(), updated);
        }
    } else if has_terrio_meta {
        let updated = update_json(metadata.get("terrio:geoarrow:metadata"));
        metadata.insert("terrio:geoarrow:metadata".to_string(), updated);
    }
    field.with_metadata(metadata)
}

/// Re-encodes ISO WKB or EWKB geometry/geometries as little-endian PostGIS EWKB with an optional
/// SRID on the outermost header.
#[pyfunction]
#[pyo3(signature = (wkb, srid=None, *, warn_unclosed_ring=true))]
fn wkb_to_ewkb<'py>(py: Python<'py>, wkb: &Bound<'py, PyAny>, srid: Option<i32>, warn_unclosed_ring: bool) -> PyResult<Bound<'py, PyAny>> {
    let wkb_opts = WkbReadOptions { warn_unclosed_ring };
    run_wkb_to_wkb(py, wkb, move |b| {
        let geom = Geometry::from_wkb_with_options(b, &wkb_opts).map_err(terrio::Error::from)?;
        Ok(geom.to_ewkb(srid))
    })
}

type CfArrays<'py> =
    (Bound<'py, PyArray1<f64>>, Bound<'py, PyArray1<f64>>, Bound<'py, PyArray1<i32>>, Bound<'py, PyArray1<i32>>, Bound<'py, PyArray1<i32>>);

/// The CF-1.8 arrays of WKB polygons: x, y, node_count, part_node_count, interior_ring. Private:
/// `terrio.xarray` encodes the geometries of zonal cubes with it.
#[pyfunction]
fn _polygons_to_cf<'py>(py: Python<'py>, wkb: Vec<Bound<'py, PyBytes>>) -> PyResult<CfArrays<'py>> {
    let wkb: Vec<Vec<u8>> = wkb.iter().map(|b| b.as_bytes().to_vec()).collect();
    let cf = with_warnings(py, move || {
        let geometries = wkb.iter().map(|b| Geometry::from_wkb(b)).collect::<Result<Vec<_>, _>>()?;
        CfPolygons::from_geometries(&geometries)
    })?;
    Ok((
        PyArray1::from_vec(py, cf.x),
        PyArray1::from_vec(py, cf.y),
        PyArray1::from_vec(py, cf.node_count),
        PyArray1::from_vec(py, cf.part_node_count),
        PyArray1::from_vec(py, cf.interior_ring),
    ))
}

/// The WKB polygons of CF-1.8 arrays, as `_polygons_to_cf` gives them. Private.
#[pyfunction]
fn _polygons_from_cf<'py>(
    py: Python<'py>,
    x: PyReadonlyArray1<'py, f64>,
    y: PyReadonlyArray1<'py, f64>,
    node_count: PyReadonlyArray1<'py, i32>,
    part_node_count: PyReadonlyArray1<'py, i32>,
    interior_ring: PyReadonlyArray1<'py, i32>,
) -> PyResult<Vec<Bound<'py, PyBytes>>> {
    let cf = CfPolygons {
        x: x.as_array().to_vec(),
        y: y.as_array().to_vec(),
        node_count: node_count.as_array().to_vec(),
        part_node_count: part_node_count.as_array().to_vec(),
        interior_ring: interior_ring.as_array().to_vec(),
    };
    let wkb: Vec<Vec<u8>> = with_warnings(py, move || Ok(cf.to_geometries()?.iter().map(Geometry::to_wkb).collect()))?;
    Ok(wkb.iter().map(|b| PyBytes::new(py, b)).collect())
}
