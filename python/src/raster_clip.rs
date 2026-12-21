//! `clip_raster`: GDAL's `gdal raster clip`.

use crate::invalid;
use crate::ops::{finish_raster, input_raster, raster_path, srs};
use crate::raster::PyRaster;
use crate::vector_geom::clip_region;
use pyo3::prelude::*;
use terrio::ops::raster_clip::{ClipExtent, RasterClipOptions, clip, clip_lazy};

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(clip_raster, m)?)
}

/// Clips a raster to a bounding box or polygon, like `terrio raster-clip` (GDAL's
/// `gdal raster clip`).
///
/// A bounding box, or a polygon with `only_bbox`, keeps the window it covers. Any other polygon
/// keeps the pixels it touches and sets the rest to nodata (0 when the raster has none).
///
/// Args:
///     src: The raster: a path or a `Raster`.
///     dst: Also write the result to this path.
///     bbox: `(xmin, ymin, xmax, ymax)`, in `bbox_crs` or the raster's CRS.
///     bbox_crs: The CRS of `bbox`.
///     geometry: A polygon or multipolygon: WKT or GeoJSON text, a GeoJSON mapping or a Shapely
///         geometry. GeoJSON defaults to WGS84, WKT and Shapely to the raster's CRS.
///     geometry_crs: The CRS of `geometry`.
///     like: The region of another dataset: a vector path, a `Layer`, a GeoDataFrame, GeoJSON, a
///         raster path or a `Raster` (its extent). Only areal features count.
///     like_layer: The layer of `like` to use.
///     like_where: An OGR SQL WHERE subset of the features of `like`; exclusive with `like_sql`.
///     like_sql: A supported SELECT subset of the features of `like`.
///     only_bbox: Clip to the region's bounding box instead of masking by the polygon.
///     allow_bbox_outside_source: Let the region reach beyond the raster; it is an error otherwise.
///     add_alpha: Add an alpha band, 0 outside the polygon.
///     format: The output format's short name, for `dst`.
///     compress: GeoTIFF/COG compression, for `dst`.
///     tile_size: GeoTIFF/COG tile size, for `dst`.
///     bigtiff: Write a BigTIFF, for `dst`.
///     options: Format-specific creation options, as with `Raster.write(options=...)`.
///
/// Returns:
///     Raster: The clipped raster, in memory.
#[pyfunction]
#[pyo3(signature = (
    src, dst=None, *, bbox=None, bbox_crs=None, geometry=None, geometry_crs=None, like=None, like_layer=None,
    like_where=None, like_sql=None, only_bbox=false, allow_bbox_outside_source=false, add_alpha=false,
    format=None, compress=None, tile_size=None, bigtiff=false, options=None
))]
#[allow(clippy::too_many_arguments)]
fn clip_raster(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    dst: Option<&str>,
    bbox: Option<[f64; 4]>,
    bbox_crs: Option<String>,
    geometry: Option<&Bound<'_, PyAny>>,
    geometry_crs: Option<String>,
    like: Option<&Bound<'_, PyAny>>,
    like_layer: Option<String>,
    like_where: Option<String>,
    like_sql: Option<String>,
    only_bbox: bool,
    allow_bbox_outside_source: bool,
    add_alpha: bool,
    format: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<PyRaster> {
    if usize::from(bbox.is_some()) + usize::from(geometry.is_some()) + usize::from(like.is_some()) != 1 {
        return Err(invalid("provide exactly one of bbox, geometry or like"));
    }
    if bbox_crs.is_some() && bbox.is_none() {
        return Err(invalid("bbox_crs requires bbox"));
    }
    if geometry_crs.is_some() && geometry.is_none() {
        return Err(invalid("geometry_crs requires geometry"));
    }
    if like.is_none() && (like_layer.is_some() || like_where.is_some() || like_sql.is_some()) {
        return Err(invalid("like_layer/where/sql require like"));
    }
    let path = raster_path(src)?;
    let ds = if path.is_none() { Some(input_raster(py, src)?) } else { None };
    let region = clip_region(py, bbox, geometry, like, bbox_crs.clone().or(geometry_crs), like_layer, like_where, like_sql)?;
    let extent = match bbox {
        Some(b) => ClipExtent::Bbox(b, srs(bbox_crs.as_deref())?),
        None => ClipExtent::Region(region),
    };
    let o = RasterClipOptions { extent, only_bbox, allow_outside: allow_bbox_outside_source, add_alpha };
    let out = crate::with_warnings(py, || match (&path, &ds) {
        (Some(p), _) => clip_lazy(&mut terrio::open_raster_lazy(p)?, &o),
        (None, Some(ds)) => clip(ds, &o),
        (None, None) => unreachable!(),
    })?;
    finish_raster(py, out, dst, format, compress, tile_size, bigtiff, options)
}
