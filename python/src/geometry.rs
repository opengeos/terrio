//! Single-geometry parsing and serialization (`Geometry`: GML 3.2, WKB, WKT, curve conversion).

use crate::{PyResultExt, invalid, with_warnings};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use terrio::crs::SpatialRef;
use terrio::{Geometry, GmlCompoundCurve, GmlGeometryOptions, GmlGeometryReadOptions, GmlSrsNameFormat, GmlSwapCoordinates};

/// Registers the `Geometry` class on the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyGeometry>()?;
    Ok(())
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
    #[pyo3(signature = (gml, *, swap_coordinates="auto", invert_axis_order_if_lat_long=true))]
    fn from_gml(py: Python<'_>, gml: &str, swap_coordinates: &str, invert_axis_order_if_lat_long: bool) -> PyResult<Self> {
        let options =
            GmlGeometryReadOptions { swap_coordinates: GmlSwapCoordinates::parse(swap_coordinates).py()?, invert_axis_order_if_lat_long };
        let owned = gml.to_owned();
        let inner = with_warnings(py, move || Geometry::from_gml_with_options(&owned, &options))?;
        Ok(Self { inner })
    }

    /// Decodes a geometry from ISO WKB or EWKB bytes, preserving circular-arc curves and Z/M.
    ///
    /// Args:
    ///     data: The WKB bytes.
    ///
    /// Returns:
    ///     Geometry: The decoded geometry.
    #[staticmethod]
    fn from_wkb(data: &[u8]) -> PyResult<Self> {
        let inner = Geometry::from_wkb(data).map_err(terrio::Error::from).py()?;
        Ok(Self { inner })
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
        let options = GmlGeometryOptions {
            gml_id,
            namespace_decl,
            crs: crs.map(SpatialRef::parse_literal).transpose().py()?,
            srs_name_format: GmlSrsNameFormat::parse(srs_name_format).py()?,
            compound_curve: GmlCompoundCurve::parse(compound_curve).py()?,
        };
        let geom = self.inner.clone();
        with_warnings(py, move || geom.to_gml(&options))
    }

    /// Encodes this geometry as little-endian ISO WKB bytes, preserving circular-arc curves and
    /// Z/M dimensions.
    ///
    /// Returns:
    ///     bytes: The ISO WKB payload.
    fn to_wkb<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.to_wkb())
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
        let inner = match max_angle_step_deg {
            Some(step) => {
                if !step.is_finite() || step <= 0.0 {
                    return Err(invalid("max_angle_step_deg must be a positive finite number"));
                }
                self.inner.to_linear_with_step(step)
            }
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

    /// The geometry type name (`"Point"`, `"CircularString"`, `"CompoundCurve"`,
    /// `"CurvePolygon"`, `"MultiCurve"`, `"MultiSurface"`, ...).
    #[getter]
    fn geometry_type(&self) -> &'static str {
        self.inner.geom_type().as_str()
    }

    /// Whether this geometry is a curve type or contains a curve member.
    #[getter]
    fn is_curved(&self) -> bool {
        self.inner.is_curved()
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
