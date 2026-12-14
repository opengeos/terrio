//! Single-geometry parsing and serialization (`Geometry`: GML 3.2, GeoJSON / JSON-FG, ISO WKB /
//! PostGIS EWKB, WKT, curve conversion, single <-> multi, reprojection).

use crate::{js_err, parse_options};
use serde::Deserialize;
use terrio::crs::{SpatialRef, TransformOptions};
use terrio::ops::vector_geom::GeometryTypeSpec;
use terrio::{
    GeoJsonGeometryOptions, Geometry as CoreGeometry, GmlCompoundCurve, GmlGeometryOptions, GmlGeometryReadOptions, GmlSrsNameFormat,
    GmlSwapCoordinates,
};
use wasm_bindgen::prelude::*;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FromGmlJsOptions {
    swap_coordinates: Option<String>,
    invert_axis_order_if_lat_long: Option<bool>,
    accept_unclosed_ring: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToGmlJsOptions {
    crs: Option<String>,
    srs_name_format: Option<String>,
    gml_id: Option<String>,
    namespace_decl: Option<bool>,
    compound_curve: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToGeoJsonJsOptions {
    allow_curve: Option<bool>,
    rfc7946: Option<bool>,
    max_angle_step_deg: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReprojectJsOptions {
    s_coord_epoch: Option<f64>,
    t_coord_epoch: Option<f64>,
    allow_ballpark: Option<bool>,
    only_best: Option<bool>,
    promote_to_3d: Option<bool>,
}

/// A single vector geometry (OGC Simple Features and ISO SQL/MM circular-arc curve types).
#[wasm_bindgen(js_name = Geometry)]
pub struct JsGeometry {
    inner: CoreGeometry,
}

#[wasm_bindgen(js_class = Geometry)]
impl JsGeometry {
    /// Parses a single GML 2 or GML 3.2 geometry element (`<gml:Point>`, `<gml:Curve>`,
    /// `<gml:Polygon>`, `<gml:Surface>`, `<gml:MultiCurve>`, `<gml:MultiSurface>`, ...).
    ///
    /// Options: `{ swapCoordinates?: "auto" | "yes" | "no", invertAxisOrderIfLatLong?: boolean,
    /// acceptUnclosedRing?: boolean }`.
    #[wasm_bindgen(js_name = fromGml)]
    pub fn from_gml(gml: &str, options: JsValue) -> Result<JsGeometry, JsError> {
        let o: FromGmlJsOptions = parse_options(&options)?;
        let read_options = GmlGeometryReadOptions {
            swap_coordinates: o.swap_coordinates.as_deref().map(GmlSwapCoordinates::parse).transpose().map_err(js_err)?.unwrap_or_default(),
            invert_axis_order_if_lat_long: o.invert_axis_order_if_lat_long.unwrap_or(true),
            accept_unclosed_ring: o.accept_unclosed_ring.unwrap_or(true),
        };
        let inner = CoreGeometry::from_gml_with_options(gml, &read_options).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Parses a single GeoJSON or JSON-FG geometry JSON string (including `CircularString`,
    /// `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`).
    #[wasm_bindgen(js_name = fromGeojson)]
    pub fn from_geojson(geojson: &str) -> Result<JsGeometry, JsError> {
        let inner = CoreGeometry::from_geojson(geojson).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Decodes a geometry from ISO WKB or EWKB bytes, preserving circular-arc curves and Z/M.
    #[wasm_bindgen(js_name = fromWkb)]
    pub fn from_wkb(data: &[u8]) -> Result<JsGeometry, JsError> {
        let inner = CoreGeometry::from_wkb(data).map_err(terrio::Error::from).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Reads the embedded SRID from a PostGIS EWKB payload, or returns `undefined` for ISO WKB /
    /// EWKB without an SRID.
    #[wasm_bindgen(js_name = ewkbSrid)]
    pub fn ewkb_srid(data: &[u8]) -> Result<Option<i32>, JsError> {
        let (_, srid) = CoreGeometry::from_ewkb(data).map_err(terrio::Error::from).map_err(js_err)?;
        Ok(srid)
    }

    /// Parses a geometry from WKT / ISO WKT text (including circular-arc curve types).
    #[wasm_bindgen(js_name = fromWkt)]
    pub fn from_wkt(wkt: &str) -> Result<JsGeometry, JsError> {
        let inner = CoreGeometry::from_wkt(wkt).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Serializes this geometry to a GML 3.2 element.
    ///
    /// Options: `{ crs?: string, srsNameFormat?: "short" | "ogc_urn" | "ogc_url", gmlId?: string,
    /// namespaceDecl?: boolean, compoundCurve?: "composite_curve" | "curve" }`.
    #[wasm_bindgen(js_name = toGml)]
    pub fn to_gml(&self, options: JsValue) -> Result<String, JsError> {
        let o: ToGmlJsOptions = parse_options(&options)?;
        let gml_options = GmlGeometryOptions {
            gml_id: o.gml_id,
            namespace_decl: o.namespace_decl.unwrap_or(false),
            crs: o.crs.as_deref().map(SpatialRef::parse_literal).transpose().map_err(js_err)?,
            srs_name_format: o.srs_name_format.as_deref().map(GmlSrsNameFormat::parse).transpose().map_err(js_err)?.unwrap_or_default(),
            compound_curve: o.compound_curve.as_deref().map(GmlCompoundCurve::parse).transpose().map_err(js_err)?.unwrap_or_default(),
        };
        self.inner.to_gml(&gml_options).map_err(js_err)
    }

    /// Serializes this geometry to a GeoJSON or JSON-FG JSON string.
    ///
    /// Options: `{ allowCurve?: boolean, rfc7946?: boolean, maxAngleStepDeg?: number }`.
    #[wasm_bindgen(js_name = toGeojson)]
    pub fn to_geojson(&self, options: JsValue) -> Result<String, JsError> {
        let o: ToGeoJsonJsOptions = parse_options(&options)?;
        let gj_options = GeoJsonGeometryOptions {
            allow_curve: o.allow_curve.unwrap_or(false),
            rfc7946: o.rfc7946.unwrap_or(false),
            max_angle_step_deg: o.max_angle_step_deg,
        };
        self.inner.to_geojson(&gj_options).map_err(js_err)
    }

    /// Serializes this geometry to a JSON-FG JSON string, preserving circular-arc curve types.
    #[wasm_bindgen(js_name = toJsonfg)]
    pub fn to_jsonfg(&self) -> Result<String, JsError> {
        self.inner.to_jsonfg().map_err(js_err)
    }

    /// Encodes this geometry as little-endian ISO WKB bytes, preserving curves and Z/M.
    #[wasm_bindgen(js_name = toWkb)]
    pub fn to_wkb(&self) -> Vec<u8> {
        self.inner.to_wkb()
    }

    /// Encodes this geometry as little-endian PostGIS EWKB bytes with an optional SRID.
    #[wasm_bindgen(js_name = toEwkb)]
    pub fn to_ewkb(&self, srid: Option<i32>) -> Vec<u8> {
        self.inner.to_ewkb(srid)
    }

    /// Formats this geometry as ISO WKT text.
    #[wasm_bindgen(js_name = toWkt)]
    pub fn to_wkt(&self) -> String {
        self.inner.to_wkt()
    }

    /// Returns a linear OGC Simple Features equivalent, interpolating any circular arcs.
    #[wasm_bindgen(js_name = toLinear)]
    pub fn to_linear(&self, max_angle_step_deg: Option<f64>) -> Result<JsGeometry, JsError> {
        let inner = match max_angle_step_deg {
            Some(step) => {
                if !step.is_finite() || step <= 0.0 {
                    return Err(js_err(terrio::Error::InvalidArgument("maxAngleStepDeg must be a positive finite number".into())));
                }
                self.inner.to_linear_with_step(step)
            }
            None => self.inner.to_linear(),
        };
        Ok(Self { inner })
    }

    /// Promotes a linear geometry to its curved counterpart.
    #[wasm_bindgen(js_name = toCurve)]
    pub fn to_curve(&self) -> JsGeometry {
        Self { inner: self.inner.to_curve() }
    }

    /// Promotes a single-part geometry to its multi-part counterpart, preserving circular arcs.
    #[wasm_bindgen(js_name = toMulti)]
    pub fn to_multi(&self) -> JsGeometry {
        Self { inner: self.inner.to_multi() }
    }

    /// Unwraps a single-member multi-part geometry to its single-part member, preserving arcs.
    #[wasm_bindgen(js_name = toSingle)]
    pub fn to_single(&self) -> JsGeometry {
        Self { inner: self.inner.to_single() }
    }

    /// Converts this geometry toward `geometryType` (such as `"MultiCurve"`, `"CurvePolygon"`,
    /// `"MultiPolygon"`), matching GDAL's `OGRGeometryFactory::forceTo`.
    #[wasm_bindgen(js_name = forceTo)]
    pub fn force_to(&self, geometry_type: &str) -> Result<JsGeometry, JsError> {
        let spec = GeometryTypeSpec::parse(geometry_type).map_err(js_err)?;
        Ok(Self { inner: self.inner.force_to_spec(spec) })
    }

    /// Reprojects every coordinate (including circular-arc control points) from `srcCrs` to `dstCrs`.
    ///
    /// Options: `{ sCoordEpoch?: number, tCoordEpoch?: number, allowBallpark?: boolean,
    /// onlyBest?: boolean, promoteTo3d?: boolean }`.
    pub fn reproject(&self, src_crs: &str, dst_crs: &str, options: JsValue) -> Result<JsGeometry, JsError> {
        let o: ReprojectJsOptions = parse_options(&options)?;
        let src = SpatialRef::parse_literal(src_crs).map_err(js_err)?;
        let dst = SpatialRef::parse_literal(dst_crs).map_err(js_err)?;
        let opts = TransformOptions {
            source_coordinate_epoch: o.s_coord_epoch,
            target_coordinate_epoch: o.t_coord_epoch,
            allow_ballpark: o.allow_ballpark,
            only_best: o.only_best.unwrap_or(false),
            promote_to_3d: o.promote_to_3d.unwrap_or(false),
        };
        let inner = self.inner.reproject(&src, &dst, &opts).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Geometry type name (`"Point"`, `"CircularString"`, `"CompoundCurve"`, ...).
    #[wasm_bindgen(getter, js_name = geometryType)]
    pub fn geometry_type(&self) -> String {
        self.inner.geom_type().as_str().to_string()
    }

    /// Whether this geometry is a curve type or contains a curve member
    /// (matching GDAL 3.13.3's `HasCurveGeometry(false)`).
    #[wasm_bindgen(getter, js_name = isCurved)]
    pub fn is_curved(&self) -> bool {
        self.inner.is_curved()
    }

    /// Whether this geometry is or contains a circular arc (`CircularString`),
    /// matching GDAL 3.13.3's `HasCurveGeometry(true)`.
    #[wasm_bindgen(getter, js_name = hasArcs)]
    pub fn has_arcs(&self) -> bool {
        self.inner.has_arcs()
    }

    /// Whether this geometry has no coordinates or components.
    #[wasm_bindgen(getter, js_name = isEmpty)]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Whether any coordinate has a Z value.
    #[wasm_bindgen(getter, js_name = hasZ)]
    pub fn has_z(&self) -> bool {
        self.inner.has_z()
    }

    /// Whether any coordinate has an M value.
    #[wasm_bindgen(getter, js_name = hasM)]
    pub fn has_m(&self) -> bool {
        self.inner.has_m()
    }

    /// Exact bounding box `[minX, minY, maxX, maxY]`, or `undefined` when empty.
    #[wasm_bindgen(getter)]
    pub fn bounds(&self) -> Option<Vec<f64>> {
        self.inner.bbox().map(|b| vec![b.min_x, b.min_y, b.max_x, b.max_y])
    }
}
