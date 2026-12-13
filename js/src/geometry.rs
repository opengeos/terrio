//! Single-geometry parsing and serialization (`Geometry`: GML 3.2, WKB, WKT, curve conversion).

use crate::{js_err, parse_options};
use serde::Deserialize;
use terrio::crs::SpatialRef;
use terrio::{
    Geometry as CoreGeometry, GmlCompoundCurve, GmlGeometryOptions, GmlGeometryReadOptions, GmlSrsNameFormat, GmlSwapCoordinates,
};
use wasm_bindgen::prelude::*;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FromGmlJsOptions {
    swap_coordinates: Option<String>,
    invert_axis_order_if_lat_long: Option<bool>,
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
    /// Options: `{ swapCoordinates?: "auto" | "yes" | "no", invertAxisOrderIfLatLong?: boolean }`.
    #[wasm_bindgen(js_name = fromGml)]
    pub fn from_gml(gml: &str, options: JsValue) -> Result<JsGeometry, JsError> {
        let o: FromGmlJsOptions = parse_options(&options)?;
        let read_options = GmlGeometryReadOptions {
            swap_coordinates: o.swap_coordinates.as_deref().map(GmlSwapCoordinates::parse).transpose().map_err(js_err)?.unwrap_or_default(),
            invert_axis_order_if_lat_long: o.invert_axis_order_if_lat_long.unwrap_or(true),
        };
        let inner = CoreGeometry::from_gml_with_options(gml, &read_options).map_err(js_err)?;
        Ok(Self { inner })
    }

    /// Decodes a geometry from ISO WKB or EWKB bytes, preserving circular-arc curves and Z/M.
    #[wasm_bindgen(js_name = fromWkb)]
    pub fn from_wkb(data: &[u8]) -> Result<JsGeometry, JsError> {
        let inner = CoreGeometry::from_wkb(data).map_err(terrio::Error::from).map_err(js_err)?;
        Ok(Self { inner })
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

    /// Encodes this geometry as little-endian ISO WKB bytes, preserving curves and Z/M.
    #[wasm_bindgen(js_name = toWkb)]
    pub fn to_wkb(&self) -> Vec<u8> {
        self.inner.to_wkb()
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

    /// Geometry type name (`"Point"`, `"CircularString"`, `"CompoundCurve"`, ...).
    #[wasm_bindgen(getter, js_name = geometryType)]
    pub fn geometry_type(&self) -> String {
        self.inner.geom_type().as_str().to_string()
    }

    /// Whether this geometry is a curve type or contains a curve member.
    #[wasm_bindgen(getter, js_name = isCurved)]
    pub fn is_curved(&self) -> bool {
        self.inner.is_curved()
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

    /// Exact bounding box `[minX, minY, maxX, maxY]`, or `undefined` when empty.
    #[wasm_bindgen(getter)]
    pub fn bounds(&self) -> Option<Vec<f64>> {
        self.inner.bbox().map(|b| vec![b.min_x, b.min_y, b.max_x, b.max_y])
    }
}
