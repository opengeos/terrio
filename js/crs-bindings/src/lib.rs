// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Shared JavaScript/WebAssembly CRS binding glue for `terrio-js` (`js`) and `terrio-crs`
//! (`js/crs`). No WebAssembly exports: each package exports its own `#[wasm_bindgen]` functions
//! backed by its [`CrsBackend`] implementation.

use serde::Deserialize;
use terrio_crs::CrsKind;
pub use terrio_crs::{CoordinateOperation, CrsEntry, CrsQuery, GridUse, SpatialRef, TransformOptions};
use wasm_bindgen::prelude::*;

/// Host hooks for the shared CRS bindings.
///
/// [`Standalone`] calls `terrio-crs` directly for the `terrio-crs` npm package; `terrio-js`
/// implements this through `terrio::crs` so terrio's host hooks run and CRS warnings are recorded
/// in `terrio::warnings` alongside driver warnings.
pub trait CrsBackend {
    /// Coordinate transformer produced by this backend.
    type Transformer;
    /// Error returned by this backend.
    type Error: std::fmt::Display;

    /// Parses a literal CRS definition without reading local files.
    fn parse_literal(crs: &str) -> Result<SpatialRef, Self::Error>;
    /// Builds a coordinate transformer with the given options.
    fn transformer(src: &SpatialRef, dst: &SpatialRef, opts: &TransformOptions) -> Result<Self::Transformer, Self::Error>;
    /// Transforms a 2D coordinate pair.
    fn transform(t: &Self::Transformer, x: f64, y: f64) -> Result<(f64, f64), Self::Error>;
    /// Transforms a 3D coordinate triple.
    fn transform_3d(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<(f64, f64, f64), Self::Error>;
    /// Inspects the coordinate operation used at `(x, y, z)`, or `None` when none is needed.
    fn operation_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Option<CoordinateOperation>, Self::Error>;
    /// Lists the grids the best horizontal/vertical operation at `(x, y, z)` needs.
    fn best_operation_grids_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>, Self::Error>;
    /// Lists the grids the best 3D operation at `(x, y, z)` needs, including geoid models.
    fn best_operation_grids_3d_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>, Self::Error>;
    /// Registers a datum shift or geoid grid by name from its bytes.
    fn register_grid(name: &str, bytes: Vec<u8>);
    /// Lists registry CRSs matching `query`.
    fn list_crs(query: &CrsQuery) -> Vec<CrsEntry>;
    /// Compares two literal CRS definitions for semantic equivalence.
    fn is_same_definitions(a: &str, b: &str, ignore_axis_order: bool) -> Result<bool, Self::Error>;
    /// Takes and clears recorded warnings, oldest first.
    fn take_warnings() -> Vec<String>;
    /// Maps a backend error into a JavaScript `Error`.
    fn map_error(e: Self::Error) -> JsError {
        JsError::new(&e.to_string())
    }
}

/// The standalone `terrio-crs` backend, with its own warning sink and default host hooks.
pub struct Standalone;

impl CrsBackend for Standalone {
    type Transformer = terrio_crs::Transformer;
    type Error = terrio_crs::Error;

    fn parse_literal(crs: &str) -> Result<SpatialRef, Self::Error> {
        SpatialRef::parse_literal(crs)
    }

    fn transformer(src: &SpatialRef, dst: &SpatialRef, opts: &TransformOptions) -> Result<Self::Transformer, Self::Error> {
        terrio_crs::Transformer::with_options(src, dst, opts)
    }

    fn transform(t: &Self::Transformer, x: f64, y: f64) -> Result<(f64, f64), Self::Error> {
        t.transform(x, y)
    }

    fn transform_3d(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<(f64, f64, f64), Self::Error> {
        t.transform_3d(x, y, z)
    }

    fn operation_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Option<CoordinateOperation>, Self::Error> {
        t.operation_at(x, y, z)
    }

    fn best_operation_grids_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>, Self::Error> {
        t.best_operation_grids_at(x, y, z)
    }

    fn best_operation_grids_3d_at(t: &Self::Transformer, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>, Self::Error> {
        t.best_operation_grids_3d_at(x, y, z)
    }

    fn register_grid(name: &str, bytes: Vec<u8>) {
        terrio_crs::register_grid(name, bytes);
    }

    fn list_crs(query: &CrsQuery) -> Vec<CrsEntry> {
        terrio_crs::list_crs(query)
    }

    fn is_same_definitions(a: &str, b: &str, ignore_axis_order: bool) -> Result<bool, Self::Error> {
        terrio_crs::SpatialRef::is_same_definitions(a, b, ignore_axis_order)
    }

    fn take_warnings() -> Vec<String> {
        terrio_crs::take_warnings()
    }
}

fn js_err(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

/// A serializable value as a JavaScript value, through JSON.
pub fn to_js<T: serde::Serialize>(value: &T) -> Result<JsValue, JsError> {
    let text = serde_json::to_string(value).map_err(js_err)?;
    js_sys::JSON::parse(&text).map_err(|_| JsError::new("invalid JSON"))
}

/// An options object as `T`; `T::default()` for `undefined` and `null`. A number that is not
/// finite is refused by name: JSON would turn it into `null`, an option left out.
pub fn parse_options<T: serde::de::DeserializeOwned + Default>(options: &JsValue) -> Result<T, JsError> {
    if options.is_undefined() || options.is_null() {
        return Ok(T::default());
    }
    if let Some(object) = options.dyn_ref::<js_sys::Object>() {
        for entry in js_sys::Object::entries(object).iter() {
            let entry = js_sys::Array::from(&entry);
            if entry.get(1).as_f64().is_some_and(|v| !v.is_finite()) {
                let name = entry.get(0).as_string().unwrap_or_default();
                return Err(JsError::new(&format!("options: {name} is not a finite number")));
            }
        }
    }
    let text = js_sys::JSON::stringify(options).ok().and_then(|v| v.as_string()).ok_or_else(|| JsError::new("invalid options"))?;
    serde_json::from_str(&text).map_err(|e| JsError::new(&format!("options: {e}")))
}

/// Options for [`transform_points`], as a JavaScript object.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct TransformPointsOptions {
    allow_ballpark: Option<bool>,
    only_best: bool,
    /// Take the heights of 2D CRSs as ellipsoidal heights, as GDAL does after `PromoteTo3D`.
    promote_to_3d: bool,
    /// The coordinate epoch of the source coordinates (decimal year), for a dynamic source CRS.
    s_coord_epoch: Option<f64>,
    /// The coordinate epoch of the target coordinates, for a dynamic target CRS.
    t_coord_epoch: Option<f64>,
}

/// Transforms coordinates between two CRSs, returning `[xs, ys]` or `[xs, ys, zs]` as
/// `Float64Array`s.
pub fn transform_points<B: CrsBackend>(
    xs: Vec<f64>,
    ys: Vec<f64>,
    src_crs: &str,
    dst_crs: &str,
    zs: Option<Vec<f64>>,
    options: JsValue,
) -> Result<js_sys::Array, JsError> {
    if xs.len() != ys.len() || zs.as_ref().is_some_and(|z| z.len() != xs.len()) {
        return Err(JsError::new("xs, ys and zs differ in length"));
    }
    let o: TransformPointsOptions = parse_options(&options)?;
    let src = B::parse_literal(src_crs).map_err(B::map_error)?;
    let dst = B::parse_literal(dst_crs).map_err(B::map_error)?;
    let opts = TransformOptions {
        source_coordinate_epoch: o.s_coord_epoch,
        target_coordinate_epoch: o.t_coord_epoch,
        allow_ballpark: o.allow_ballpark,
        only_best: o.only_best,
        promote_to_3d: o.promote_to_3d,
    };
    let t = B::transformer(&src, &dst, &opts).map_err(B::map_error)?;
    let (mut ox, mut oy, mut oz) =
        (Vec::with_capacity(xs.len()), Vec::with_capacity(ys.len()), Vec::with_capacity(if zs.is_some() { xs.len() } else { 0 }));
    for (i, (x, y)) in xs.iter().zip(&ys).enumerate() {
        match &zs {
            Some(z) => {
                let (a, b, c) = B::transform_3d(&t, *x, *y, z[i]).map_err(B::map_error)?;
                ox.push(a);
                oy.push(b);
                oz.push(c);
            }
            None => {
                let (a, b) = B::transform(&t, *x, *y).map_err(B::map_error)?;
                ox.push(a);
                oy.push(b);
            }
        }
    }
    let out = js_sys::Array::new();
    out.push(&js_sys::Float64Array::from(&ox[..]));
    out.push(&js_sys::Float64Array::from(&oy[..]));
    if zs.is_some() {
        out.push(&js_sys::Float64Array::from(&oz[..]));
    }
    Ok(out)
}

/// Registers a datum shift or geoid grid under `name`.
pub fn register_grid<B: CrsBackend>(name: &str, bytes: Vec<u8>) {
    B::register_grid(name, bytes);
}

fn build_transformer<B: CrsBackend>(src_crs: &str, dst_crs: &str, o: TransformPointsOptions) -> Result<B::Transformer, JsError> {
    let src = B::parse_literal(src_crs).map_err(B::map_error)?;
    let dst = B::parse_literal(dst_crs).map_err(B::map_error)?;
    let opts = TransformOptions {
        source_coordinate_epoch: o.s_coord_epoch,
        target_coordinate_epoch: o.t_coord_epoch,
        allow_ballpark: o.allow_ballpark,
        only_best: o.only_best,
        promote_to_3d: o.promote_to_3d,
    };
    B::transformer(&src, &dst, &opts).map_err(B::map_error)
}

/// Returns the coordinate operation used at `(x, y, z)` (`{ name, accuracy, grids, ballpark }`),
/// or `undefined` when no datum or vertical transformation is needed.
pub fn operation_at<B: CrsBackend>(
    x: f64,
    y: f64,
    src_crs: &str,
    dst_crs: &str,
    z: Option<f64>,
    options: JsValue,
) -> Result<JsValue, JsError> {
    let o: TransformPointsOptions = parse_options(&options)?;
    let t = build_transformer::<B>(src_crs, dst_crs, o)?;
    let op = B::operation_at(&t, x, y, z.unwrap_or(0.0)).map_err(B::map_error)?;
    match op {
        Some(op) => to_js(&op),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// Lists the grids the best horizontal/vertical operation at `(x, y, z)` needs (missing grids
/// included): `[{ name, url, direct_download, open_license, available, optional }]`.
pub fn best_operation_grids_at<B: CrsBackend>(
    x: f64,
    y: f64,
    src_crs: &str,
    dst_crs: &str,
    z: Option<f64>,
    options: JsValue,
) -> Result<JsValue, JsError> {
    let mut o: TransformPointsOptions = parse_options(&options)?;
    // Clear refusal flags so missing datum/geoid grids are reported rather than rejected at construction.
    o.allow_ballpark = None;
    o.only_best = false;
    let t = build_transformer::<B>(src_crs, dst_crs, o)?;
    let grids = B::best_operation_grids_at(&t, x, y, z.unwrap_or(0.0)).map_err(B::map_error)?;
    to_js(&grids)
}

/// Lists the grids the best 3D operation at `(x, y, z)` needs (missing grids included), including
/// geoid models and horizontal routes through a geoid model's CRS.
pub fn best_operation_grids_3d_at<B: CrsBackend>(
    x: f64,
    y: f64,
    src_crs: &str,
    dst_crs: &str,
    z: Option<f64>,
    options: JsValue,
) -> Result<JsValue, JsError> {
    let mut o: TransformPointsOptions = parse_options(&options)?;
    o.allow_ballpark = None;
    o.only_best = false;
    let t = build_transformer::<B>(src_crs, dst_crs, o)?;
    let grids = B::best_operation_grids_3d_at(&t, x, y, z.unwrap_or(0.0)).map_err(B::map_error)?;
    to_js(&grids)
}

/// Describes a CRS as `{ epsg, esri, authority, name, geographic, geocentric, wkt }`.
pub fn describe_crs<B: CrsBackend>(crs: &str) -> Result<JsValue, JsError> {
    let s = B::parse_literal(crs).map_err(B::map_error)?;
    to_js(&serde_json::json!({
        "epsg": s.epsg,
        "esri": s.esri,
        "authority": s.authority(),
        "name": s.name(),
        "geographic": s.is_geographic(),
        "geocentric": s.is_geocentric(),
        "wkt": s.to_wkt(),
    }))
}

/// One string, or an array of them.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

/// Options for [`list_crs`], as a JavaScript object.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct ListCrsOptions {
    /// An authority (`"EPSG"`, `"ESRI"`, `"IAU_2015"`) or an array of them.
    authority: Option<OneOrMany>,
    /// A kind or an array of kinds.
    kind: Option<OneOrMany>,
    include_deprecated: bool,
}

/// Lists the CRSs of the embedded registries matching `text` and `options`.
pub fn list_crs<B: CrsBackend>(text: Option<String>, options: JsValue) -> Result<JsValue, JsError> {
    let o: ListCrsOptions = parse_options(&options)?;
    let kinds = o.kind.map(OneOrMany::into_vec).unwrap_or_default();
    let kinds = kinds.iter().map(|k| k.parse::<CrsKind>()).collect::<Result<Vec<_>, _>>().map_err(js_err)?;
    let authorities = o.authority.map(OneOrMany::into_vec).unwrap_or_default();
    terrio_crs::check_authorities(&authorities).map_err(js_err)?;
    let query = CrsQuery { authorities, kinds, include_deprecated: o.include_deprecated, text };
    to_js(&B::list_crs(&query))
}

/// Exports a CRS to PROJJSON v0.7.
pub fn crs_to_projjson<B: CrsBackend>(crs: &str) -> Result<String, JsError> {
    B::parse_literal(crs).map_err(B::map_error)?.to_projjson().map_err(js_err)
}

/// Exports a CRS to a PROJ string as PROJ 9.9.1 writes it.
pub fn crs_to_proj4<B: CrsBackend>(crs: &str) -> Result<Option<String>, JsError> {
    B::parse_literal(crs).map(|s| s.to_proj4()).map_err(B::map_error)
}

/// Exports a CRS to a PROJ string as GDAL 3.13.3 writes it (`OSRExportToProj4`).
pub fn crs_to_proj4_gdal<B: CrsBackend>(crs: &str) -> Result<Option<String>, JsError> {
    B::parse_literal(crs).map(|s| s.to_proj4_gdal()).map_err(B::map_error)
}

/// Exports a CRS to WKT 1 without GDAL's `EXTENSION["PROJ4", ...]`.
pub fn crs_to_wkt1_strict<B: CrsBackend>(crs: &str) -> Result<Option<String>, JsError> {
    B::parse_literal(crs).map(|s| s.to_wkt1_strict()).map_err(B::map_error)
}

/// Returns whether two CRS definitions describe the same CRS, matching GDAL 3.12.1's `OSRIsSameEx`.
pub fn crs_equals<B: CrsBackend>(a: &str, b: &str, ignore_axis_order: Option<bool>) -> Result<bool, JsError> {
    B::is_same_definitions(a, b, ignore_axis_order.unwrap_or(false)).map_err(B::map_error)
}

/// Takes the warnings recorded since the previous call, oldest first.
pub fn take_warnings<B: CrsBackend>() -> js_sys::Array {
    B::take_warnings().into_iter().map(JsValue::from).collect()
}
