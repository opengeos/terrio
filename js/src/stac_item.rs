//! The options of `stacItem`, for rasters and point clouds.
use crate::parse_options;
use serde::Deserialize;
use terrio::stac_item::StacItemOptions;
use wasm_bindgen::prelude::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct Args {
    id: Option<String>,
    datetime: Option<String>,
    start_datetime: Option<String>,
    end_datetime: Option<String>,
    collection: Option<String>,
    collection_url: Option<String>,
    properties: serde_json::Map<String, serde_json::Value>,
    a_srs: Option<String>,
    with_proj: bool,
    with_raster: bool,
    with_eo: bool,
    with_pointcloud: bool,
    with_classification: bool,
    extensions: Vec<String>,
    asset_name: Option<String>,
    asset_href: Option<String>,
    asset_media_type: Option<String>,
    asset_roles: Option<Vec<String>>,
    stats: Option<String>,
    densify_geom: usize,
    geom_precision: Option<u8>,
}

pub(crate) fn options(options: &JsValue) -> Result<StacItemOptions, JsError> {
    let a: Args = parse_options(options)?;
    let defaults = StacItemOptions::default();
    Ok(StacItemOptions {
        id: a.id,
        datetime: a.datetime,
        start_datetime: a.start_datetime,
        end_datetime: a.end_datetime,
        collection: a.collection,
        collection_url: a.collection_url,
        properties: a.properties,
        assign_srs: crate::ops::srs(a.a_srs.as_deref())?,
        projection: a.with_proj,
        raster: a.with_raster,
        eo: a.with_eo,
        pointcloud: a.with_pointcloud,
        classification: a.with_classification,
        extensions: a.extensions,
        asset_name: a.asset_name.unwrap_or(defaults.asset_name),
        asset_href: a.asset_href,
        asset_media_type: a.asset_media_type,
        asset_roles: a.asset_roles.unwrap_or(defaults.asset_roles),
        statistics: a.stats.map_or(Ok(defaults.statistics), |s| s.parse()).map_err(crate::js_err)?,
        densify: a.densify_geom,
        precision: a.geom_precision,
    })
}
