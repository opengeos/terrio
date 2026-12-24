//! `clip_raster`: GDAL's `gdal raster clip`.

use crate::ops::{finish_raster_from, input_raster, keep_py_source_mask, raster_path, srs};
use crate::raster::PyRaster;
use crate::vector_geom::clip_region;
use crate::{PyResultExt, invalid};
use pyo3::prelude::*;
use terrio::formats::RasterDriver;
use terrio::ops::raster_clip::{ClipExtent, RasterClipOptions, clip, clip_lazy};

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(clip_raster, m)?)
}

/// Clips a raster to a bounding box or polygon, like `terrio raster-clip` (GDAL's
/// `gdal raster clip`).
///
/// A bounding box, any region with `only_bbox`, or a polygon that is an axis-aligned rectangle
/// keeps the window it covers. Any other polygon keeps the pixels it touches and sets the rest to
/// nodata (0 when the raster has none).
///
/// The dataset mask of the source (an internal mask or a `.msk` sidecar) is kept by a bounding-box
/// clip: the returned `Raster` has the mask of the window it covers, and so has a GeoTIFF or COG
/// `dst`; any other format raises. A polygon clip applies the mask: masked pixels become nodata
/// (alpha 0 with `add_alpha`).
///
/// Args:
///     src: The raster: a path or a `Raster`.
///     dst: Also write the result to this path. GeoTIFF or COG when the source has a mask to keep.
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
    // Core validates a bbox; a geometry or template becomes a region here.
    let extent = match bbox {
        Some(b) => ClipExtent::Bbox(b, srs(bbox_crs.as_deref())?),
        None => ClipExtent::Region(clip_region(py, None, geometry, like, geometry_crs, like_layer, like_where, like_sql)?),
    };
    let o = RasterClipOptions { extent, only_bbox, allow_outside: allow_bbox_outside_source, add_alpha };
    // Every input, as the CLI: writing over a `{dst}.msk` or `.ovr` that one of them is must not delete it.
    let inputs: Vec<&Bound<'_, PyAny>> = std::iter::once(src).chain(like).collect();
    // A path, or a Raster read lazily or with a dataset mask, is clipped by window, with that mask.
    // If another thread holds the raster mutably, `try_borrow` fails; pass `r` to `with_reader`
    // so it can take a spare reader from `_readers` (or raise cleanly when none is available).
    let windowed = match src.cast::<PyRaster>() {
        Ok(r) => match r.try_borrow() {
            Ok(b) if b.inner.is_lazy() || b.inner.has_mask() => Some(r),
            Ok(_) => None,
            Err(_) => Some(r),
        },
        Err(_) => None,
    };
    let (out, mask) = match (&path, windowed) {
        (Some(p), _) => crate::with_warnings(py, || clip_lazy(&mut terrio::open_raster_lazy(p)?, &o))?,
        (None, Some(r)) => PyRaster::with_reader(r, |reader| crate::with_warnings(py, || clip_lazy(reader, &o)))?,
        (None, None) => {
            let ds = input_raster(py, src)?;
            (crate::with_warnings(py, || clip(&ds, &o))?, None)
        }
    };
    let Some(mask) = mask else {
        return finish_raster_from(py, out, dst, format, compress, tile_size, bigtiff, options, &inputs);
    };
    let out = terrio::LazyRaster::from_masked_dataset(out, mask.clone()).py()?;
    if let Some(dst) = dst {
        let mut write = crate::raster::write_options_with_creation(format, compress, tile_size, bigtiff, options)?;
        // As `terrio.convert` and the CLI: a source's mask is never dropped silently.
        if !matches!(write.driver.or_else(|| RasterDriver::for_extension(dst)), Some(RasterDriver::GTiff | RasterDriver::Cog)) {
            return Err(invalid("this output format does not preserve dataset masks; write GeoTIFF or COG"));
        }
        write.mask = Some(mask);
        keep_py_source_mask(&mut write, dst, &inputs);
        let ds = out.dataset().ok_or_else(|| invalid("the clipped raster is not in memory"))?;
        crate::with_warnings(py, || terrio::write_raster_dataset(ds, dst, &write))?;
    }
    Ok(PyRaster { inner: out })
}
