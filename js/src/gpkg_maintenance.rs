//! GeoPackage maintenance for uploaded datasets.
use crate::{js_err, to_js};
use wasm_bindgen::prelude::*;
/// Repack an uploaded /vsimem/ GeoPackage in place and return physical storage counts.
#[wasm_bindgen(js_name=gpkgRepack)]
pub fn gpkg_repack(path: &str) -> Result<JsValue, JsError> {
    to_js(&terrio::gpkg_maintenance::repack(path).map_err(js_err)?)
}
/// Return a compacted copy of a self-contained GeoPackage image.
#[wasm_bindgen(js_name=gpkgRepackBytes)]
pub fn gpkg_repack_bytes(data: &[u8]) -> Result<Vec<u8>, JsError> {
    terrio::gpkg_maintenance::repack_bytes(data).map_err(js_err)
}

/// Validate uploaded GeoPackage bytes. Options: fullCheck, strict, unicodeCase.
#[wasm_bindgen(js_name=validateGpkg)]
pub fn validate_gpkg(bytes: &[u8], options: JsValue) -> Result<JsValue, JsError> {
    let options = validation_options(&options)?;
    to_js(&terrio::validate_gpkg_bytes(bytes, &options).map_err(js_err)?)
}
/// Validate an uploaded /vsimem/ GeoPackage path using the same options/report.
#[wasm_bindgen(js_name=validateGpkgPath)]
pub fn validate_gpkg_path(path: &str, options: JsValue) -> Result<JsValue, JsError> {
    let options = validation_options(&options)?;
    to_js(&terrio::validate_gpkg(path, &options).map_err(js_err)?)
}
fn validation_options(value: &JsValue) -> Result<terrio::GpkgValidationOptions, JsError> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default, deny_unknown_fields, rename_all = "camelCase")]
    struct Options {
        full_check: bool,
        strict: bool,
        unicode_case: bool,
    }
    let options: Options = crate::parse_options(value)?;
    Ok(terrio::GpkgValidationOptions { full_check: options.full_check, strict: options.strict, unicode_case: options.unicode_case })
}

/// The INTERLIS models of an import, `{ "name.ili": Uint8Array }`: none when it is absent.
#[cfg(feature = "sqlite")]
fn interlis_models(models: Option<js_sys::Object>) -> Result<Vec<(String, Vec<u8>)>, JsError> {
    use wasm_bindgen::JsCast;
    let Some(files) = models else { return Ok(Vec::new()) };
    js_sys::Object::entries(&files)
        .iter()
        .map(|entry| {
            let entry: js_sys::Array = entry.unchecked_into();
            let name = entry.get(0).as_string().unwrap_or_default();
            let bytes = entry
                .get(1)
                .dyn_into::<js_sys::Uint8Array>()
                .map_err(|_| JsError::new(&format!("models: '{name}' is not a Uint8Array")))?;
            Ok((name, bytes.to_vec()))
        })
        .collect()
}

/// Import INTERLIS 2.3 (XTF) bytes, up to 256 MiB, as `{ data, report }`: the bytes of a
/// GeoPackage with its relations, and what was written. `epsg` is the CRS of the geometries.
/// `models` is an object of the INTERLIS model files, `{ "name.ili": Uint8Array }`, with which the
/// columns take the types of the model. `ili2db` writes the layout of ili2gpkg instead.
#[cfg(feature = "sqlite")]
#[wasm_bindgen(js_name=importInterlisGpkg)]
pub fn import_interlis_gpkg(
    bytes: &[u8],
    epsg: Option<u32>,
    models: Option<js_sys::Object>,
    ili2db: Option<bool>,
) -> Result<JsValue, JsError> {
    let import = if ili2db == Some(true) { terrio::import_interlis_ili2db_bytes } else { terrio::import_interlis_gpkg_bytes };
    let (data, report) = import(bytes, epsg, &interlis_models(models)?).map_err(js_err)?;
    let out = js_sys::Object::new();
    for (key, value) in [("data", JsValue::from(js_sys::Uint8Array::from(data.as_slice()))), ("report", to_js(&report)?)] {
        js_sys::Reflect::set(&out, &key.into(), &value).map_err(|_| JsError::new("could not build the result"))?;
    }
    Ok(out.into())
}
