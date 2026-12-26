//! Vector geometry operations: `simplify`, `segmentize`, `convex_hull`, `concave_hull`,
//! `swap_xy`, `set_geom_type`, `combine` and `sort` (GDAL's `gdal vector` commands of those
//! names).

use crate::ops::input_layers;
use crate::vector::{PyLayer, PyVectorDataset};
use crate::{Detach, PyResultExt, invalid, with_warnings};
use pyo3::prelude::*;
use terrio::Layer;
use terrio::ops::vector_geom::{
    self, CombineOptions, ConcaveHullOptions, Dimension, ExtraFields, GeometryOp, GeometryTypeSpec, SetGeomTypeOptions, SortMethod,
};

/// Registers the functions in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(simplify, m)?)?;
    m.add_function(wrap_pyfunction!(clip_vector, m)?)?;
    m.add_function(wrap_pyfunction!(layer_algebra, m)?)?;
    m.add_function(wrap_pyfunction!(spatial_join, m)?)?;

    m.add_function(wrap_pyfunction!(check_coverage, m)?)?;
    m.add_function(wrap_pyfunction!(simplify_coverage, m)?)?;
    m.add_function(wrap_pyfunction!(clean_coverage, m)?)?;
    m.add_function(wrap_pyfunction!(segmentize, m)?)?;
    m.add_function(wrap_pyfunction!(convex_hull, m)?)?;
    m.add_function(wrap_pyfunction!(concave_hull, m)?)?;
    m.add_function(wrap_pyfunction!(swap_xy, m)?)?;
    m.add_function(wrap_pyfunction!(set_geom_type, m)?)?;
    m.add_function(wrap_pyfunction!(combine, m)?)?;
    m.add_function(wrap_pyfunction!(sort, m)?)?;
    Ok(())
}

/// The single layer an operation works on: `src`'s only layer, or the one named `layer`.
pub(crate) fn one_layer(py: Python<'_>, src: &Bound<'_, PyAny>, layer: Option<String>) -> PyResult<Layer> {
    layer_of(py, src, layer, "layer")
}

/// [`one_layer`], chosen by the argument `option`.
pub(crate) fn layer_of(py: Python<'_>, src: &Bound<'_, PyAny>, layer: Option<String>, option: &str) -> PyResult<Layer> {
    Ok(layer_with_list_types(py, src, layer, option)?.0)
}

/// [`layer_of`], retaining the selected layer's typed list-field metadata when `src` carries it
/// (a `Layer`, `VectorDataset`, list of `Layer`s, or vector path).
pub(crate) fn layer_with_list_types(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    layer: Option<String>,
    option: &str,
) -> PyResult<(Layer, crate::vector::ListTypes)> {
    let pick = |mut items: Vec<(Layer, crate::vector::ListTypes)>| -> PyResult<(Layer, crate::vector::ListTypes)> {
        if let (0, Some(l)) = (items.len(), &layer) {
            return Err(invalid(format!("no layer named '{l}'")));
        }
        match items.len() {
            1 => Ok(items.remove(0)),
            0 => Err(invalid("no input layer")),
            n => Err(invalid(format!("the input has {n} layers: choose one with {option}="))),
        }
    };
    if let Some(path) = crate::vector::vector_path(src)? {
        let options = terrio::VectorOpenOptions { layers: layer.clone().into_iter().collect(), ..Default::default() };
        let mut ds = py.detach_result(|| terrio::open_vector(&path, &options)).py()?;
        let mut lists = std::mem::take(&mut ds.list_types);
        let items = ds
            .into_resolved_layers()
            .into_iter()
            .map(|l| {
                let lt = crate::vector::ListTypes::new(lists.remove(&l.name).unwrap_or_default());
                (l, lt)
            })
            .collect();
        return pick(items);
    }
    let all: Vec<(Layer, crate::vector::ListTypes)> = if let Ok(l) = src.cast::<PyLayer>() {
        let b = l.borrow();
        vec![(b.resolved().into_owned(), b.list_types.clone())]
    } else if let Ok(ds) = src.cast::<PyVectorDataset>() {
        ds.borrow().layer_copies_with_list_types(py)
    } else if src.cast::<pyo3::types::PyList>().is_ok() || src.cast::<pyo3::types::PyTuple>().is_ok() {
        let items: Vec<Bound<'_, PyAny>> = src.extract()?;
        if !items.is_empty() && items.iter().all(|i| i.cast::<PyLayer>().is_ok()) {
            items
                .iter()
                .map(|item| {
                    let lb = item.cast::<PyLayer>()?.borrow();
                    Ok((lb.resolved().into_owned(), lb.list_types.clone()))
                })
                .collect::<PyResult<_>>()?
        } else {
            crate::vector::layers_from_object(src, None, None)?.into_iter().map(|l| (l, Default::default())).collect()
        }
    } else {
        crate::vector::layers_from_object(src, None, None)?.into_iter().map(|l| (l, Default::default())).collect()
    };
    let items = match &layer {
        None => all,
        Some(name) => {
            let mut by_name: std::collections::HashMap<String, std::collections::VecDeque<crate::vector::ListTypes>> =
                std::collections::HashMap::new();
            let mut layers = Vec::with_capacity(all.len());
            for (l, lt) in all {
                by_name.entry(l.name.clone()).or_default().push_back(lt);
                layers.push(l);
            }
            terrio::ops::vector_filter::select_layers(layers, std::slice::from_ref(name))
                .py()?
                .into_iter()
                .map(|l| {
                    let lt = by_name.get_mut(&l.name).and_then(std::collections::VecDeque::pop_front).unwrap_or_default();
                    (l, lt)
                })
                .collect()
        }
    };
    pick(items)
}

fn run(py: Python<'_>, src: &Bound<'_, PyAny>, layer: Option<String>, op: GeometryOp) -> PyResult<PyLayer> {
    let input = one_layer(py, src, layer)?;
    let inner = py.detach_result(|| vector_geom::apply(&input, &op)).py()?;
    Ok(PyLayer::from(inner))
}

/// Simplifies geometries, preserving their topology, as `gdal vector simplify` (JTS's
/// TopologyPreservingSimplifier) does, or with Douglas-Peucker.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     tolerance: The distance tolerance, in CRS units (degrees for geographic CRSs).
///     layer: The layer to use, when the input has several.
///     method: `"preserve-topology"` (default) or `"douglas-peucker"` (JTS's
///         DouglasPeuckerSimplifier without its repair step, as `simplify_wkb`: faster, but
///         rings may self-intersect at large tolerances).
///     collapse: With Douglas-Peucker, rings left with fewer than four points: `"keep"` their
///         vertices (default) or `"drop"` them as JTS does.
///
/// Returns:
///     Layer: The simplified features. Z is kept and M dropped, as GDAL does.
#[pyfunction]
#[pyo3(signature = (src, tolerance, *, layer=None, method="preserve-topology", collapse="keep"))]
fn simplify(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    tolerance: f64,
    layer: Option<String>,
    method: &str,
    collapse: &str,
) -> PyResult<PyLayer> {
    run(py, src, layer, GeometryOp::simplify(tolerance, method, collapse).py()?)
}

/// Adds vertices so that no segment is longer than `max_length`, as `gdal vector segmentize`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     max_length: The maximum segment length, in CRS units.
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: The segmentized features.
#[pyfunction]
#[pyo3(signature = (src, max_length, *, layer=None))]
fn segmentize(py: Python<'_>, src: &Bound<'_, PyAny>, max_length: f64, layer: Option<String>) -> PyResult<PyLayer> {
    run(py, src, layer, GeometryOp::Segmentize { max_length })
}

/// The convex hull of each geometry, as `gdal vector convex-hull`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: Polygons (lines or points for degenerate input), with the source attributes.
#[pyfunction]
#[pyo3(signature = (src, *, layer=None))]
fn convex_hull(py: Python<'_>, src: &Bound<'_, PyAny>, layer: Option<String>) -> PyResult<PyLayer> {
    run(py, src, layer, GeometryOp::ConvexHull)
}

/// The concave hull of each geometry (of its polygons for polygonal input), as `gdal vector
/// concave-hull`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     ratio: The concavity, from 0 (most concave) to 1 (the convex hull).
///     allow_holes: Whether hulls may have holes.
///     tight: For polygons, whether the hull follows the polygons' outer boundaries.
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: The hulls, with the source attributes.
#[pyfunction]
#[pyo3(signature = (src, ratio, *, allow_holes=false, tight=false, layer=None))]
fn concave_hull(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    ratio: f64,
    allow_holes: bool,
    tight: bool,
    layer: Option<String>,
) -> PyResult<PyLayer> {
    run(py, src, layer, GeometryOp::ConcaveHull(ConcaveHullOptions { ratio, allow_holes, tight }))
}

/// Swaps the X and Y coordinates of every geometry, as `gdal vector swap-xy`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: The features with X and Y swapped.
#[pyfunction]
#[pyo3(signature = (src, *, layer=None))]
fn swap_xy(py: Python<'_>, src: &Bound<'_, PyAny>, layer: Option<String>) -> PyResult<PyLayer> {
    run(py, src, layer, GeometryOp::SwapXy)
}

/// Changes geometry types and dimensions, as `gdal vector set-geom-type`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     geometry_type: Force this type (`"MULTIPOLYGON"`, `"POINTZ"`, `"GEOMETRY"`...).
///     multi: Make single-part types multi-part.
///     single: Make multi-part types single-part.
///     linear: Convert curve geometries to linear ones.
///     curve: Convert linear geometries to curve ones.
///     dim: Force the dimensions: `"XY"`, `"XYZ"`, `"XYM"` or `"XYZM"`.
///     layer_only: Only change the layer's declared type.
///     feature_only: Only change the features' geometries.
///     skip: Drop the features that cannot be converted to the target type.
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: The converted features.
#[pyfunction]
#[pyo3(signature = (src, *, geometry_type=None, multi=false, single=false, linear=false, curve=false, dim=None, layer_only=false, feature_only=false, skip=false, layer=None))]
#[allow(clippy::too_many_arguments)]
fn set_geom_type(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    geometry_type: Option<&str>,
    multi: bool,
    single: bool,
    linear: bool,
    curve: bool,
    dim: Option<&str>,
    layer_only: bool,
    feature_only: bool,
    skip: bool,
    layer: Option<String>,
) -> PyResult<PyLayer> {
    let options = SetGeomTypeOptions {
        geometry_type: geometry_type.map(GeometryTypeSpec::parse).transpose().py()?,
        multi,
        single,
        linear,
        curve,
        dim: dim.map(Dimension::parse).transpose().py()?,
        layer_only,
        feature_only,
        skip,
    };
    run(py, src, layer, GeometryOp::SetGeomType(options))
}

/// Combines geometries into collections, by groups of field values, as `gdal vector combine`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     group_by: Group by these fields. By default, the layer becomes one feature.
///     keep_nested: Add multi-part geometries whole, as members of a geometry collection.
///     add_extra_fields: `"no"`, `"sometimes-identical"` or `"always-identical"`.
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: One feature per group, with the group fields.
#[pyfunction]
#[pyo3(signature = (src, *, group_by=None, keep_nested=false, add_extra_fields="no", layer=None))]
fn combine(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    group_by: Option<Vec<String>>,
    keep_nested: bool,
    add_extra_fields: &str,
    layer: Option<String>,
) -> PyResult<PyLayer> {
    let options = CombineOptions {
        group_by: group_by.unwrap_or_default(),
        keep_nested,
        add_extra_fields: ExtraFields::parse(add_extra_fields).py()?,
    };
    let input = one_layer(py, src, layer)?;
    let inner = py.detach_result(|| vector_geom::combine(&input, &options)).py()?;
    Ok(PyLayer::from(inner))
}

/// Sorts features by the position of their geometries, as `gdal vector sort`.
///
/// Args:
///     src: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON, WKT, Shapely geometries...
///         (see "Vector inputs" in the Python guide).
///     method: `"hilbert"` (Hilbert codes of bounding box centres) or `"strtree"`.
///     layer: The layer to use, when the input has several.
///
/// Returns:
///     Layer: The sorted features; null and empty geometries last.
#[pyfunction]
#[pyo3(signature = (src, *, method="hilbert", layer=None))]
fn sort(py: Python<'_>, src: &Bound<'_, PyAny>, method: &str, layer: Option<String>) -> PyResult<PyLayer> {
    let method = SortMethod::parse(method).py()?;
    let input = one_layer(py, src, layer)?;
    let inner = py.detach_value(|| vector_geom::sort(&input, method))?;
    Ok(PyLayer::from(inner))
}

/// Clips vector features to a bbox, polygon geometry, or vector/raster template.
///
/// Args:
///     src: Vector path, Layer, VectorDataset or GeoJSON; choose one layer with layer. From a local
///         FlatGeobuf, GeoPackage or GeoParquet file, with a region in the input's CRS (no crs),
///         only the features near the region are read (as `open_vector` with `bbox`), so an
///         invalid feature far from it is not refused.
///     bbox: xmin,ymin,xmax,ymax in the input CRS unless crs is supplied.
///     geometry: A polygon or multipolygon: WKT or GeoJSON text, a GeoJSON mapping or a Shapely
///         geometry. GeoJSON defaults to WGS84, WKT and Shapely to the input's CRS.
///     like: Vector/raster path, a Raster, or in-memory vector data. Polygon features
///         are unioned; raster bounds use metadata without reading lazy raster pixels.
///     crs: CRS of bbox/geometry, transforming the clip region rather than input data.
///     layer: Input layer to use when src has several.
///     like_layer: Template layer to union.
///     like_where: OGR SQL WHERE subset for template features; exclusive with like_sql.
///     like_sql: Supported SELECT subset for the vector template.
///
/// Returns:
///     Layer: Clipped features with retained attributes and CRS, and sequential IDs.
///         Points/line cuts retain/interpolate Z/M; new polygon topology is XY.
#[pyfunction]
#[pyo3(signature=(src, *, bbox=None, geometry=None, like=None, crs=None, layer=None, like_layer=None, like_where=None, like_sql=None))]
#[allow(clippy::too_many_arguments)]
fn clip_vector(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    bbox: Option<[f64; 4]>,
    geometry: Option<&Bound<'_, PyAny>>,
    like: Option<&Bound<'_, PyAny>>,
    crs: Option<String>,
    layer: Option<String>,
    like_layer: Option<String>,
    like_where: Option<String>,
    like_sql: Option<String>,
) -> PyResult<PyLayer> {
    let region = clip_region(py, bbox, geometry, like, crs, like_layer, like_where, like_sql)?;
    let input = if let Some(layers) = clip_inline_geojson(src) {
        let mut layers = layers?;
        if let Some(name) = layer {
            layers = terrio::ops::vector_filter::select_layers(layers, &[name]).py()?;
        }
        if layers.len() != 1 {
            return Err(invalid("clip_vector needs one input layer; select it with layer"));
        }
        layers.remove(0)
    } else if let Ok(path) = src.extract::<std::path::PathBuf>() {
        let path = path.to_str().ok_or_else(|| invalid("input path must be UTF-8"))?;
        let mut layers = py
            .detach_result(|| {
                terrio::ops::vector_filter::open_layers(
                    path,
                    &terrio::VectorOpenOptions {
                        layers: layer.into_iter().collect(),
                        // Only the features near the region are held, not the whole file.
                        spatial_filter: region.input_filter(path),
                        ..Default::default()
                    },
                )
            })
            .py()?;
        if layers.len() != 1 {
            return Err(invalid("clip_vector needs one input layer; select it with layer"));
        }
        layers.remove(0)
    } else {
        one_layer(py, src, layer)?
    };
    Ok(PyLayer::from(py.detach_result(|| terrio::ops::vector_clip::clip(&input, &region)).py()?))
}

/// The clip region of `bbox`, `geometry` or `like` (exactly one), in `crs` when given, as
/// `clip_vector` and `clip_raster` read it.
///
/// The warnings its construction records (a template's skipped points and lines) are issued here,
/// whether it succeeds or fails. As in `with_warnings`, those left by earlier calls are dropped first.
#[allow(clippy::too_many_arguments)]
pub(crate) fn clip_region(
    py: Python<'_>,
    bbox: Option<[f64; 4]>,
    geometry: Option<&Bound<'_, PyAny>>,
    like: Option<&Bound<'_, PyAny>>,
    crs: Option<String>,
    like_layer: Option<String>,
    like_where: Option<String>,
    like_sql: Option<String>,
) -> PyResult<terrio::ops::vector_clip::ClipRegion> {
    let _ = terrio::warnings::take();
    let region = build_clip_region(py, bbox, geometry, like, crs, like_layer, like_where, like_sql);
    let warned = crate::issue_warnings(py, terrio::warnings::take());
    let region = region?;
    warned.map(|()| region)
}

#[allow(clippy::too_many_arguments)]
fn build_clip_region(
    py: Python<'_>,
    bbox: Option<[f64; 4]>,
    geometry: Option<&Bound<'_, PyAny>>,
    like: Option<&Bound<'_, PyAny>>,
    crs: Option<String>,
    like_layer: Option<String>,
    like_where: Option<String>,
    like_sql: Option<String>,
) -> PyResult<terrio::ops::vector_clip::ClipRegion> {
    use terrio::ops::vector_clip::{ClipRegion, ClipTemplateOptions};
    if usize::from(bbox.is_some()) + usize::from(geometry.is_some()) + usize::from(like.is_some()) != 1 {
        return Err(invalid("provide exactly one of bbox, geometry or like"));
    }
    if like.is_none() && (like_layer.is_some() || like_where.is_some() || like_sql.is_some()) {
        return Err(invalid("like_layer/where/sql require like"));
    }
    if like.is_some() && crs.is_some() {
        return Err(invalid("crs applies only to bbox/geometry"));
    }
    let crs = crs.as_deref().map(terrio::crs::SpatialRef::parse_literal).transpose().py()?;
    let template = ClipTemplateOptions { layer: like_layer, where_clause: like_where, sql: like_sql };
    let region = if let Some(bbox) = bbox {
        ClipRegion::bbox(bbox, crs).py()?
    } else if let Some(geometry) = geometry {
        ClipRegion::parse(&crate::vector::geometry_text(geometry)?, crs).py()?
    } else {
        let like = like.unwrap();
        if let Ok(raster) = like.cast::<crate::raster::PyRaster>() {
            if template.layer.is_some() || template.where_clause.is_some() || template.sql.is_some() {
                return Err(invalid("like_layer/where/sql require a vector template"));
            }
            ClipRegion::from_raster(&raster.borrow().inner.header()).py()?
        } else if let Some(layers) = clip_inline_geojson(like) {
            ClipRegion::from_layers(&layers?, &template).py()?
        } else if let Some(path) = crate::vector::vector_path(like)? {
            native_clip_template(py, &path, &template)?
        } else {
            ClipRegion::from_layers(&input_layers(py, like, None)?, &template).py()?
        }
    };
    Ok(region)
}

fn clip_inline_geojson(value: &Bound<'_, PyAny>) -> Option<PyResult<Vec<Layer>>> {
    let text = value.extract::<String>().ok()?;
    if !text.trim_start().starts_with('{') || std::path::Path::new(&text).is_file() {
        return None;
    }
    Some(terrio::memory::open_vector_bytes(text.into_bytes(), "input.geojson", &Default::default()).map(|v| v.layers).py())
}

#[cfg(not(target_family = "wasm"))]
fn native_clip_template(
    py: Python<'_>,
    path: &str,
    template: &terrio::ops::vector_clip::ClipTemplateOptions,
) -> PyResult<terrio::ops::vector_clip::ClipRegion> {
    py.detach_result(|| terrio::ops::vector_clip::ClipRegion::from_path(path, template)).py()
}
#[cfg(target_family = "wasm")]
fn native_clip_template(
    _: Python<'_>,
    _: &str,
    _: &terrio::ops::vector_clip::ClipTemplateOptions,
) -> PyResult<terrio::ops::vector_clip::ClipRegion> {
    Err(invalid("template paths are unavailable in WebAssembly; pass a Raster or vector data"))
}

/// Find invalid boundary segments in a polygon coverage.
///
/// Args:
///     src: Vector path, dataset, layer or GeoJSON. Polygons must individually be valid.
///     maximum_gap_width: Largest narrow-gap width to flag, in input CRS units; zero disables it.
///     include_valid: Emit empty MultiLineStrings for valid features, preserving correspondence.
///     layer: Select a single layer when the input has multiple layers.
///
/// Returns:
///     Layer: Invalid MultiLineStrings with CRS retained, empty attributes and sequential IDs.
#[pyfunction]
#[pyo3(signature = (src, *, maximum_gap_width=0.0, include_valid=false, layer=None))]
fn check_coverage(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    maximum_gap_width: f64,
    include_valid: bool,
    layer: Option<String>,
) -> PyResult<PyLayer> {
    let input = one_layer(py, src, layer)?;
    let options = terrio::ops::coverage::CoverageCheckOptions { maximum_gap_width, include_valid };
    let inner = py.detach_result(|| terrio::ops::coverage::check_coverage(&input, &options)).py()?;
    Ok(PyLayer::from(inner))
}

/// Simplify shared polygon coverage boundaries without creating gaps or overlaps.
///
/// Args:
///     src: Polygonal vector input forming a valid coverage, or multiple layers.
///     tolerance: Square root of the triangle-area threshold, in input CRS units.
///     preserve_boundary: Retain exterior/hole boundaries.
///     layer: Select one layer and return a Layer; mutually exclusive with active_layer.
///     active_layer: Simplify this layer and copy the others, returning a VectorDataset.
///
/// Returns:
///     Layer or VectorDataset: Simplified coverage with attributes/CRS and sequential IDs.
#[pyfunction]
#[pyo3(signature = (src, tolerance, *, preserve_boundary=false, layer=None, active_layer=None))]
fn simplify_coverage(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    tolerance: f64,
    preserve_boundary: bool,
    layer: Option<String>,
    active_layer: Option<String>,
) -> PyResult<Py<PyAny>> {
    let options = terrio::ops::coverage_simplify::CoverageSimplifyOptions { tolerance, preserve_boundary };
    if let Some(active) = active_layer {
        if layer.is_some() {
            return Err(invalid("layer and active_layer are mutually exclusive"));
        }
        let input = input_layers(py, src, None)?;
        let layers = py.detach_result(|| terrio::ops::coverage_simplify::simplify_coverage_layers(&input, &options, Some(&active))).py()?;
        let dataset = terrio::VectorDataset::new(layers, terrio::formats::VectorDriver::GeoJSON);
        return Ok(Py::new(py, PyVectorDataset::new(py, dataset)?)?.into_any());
    }
    let input = one_layer(py, src, layer)?;
    let inner = py.detach_result(|| terrio::ops::coverage_simplify::simplify_coverage(&input, &options)).py()?;
    Ok(Py::new(py, PyLayer::from(inner))?.into_any())
}

/// Planar XY layer algebra. All seven operations accept polygon, line, point and
/// collection inputs. CRS must match. Returns a new Layer with sequential IDs.
/// Intersection/union/sym-difference/identity include both schemas; update,
/// clip and erase use input fields only. Sources are materialized in memory.
#[pyfunction]
#[pyo3(signature=(src, method, operation, *, layer=None, method_layer=None, keep_lower_dimension_geometries=true, input_prefix=None, method_prefix=None))]
#[allow(clippy::too_many_arguments)]
fn layer_algebra(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    method: &Bound<'_, PyAny>,
    operation: &str,
    layer: Option<String>,
    method_layer: Option<String>,
    keep_lower_dimension_geometries: bool,
    input_prefix: Option<String>,
    method_prefix: Option<String>,
) -> PyResult<PyLayer> {
    let op = operation.parse().py()?;
    let a = one_layer(py, src, layer)?;
    let b = one_layer(py, method, method_layer)?;
    let options = terrio::ops::layer_algebra::LayerAlgebraOptions { keep_lower_dimension_geometries, input_prefix, method_prefix };
    let inner = py.detach_result(|| terrio::ops::layer_algebra::layer_algebra(&a, &b, op, &options)).py()?;
    Ok(PyLayer::from(inner))
}

/// Joins the fields of a layer to the features of another by their location, as GeoPandas' `sjoin`.
///
/// Args:
///     left: Vector data: a path, a `Layer`, a GeoDataFrame, GeoJSON... Its geometries are kept.
///     right: The vector data whose fields are joined, in the CRS of `left`. A field whose name
///         `left` has already is named `<name>_right`.
///     dst: Write the result to this new file and return `None`: a file is then read and written a
///         part at a time when the formats allow it, and the columns of GeoParquet files given by
///         their paths, such as the lists of an embedding, keep their types in a GeoParquet file.
///     predicate: What a feature of `left` must be to one of `right`: `"intersects"`, `"within"` or
///         `"contains"`.
///     how: The features written: `"inner"` (those with a match, once for each) or `"left"` (all,
///         the fields joined null in those without a match).
///     layer: The layer of `left` to use, when it has several.
///     right_layer: The layer of `right` to use, when it has several.
///
/// Returns:
///     Layer | None: The joined layer, in the order of `left`, or `None` with `dst`.
#[pyfunction]
#[pyo3(signature=(left, right, dst=None, *, predicate="intersects", how="inner", layer=None, right_layer=None))]
#[allow(clippy::too_many_arguments)]
fn spatial_join(
    py: Python<'_>,
    left: &Bound<'_, PyAny>,
    right: &Bound<'_, PyAny>,
    dst: Option<&str>,
    predicate: &str,
    how: &str,
    layer: Option<String>,
    right_layer: Option<String>,
) -> PyResult<Option<PyLayer>> {
    use terrio::ops::spatial_join::SpatialJoin;
    use terrio::ops::vector_filter::{VectorTranslateOptions, translate_owned};
    let (predicate, how) = (predicate.parse().py()?, how.parse().py()?);
    crate::vector_dataset::require_new_output(py, dst, None)?;
    let columns = match crate::vector::vector_path(right)? {
        Some(path) => {
            let open = terrio::VectorOpenOptions { layers: right_layer.iter().cloned().collect(), ..Default::default() };
            py.detach_result(|| Ok(SpatialJoin::from_parquet(&path, &open, predicate, how))).py()?
        }
        None => None,
    };
    let join = match columns {
        Some(join) => join,
        None => {
            let right = layer_of(py, right, right_layer, "right_layer")?;
            py.detach_result(|| Ok(SpatialJoin::new(&right, predicate, how))).py()?
        }
    };
    let translate = VectorTranslateOptions { join: Some(join), ..Default::default() };
    if let (Some(dst), Some(path)) = (dst, crate::vector::vector_path(left)?) {
        let options = terrio::stream::ConvertOptions {
            open: terrio::VectorOpenOptions {
                layers: layer.iter().cloned().collect(),
                spatial_filter: translate.read_filter(&path),
                ..Default::default()
            },
            translate: translate.clone(),
            ..Default::default()
        };
        if terrio::stream::can_convert_stream(&path, dst, &options) {
            with_warnings(py, || terrio::stream::convert(&path, dst, &options))?;
            return Ok(None);
        }
    }
    let left = one_layer(py, left, layer)?;
    let joined = py.detach_result(|| Ok(translate_owned(vec![left], &translate)?.remove(0))).py()?;
    let Some(dst) = dst else { return Ok(Some(PyLayer::from(joined))) };
    with_warnings(py, || terrio::write_vector(&[joined], dst, &Default::default()))?;
    Ok(None)
}

/// Snap and node polygon coverage boundaries, assigning overlaps and filling enclosed narrow gaps.
/// Distances use planar input CRS units. Negative snapping_distance selects the default;
/// zero disables proximity snapping. Topology is XY; Z survives/interpolates and M
/// is dropped on cleaned layers. With active_layer, return a
/// VectorDataset containing the cleaned selection and unchanged inactive layers.
#[pyfunction]
#[pyo3(signature = (src, *, snapping_distance=-1.0, merge_strategy="longest-border", maximum_gap_width=0.0, layer=None, active_layer=None))]
#[allow(clippy::too_many_arguments)]
fn clean_coverage(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    snapping_distance: f64,
    merge_strategy: &str,
    maximum_gap_width: f64,
    layer: Option<String>,
    active_layer: Option<String>,
) -> PyResult<Py<PyAny>> {
    let options = terrio::ops::coverage_clean::CoverageCleanOptions {
        snapping_distance,
        merge_strategy: merge_strategy.parse().py()?,
        maximum_gap_width,
    };
    if let Some(active) = active_layer {
        if layer.is_some() {
            return Err(invalid("layer and active_layer are mutually exclusive"));
        }
        let input = input_layers(py, src, None)?;
        let layers = py.detach_result(|| terrio::ops::coverage_clean::clean_coverage_layers(&input, Some(&active), &options)).py()?;
        let dataset = terrio::VectorDataset::new(layers, terrio::formats::VectorDriver::GeoJSON);
        return Ok(Py::new(py, PyVectorDataset::new(py, dataset)?)?.into_any());
    }
    let input = one_layer(py, src, layer)?;
    let inner = py.detach_result(|| terrio::ops::coverage_clean::clean_coverage(&input, &options)).py()?;
    Ok(Py::new(py, PyLayer::from(inner))?.into_any())
}
