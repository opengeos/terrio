// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The npm package `terrio-crs`: terrio's coordinate reference system engine alone, in
//! WebAssembly. Its functions are those of `terrio-js` with the same names and results, so a page
//! that only transforms coordinates or describes CRSs loads this module instead of the full one.

use serde::Deserialize;
use terrio_crs::{CrsKind, CrsQuery, SpatialRef, TransformOptions, Transformer};
use wasm_bindgen::prelude::*;

fn js_err(e: terrio_crs::Error) -> JsError {
    JsError::new(&e.to_string())
}

/// A serializable value as a JavaScript value, through JSON.
fn to_js<T: serde::Serialize>(value: &T) -> Result<JsValue, JsError> {
    let text = serde_json::to_string(value).map_err(|e| JsError::new(&e.to_string()))?;
    js_sys::JSON::parse(&text).map_err(|_| JsError::new("invalid JSON"))
}

/// An options object as `T`; `T::default()` for `undefined` and `null`. A number that is not
/// finite is refused by name: JSON would turn it into `null`, an option left out.
fn parse_options<T: serde::de::DeserializeOwned + Default>(options: &JsValue) -> Result<T, JsError> {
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

/// Transforms coordinates between two CRSs (`EPSG:4326`, `EPSG:4326+5773`, WKT, PROJJSON or PROJ
/// strings), x (longitude) first. Returns `[xs, ys]` as two `Float64Array`s, or `[xs, ys, zs]`
/// when `zs` are given. For geocentric CRSs these are Cartesian Z ordinates; use
/// all three arrays to retain XYZ (the 2D call uses input Z=0 and drops output Z).
/// Options: `sCoordEpoch` and `tCoordEpoch`, the coordinate epochs of time-dependent
/// transformations; `allowBallpark`, `onlyBest` and `promoteTo3d`, as GDAL's. Datum shift grids
/// are used once registered with `registerGrid`; `takeWarnings` tells when one was missing.
#[wasm_bindgen(js_name = transformPoints)]
pub fn transform_points(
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
    let src = SpatialRef::parse_literal(src_crs).map_err(js_err)?;
    let dst = SpatialRef::parse_literal(dst_crs).map_err(js_err)?;
    let opts = TransformOptions {
        source_coordinate_epoch: o.s_coord_epoch,
        target_coordinate_epoch: o.t_coord_epoch,
        allow_ballpark: o.allow_ballpark,
        only_best: o.only_best,
        promote_to_3d: o.promote_to_3d,
    };
    let t = Transformer::with_options(&src, &dst, &opts).map_err(js_err)?;
    let (mut ox, mut oy, mut oz) = (Vec::with_capacity(xs.len()), Vec::with_capacity(ys.len()), Vec::new());
    for (i, (x, y)) in xs.iter().zip(&ys).enumerate() {
        match &zs {
            Some(z) => {
                let (a, b, c) = t.transform_3d(*x, *y, z[i]).map_err(js_err)?;
                ox.push(a);
                oy.push(b);
                oz.push(c);
            }
            None => {
                let (a, b) = t.transform(*x, *y).map_err(js_err)?;
                ox.push(a);
                oy.push(b);
            }
        }
    }
    // Before the caller takes them: dropping the transformer would record them too.
    t.flush_warnings();
    let out = js_sys::Array::new();
    out.push(&js_sys::Float64Array::from(&ox[..]));
    out.push(&js_sys::Float64Array::from(&oy[..]));
    if zs.is_some() {
        out.push(&js_sys::Float64Array::from(&oz[..]));
    }
    Ok(out)
}

/// Makes a datum shift or geoid grid (NTv2 `.gsb`, GTX, or a PROJ GeoTIFF grid from
/// https://cdn.proj.org such as `us_noaa_conus.tif`) available under its name, from its bytes,
/// for the transformations that use it. The module fetches no grid itself.
#[wasm_bindgen(js_name = registerGrid)]
pub fn register_grid(name: &str, bytes: Vec<u8>) {
    terrio_crs::register_grid(name, bytes);
}

/// Describes a CRS: `{ epsg, esri, authority, name, geographic, geocentric, wkt }` (`esri`: the
/// ESRI code of a CRS without EPSG code; `authority`: `["EPSG", 4326]`).
#[wasm_bindgen(js_name = describeCrs)]
pub fn describe_crs(crs: &str) -> Result<JsValue, JsError> {
    let s = SpatialRef::parse_literal(crs).map_err(js_err)?;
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

/// The CRSs of the registries the module carries (EPSG, ESRI and IAU_2015), for searchable CRS
/// pickers, as GDAL's `OSRGetCRSInfoListFromDatabase` describes them (PROJ 9.9.0's database, EPSG
/// v13.102): `[{ authority, code, name, kind, deprecated, replaced_by, area_name, bounds,
/// projection_method, celestial_body }]`, in order of authority and code, `bounds` being `[west,
/// south, east, north]` in degrees and `replaced_by` the codes of the CRSs that replace a
/// deprecated EPSG CRS (`[5105]` for EPSG:4855). `` `${authority}:${code}` `` is a CRS the
/// other functions take.
///
/// `text`: words each CRS must match, whatever their case: in the name, or beginning the code or
/// `AUTHORITY:CODE` (`"Albers"`, `"3577"`, `"EPSG:3577"`); every CRS when `undefined`. Options:
/// `authority` (`"EPSG"`, `"ESRI"`, `"IAU_2015"`, or an array), `kind` (`"geographic_2d"`,
/// `"geographic_3d"`, `"geocentric"`, `"projected"`, `"vertical"`, `"compound"`, `"other"`, or an
/// array) and `includeDeprecated`.
#[wasm_bindgen(js_name = listCrs)]
pub fn list_crs(text: Option<String>, options: JsValue) -> Result<JsValue, JsError> {
    let o: ListCrsOptions = parse_options(&options)?;
    let kinds = o.kind.map(OneOrMany::into_vec).unwrap_or_default();
    let kinds = kinds.iter().map(|k| k.parse::<CrsKind>()).collect::<Result<Vec<_>, _>>().map_err(|e| JsError::new(&e.to_string()))?;
    let authorities = o.authority.map(OneOrMany::into_vec).unwrap_or_default();
    terrio_crs::check_authorities(&authorities).map_err(|e| JsError::new(&e.to_string()))?;
    let query = CrsQuery { authorities, kinds, include_deprecated: o.include_deprecated, text };
    to_js(&terrio_crs::list_crs(&query))
}

/// The PROJJSON v0.7 of a CRS; throws for a CRS it would describe wrongly.
#[wasm_bindgen(js_name = crsToProjjson)]
pub fn crs_to_projjson(crs: &str) -> Result<String, JsError> {
    SpatialRef::parse_literal(crs).and_then(|s| s.to_projjson()).map_err(js_err)
}

/// The PROJ string of a CRS as PROJ 9.9.0 writes it (`projinfo -o PROJ`), `undefined` for a CRS
/// PROJ has none for (an engineering CRS). Like PROJ's, it leaves out the datum transformation of
/// an EPSG CRS: keep the code or WKT to keep the CRS.
#[wasm_bindgen(js_name = crsToProj4)]
pub fn crs_to_proj4(crs: &str) -> Result<Option<String>, JsError> {
    SpatialRef::parse_literal(crs).map(|s| s.to_proj4()).map_err(js_err)
}

/// The PROJ string GDAL 3.13.3 writes for a CRS (`OSRExportToProj4`): `crsToProj4`'s without
/// `+type=crs`, and for an EPSG or ESRI code (or a WKT whose root names one) with what GDAL adds:
/// the datum transformation to WGS 84 as `+towgs84`, where PROJ finds a single one for the CRS's
/// area of use, and a compound CRS's geoid model as `+geoidgrids` and `+geoid_crs`.
/// `undefined` where `crsToProj4` is.
#[wasm_bindgen(js_name = crsToProj4Gdal)]
pub fn crs_to_proj4_gdal(crs: &str) -> Result<Option<String>, JsError> {
    SpatialRef::parse_literal(crs).map(|s| s.to_proj4_gdal()).map_err(js_err)
}

/// The WKT 1 of a CRS without GDAL's `EXTENSION["PROJ4", ...]`, for formats whose readers ignore
/// it (a `.prj` file), as PROJ 9.9.0 exports `WKT1_GDAL`; `undefined` where WKT 1 needs the
/// extension (a datum grid) or PROJ writes no WKT 1 (a geographic 3D CRS).
#[wasm_bindgen(js_name = crsToWkt1Strict)]
pub fn crs_to_wkt1_strict(crs: &str) -> Result<Option<String>, JsError> {
    SpatialRef::parse_literal(crs).map(|s| s.to_wkt1_strict()).map_err(js_err)
}

/// Takes the warnings recorded since the previous call, oldest first: a datum grid a
/// transformation would have used but that was not registered, a ballpark transformation.
#[wasm_bindgen(js_name = takeWarnings)]
pub fn take_warnings() -> js_sys::Array {
    terrio_crs::take_warnings().into_iter().map(JsValue::from).collect()
}

/// The version of the package, which is that of the `terrio-crs` crate it is built from.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

/// The version of the EPSG registry the module carries (`v13.102`).
#[wasm_bindgen(js_name = epsgVersion)]
pub fn epsg_version() -> String {
    terrio_crs::EPSG_VERSION.into()
}
