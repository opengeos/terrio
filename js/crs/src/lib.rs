// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The npm package `terrio-crs`: terrio's coordinate reference system engine alone, in
//! WebAssembly. Its functions are those of `terrio-js` with the same names and results, so a page
//! that only transforms coordinates or describes CRSs loads this module instead of the full one.

use terrio_crs_js_bindings::Standalone;
use wasm_bindgen::prelude::*;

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
    terrio_crs_js_bindings::transform_points::<Standalone>(xs, ys, src_crs, dst_crs, zs, options)
}

/// Makes a datum shift or geoid grid (NTv2 `.gsb`, GTX, or a PROJ GeoTIFF grid from
/// https://cdn.proj.org such as `us_noaa_conus.tif`) available under its name, from its bytes,
/// for the transformations that use it. The module fetches no grid itself.
#[wasm_bindgen(js_name = registerGrid)]
pub fn register_grid(name: &str, bytes: Vec<u8>) {
    terrio_crs_js_bindings::register_grid::<Standalone>(name, bytes);
}

/// The coordinate operation used at `(x, y, z)` (`{ name, accuracy, grids, ballpark }`), as
/// PROJ's `proj_trans_get_last_used_operation` reports it, or `undefined` between CRSs of one
/// datum without a vertical change. Accepts the same options as `transformPoints`.
#[wasm_bindgen(js_name = operationAt)]
pub fn operation_at(x: f64, y: f64, src_crs: &str, dst_crs: &str, z: Option<f64>, options: JsValue) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::operation_at::<Standalone>(x, y, src_crs, dst_crs, z, options)
}

/// The grids the best horizontal/vertical operation at `(x, y, z)` needs (missing ones included),
/// with where to download them (`[{ name, url, direct_download, open_license, available,
/// optional }]`), as PROJ's `proj_coordoperation_get_grid_used` reports them. Ignores
/// `allowBallpark` and `onlyBest` so callers sharing a `transformPoints` options object can
/// discover missing grids before registering them.
#[wasm_bindgen(js_name = bestOperationGridsAt)]
pub fn best_operation_grids_at(x: f64, y: f64, src_crs: &str, dst_crs: &str, z: Option<f64>, options: JsValue) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::best_operation_grids_at::<Standalone>(x, y, src_crs, dst_crs, z, options)
}

/// The grids the best 3D operation at `(x, y, z)` needs (missing ones included), including geoid
/// models and horizontal routes through a geoid model's CRS. Ignores `allowBallpark` and
/// `onlyBest` so missing grids can be discovered before registration.
#[wasm_bindgen(js_name = bestOperationGrids3dAt)]
pub fn best_operation_grids_3d_at(
    x: f64,
    y: f64,
    src_crs: &str,
    dst_crs: &str,
    z: Option<f64>,
    options: JsValue,
) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::best_operation_grids_3d_at::<Standalone>(x, y, src_crs, dst_crs, z, options)
}

/// Describes a CRS: `{ epsg, esri, authority, name, geographic, geocentric, wkt }` (`esri`: the
/// ESRI code of a CRS without EPSG code; `authority`: `["EPSG", 4326]`).
#[wasm_bindgen(js_name = describeCrs)]
pub fn describe_crs(crs: &str) -> Result<JsValue, JsError> {
    terrio_crs_js_bindings::describe_crs::<Standalone>(crs)
}

/// The CRSs of the registries the module carries (EPSG, ESRI and IAU_2015), for searchable CRS
/// pickers, as GDAL's `OSRGetCRSInfoListFromDatabase` describes them (PROJ 9.9.1's database, EPSG
/// v13.108): `[{ authority, code, name, kind, deprecated, replaced_by, area_name, bounds,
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
    terrio_crs_js_bindings::list_crs::<Standalone>(text, options)
}

/// The PROJJSON v0.7 of a CRS; throws for a CRS it would describe wrongly.
#[wasm_bindgen(js_name = crsToProjjson)]
pub fn crs_to_projjson(crs: &str) -> Result<String, JsError> {
    terrio_crs_js_bindings::crs_to_projjson::<Standalone>(crs)
}

/// The PROJ string of a CRS as PROJ 9.9.1 writes it (`projinfo -o PROJ`), `undefined` for a CRS
/// PROJ has none for (an engineering CRS). Like PROJ's, it leaves out the datum transformation of
/// an EPSG CRS: keep the code or WKT to keep the CRS.
#[wasm_bindgen(js_name = crsToProj4)]
pub fn crs_to_proj4(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_proj4::<Standalone>(crs)
}

/// The PROJ string GDAL 3.13.3 writes for a CRS (`OSRExportToProj4`): `crsToProj4`'s without
/// `+type=crs`, and for an EPSG or ESRI code (or a WKT whose root names one) with what GDAL adds:
/// the datum transformation to WGS 84 as `+towgs84`, where PROJ finds a single one for the CRS's
/// area of use, and a compound CRS's geoid model as `+geoidgrids` and `+geoid_crs`.
/// `undefined` where `crsToProj4` is.
#[wasm_bindgen(js_name = crsToProj4Gdal)]
pub fn crs_to_proj4_gdal(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_proj4_gdal::<Standalone>(crs)
}

/// The WKT 1 of a CRS without GDAL's `EXTENSION["PROJ4", ...]`, for formats whose readers ignore
/// it (a `.prj` file), as PROJ 9.9.1 exports `WKT1_GDAL`; `undefined` where WKT 1 needs the
/// extension (a datum grid) or PROJ writes no WKT 1 (a geographic 3D CRS).
#[wasm_bindgen(js_name = crsToWkt1Strict)]
pub fn crs_to_wkt1_strict(crs: &str) -> Result<Option<String>, JsError> {
    terrio_crs_js_bindings::crs_to_wkt1_strict::<Standalone>(crs)
}

/// Whether two CRS definitions describe the same coordinate reference system, matching GDAL 3.12.1's
/// `OSRIsSameEx` (`ignoreAxisOrder` defaults to `false`).
#[wasm_bindgen(js_name = crsEquals)]
pub fn crs_equals(a: &str, b: &str, ignore_axis_order: Option<bool>) -> Result<bool, JsError> {
    terrio_crs_js_bindings::crs_equals::<Standalone>(a, b, ignore_axis_order)
}

/// Takes the warnings recorded since the previous call, oldest first: a datum grid a
/// transformation would have used but that was not registered, a ballpark transformation.
#[wasm_bindgen(js_name = takeWarnings)]
pub fn take_warnings() -> js_sys::Array {
    terrio_crs_js_bindings::take_warnings::<Standalone>()
}

/// The version of the package, which is that of the `terrio-crs` crate it is built from.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

/// The version of the EPSG registry the module carries (`v13.108`).
#[wasm_bindgen(js_name = epsgVersion)]
pub fn epsg_version() -> String {
    terrio_crs::EPSG_VERSION.into()
}
