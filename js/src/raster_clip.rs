//! Raster clipping through the shared core (`gdal raster clip`).
#[cfg(feature = "vector-ops")]
use crate::ops::{file_bytes, input_lazy_raster, invalid, split_options, srs};
#[cfg(feature = "vector-ops")]
use crate::parse_options;
#[cfg(feature = "vector-ops")]
use crate::vector_clip::template_region;
use crate::{Dataset, js_err};
#[cfg(feature = "vector-ops")]
use serde::Deserialize;
#[cfg(feature = "vector-ops")]
use terrio::ops::raster_clip::{ClipExtent, RasterClipOptions, clip_lazy};
#[cfg(feature = "vector-ops")]
use terrio::ops::vector_clip::{ClipRegion, ClipTemplateOptions};
use wasm_bindgen::prelude::*;

#[cfg(feature = "vector-ops")]
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct Args {
    bbox: Option<[f64; 4]>,
    bbox_crs: Option<String>,
    geometry: Option<serde_json::Value>,
    geometry_crs: Option<String>,
    like_layer: Option<String>,
    like_where: Option<String>,
    like_sql: Option<String>,
    only_bbox: bool,
    allow_bbox_outside_source: bool,
    add_alpha: bool,
}

/// Clips a raster to a bounding box or polygon, like `terrio raster-clip` (GDAL's
/// `gdal raster clip`).
///
/// Supply exactly one of `bbox: [xmin, ymin, xmax, ymax]` (in `bboxCrs` or the raster's CRS),
/// `geometry` (polygon WKT or GeoJSON text/object, in `geometryCrs` or WGS84 for GeoJSON / the
/// raster's CRS for WKT), or `like` (vector/raster `Dataset`, uploaded bytes, or GeoJSON).
/// `likeLayer`, `likeWhere` and `likeSql` select/filter a vector template.
///
/// A bounding box, any region with `onlyBbox: true`, or an axis-aligned rectangular polygon keeps
/// the window it covers and, without `addAlpha`, preserves any source dataset mask. Any other polygon, or
/// `addAlpha: true`, keeps pixels touched by the polygon and sets the rest to nodata (or 0 without
/// one; alpha 0 with `addAlpha: true`). Pass `allowBboxOutsideSource: true` to allow the region to
/// extend beyond the raster.
#[wasm_bindgen(js_name=clipRaster)]
pub fn clip_raster(src: JsValue, options: JsValue) -> Result<Dataset, JsError> {
    #[cfg(feature = "vector-ops")]
    {
        let (rest, taken) = split_options(&options, &["like"])?;
        let args: Args = parse_options(&rest)?;
        let like = taken[0].as_ref();
        if usize::from(args.bbox.is_some()) + usize::from(args.geometry.is_some()) + usize::from(like.is_some()) != 1 {
            return Err(invalid("provide exactly one of bbox, geometry or like"));
        }
        if args.bbox_crs.is_some() && args.bbox.is_none() {
            return Err(invalid("bboxCrs requires bbox"));
        }
        if args.geometry_crs.is_some() && args.geometry.is_none() {
            return Err(invalid("geometryCrs requires geometry"));
        }
        if like.is_none() && (args.like_layer.is_some() || args.like_where.is_some() || args.like_sql.is_some()) {
            return Err(invalid("likeLayer/Where/Sql require like"));
        }
        let extent = if let Some(bbox) = args.bbox {
            ClipExtent::Bbox(bbox, srs(args.bbox_crs.as_deref())?)
        } else if let Some(geometry) = args.geometry {
            let text = match geometry {
                serde_json::Value::String(s) => s,
                g => g.to_string(),
            };
            ClipExtent::Region(ClipRegion::parse(&text, srs(args.geometry_crs.as_deref())?).map_err(js_err)?)
        } else {
            let template = ClipTemplateOptions { layer: args.like_layer, where_clause: args.like_where, sql: args.like_sql };
            ClipExtent::Region(template_region(like.expect("checked above"), &template)?)
        };
        let o = RasterClipOptions {
            extent,
            only_bbox: args.only_bbox,
            allow_outside: args.allow_bbox_outside_source,
            add_alpha: args.add_alpha,
        };
        let mut raster = match file_bytes(&src) {
            Some((bytes, name)) if Dataset::lookup(&src).is_none() => {
                terrio::memory::open_raster_lazy_bytes_or_whole(bytes, &name).map_err(js_err)?.into_lazy()
            }
            _ => input_lazy_raster(&src)?,
        };
        let (out, mask) = clip_lazy(&mut raster, &o).map_err(js_err)?;
        let result = match mask {
            Some(mask) => terrio::LazyRaster::from_masked_dataset(out, mask).map_err(js_err)?,
            None => terrio::LazyRaster::from(out),
        };
        Ok(Dataset::from_lazy(result))
    }
    #[cfg(not(feature = "vector-ops"))]
    {
        let _ = (src, options);
        Err(js_err(crate::not_built("vector-ops")))
    }
}
