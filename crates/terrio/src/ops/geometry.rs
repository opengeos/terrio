//! Planar centroids, multipart splitting and vertex extraction. Coordinates stay in the input
//! CRS; reproject geographic data first when a centroid in linear units is needed.

use crate::vector::{Coord, Ring};
use crate::{Error, Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer, Result};
use std::borrow::Cow;

/// Computes the planar 2D centroid of `g`, returning `Ok(None)` when `g` has no coordinates and
/// an `InvalidArgument` error (without feature prefix) when any XY coordinate is non-finite.
pub(crate) fn centroid_of(g: &Geometry) -> Result<Option<Geometry>> {
    let coords = g.all_coords();
    if coords.iter().any(|c| !c.x.is_finite() || !c.y.is_finite()) {
        return Err(Error::InvalidArgument("has non-finite XY coordinates".into()));
    }
    Ok(coords.first().and_then(|origin| {
        let mut a = Centroid { origin: (origin.x, origin.y), ..Default::default() };
        a.geometry(g);
        a.point().map(Geometry::Point)
    }))
}

/// One planar, two-dimensional centroid per input feature. Polygon centroids are weighted by
/// area (subtracting holes), line centroids by length, and point centroids equally. Collections
/// use their highest non-degenerate dimension. Empty and null geometries produce null geometry;
/// attributes, feature IDs and CRS are preserved. Non-finite XY coordinates are rejected.
///
/// ```no_run
/// let ds = terrio::open_vector("countries.gpkg", &Default::default())?;
/// let points = terrio::ops::geometry::centroids(&ds.layers[0])?;
/// terrio::write_vector(&[points], "centroids.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn centroids(layer: &Layer) -> Result<Layer> {
    let mut out = header(layer, Some(GeometryType::Point));
    for f in &layer.features {
        let geometry = f
            .geometry
            .as_ref()
            .map(|g| {
                centroid_of(g).map_err(|e| match e {
                    Error::InvalidArgument(m) => Error::InvalidArgument(format!("feature {} {m}", f.fid)),
                    other => other,
                })
            })
            .transpose()?
            .flatten();
        out.features.push(Feature { fid: f.fid, geometry, attributes: f.attributes.clone() });
    }
    Ok(out)
}

pub(crate) fn singlepart_layer_type(t: Option<GeometryType>) -> Option<GeometryType> {
    use GeometryType as T;
    t.and_then(|t| match t {
        T::MultiPoint => Some(T::Point),
        T::MultiLineString => Some(T::LineString),
        T::MultiPolygon => Some(T::Polygon),
        T::MultiCurve => None,
        T::MultiSurface => Some(T::CurvePolygon),
        T::GeometryCollection => None,
        t => Some(t),
    })
}

// Used by `singleparts`, `vector_filter::translate_layer`, and guarded in `stream::convert`.
pub(crate) fn infer_multicurve_singlepart_type(features: &[Feature]) -> Option<GeometryType> {
    let mut uniform: Option<GeometryType> = None;
    for g in features.iter().filter_map(|f| f.geometry.as_ref()) {
        let gt = g.geom_type();
        match uniform {
            None => uniform = Some(gt),
            Some(prev) if prev != gt => return None,
            Some(_) => {}
        }
    }
    uniform
}

pub(crate) fn expand_singleparts_chunk<'a>(features: impl IntoIterator<Item = Cow<'a, Feature>>, next_fid: &mut u64) -> Vec<Feature> {
    let iter = features.into_iter();
    let mut out = Vec::with_capacity(iter.size_hint().0);
    for f in iter {
        match f {
            Cow::Owned(f) => {
                let mut attrs = f.attributes;
                match f.geometry {
                    None => {
                        out.push(Feature { fid: *next_fid, geometry: None, attributes: attrs });
                        *next_fid += 1;
                    }
                    Some(g) => {
                        let parts = super::vector_filter::explode(&g);
                        let len = parts.len();
                        for (idx, part) in parts.into_iter().enumerate() {
                            let attributes = if idx + 1 == len { std::mem::take(&mut attrs) } else { attrs.clone() };
                            out.push(Feature { fid: *next_fid, geometry: Some(part), attributes });
                            *next_fid += 1;
                        }
                    }
                }
            }
            Cow::Borrowed(f) => match &f.geometry {
                None => {
                    out.push(Feature { fid: *next_fid, geometry: None, attributes: f.attributes.clone() });
                    *next_fid += 1;
                }
                Some(g) => {
                    for part in super::vector_filter::explode(g) {
                        out.push(Feature { fid: *next_fid, geometry: Some(part), attributes: f.attributes.clone() });
                        *next_fid += 1;
                    }
                }
            },
        }
    }
    out
}

/// Recursively splits multipart geometries and collections, keeping each part's attributes,
/// Z/M coordinates and CRS. Null geometries and empty single geometries are retained; empty
/// multipart geometries produce no features. Output feature IDs are sequential, starting at 1.
///
/// ```no_run
/// let ds = terrio::open_vector("countries.gpkg", &Default::default())?;
/// let parts = terrio::ops::geometry::singleparts(&ds.layers[0]);
/// terrio::write_vector(&[parts], "parts.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn singleparts(layer: &Layer) -> Layer {
    let mut out = header(layer, singlepart_layer_type(layer.geom_type));
    let mut next_fid = 1u64;
    out.features = expand_singleparts_chunk(layer.features.iter().map(Cow::Borrowed), &mut next_fid);
    if layer.geom_type == Some(GeometryType::MultiCurve) {
        out.geom_type = infer_multicurve_singlepart_type(&out.features);
    }
    out
}

pub(crate) fn extend_vertices_schema(out: &mut Layer) {
    for (name, ty) in [
        ("source_fid", FieldType::Text),
        ("part_index", FieldType::Integer),
        ("ring_index", FieldType::Integer),
        ("vertex_index", FieldType::Integer),
    ] {
        let name = unique_field(out, name);
        out.schema.add_field(FieldDef::new(name, ty));
    }
}

pub(crate) fn expand_vertices_chunk<'a>(
    features: impl IntoIterator<Item = Cow<'a, Feature>>,
    base_fields: usize,
    next_fid: &mut u64,
) -> Vec<Feature> {
    let mut out = Vec::new();
    for f in features {
        let Some(g) = f.geometry.as_ref() else { continue };
        let parts = super::vector_filter::explode(g);
        if parts.is_empty() {
            continue;
        }
        let fid_str = f.fid.to_string();
        let base_attributes: Cow<'_, [FieldValue]> = match f {
            Cow::Owned(f) => {
                let mut attrs = f.attributes;
                attrs.resize(base_fields, FieldValue::Null);
                Cow::Owned(attrs)
            }
            Cow::Borrowed(f) if f.attributes.len() == base_fields => Cow::Borrowed(f.attributes.as_slice()),
            Cow::Borrowed(f) => {
                let mut attrs = f.attributes.clone();
                attrs.resize(base_fields, FieldValue::Null);
                Cow::Owned(attrs)
            }
        };
        for (part, g) in parts.iter().enumerate() {
            let mut emit = |coords: &[Coord], ring: Option<usize>| {
                // Drivers may omit a ring's closing coordinate in the data model. Include it
                // consistently, whether or not the source format stored it explicitly.
                let close = ring.is_some() && crate::vector::ring_needs_closing(coords);
                for (vertex, c) in coords.iter().chain(coords.first().filter(|_| close)).enumerate() {
                    let mut attributes = Vec::with_capacity(base_fields + 4);
                    attributes.extend_from_slice(base_attributes.as_ref());
                    attributes.extend([
                        FieldValue::Text(fid_str.clone()),
                        FieldValue::Integer(part as i64),
                        ring.map_or(FieldValue::Null, |i| FieldValue::Integer(i as i64)),
                        FieldValue::Integer(vertex as i64),
                    ]);
                    out.push(Feature { fid: *next_fid, geometry: Some(Geometry::Point(c.clone())), attributes });
                    *next_fid += 1;
                }
            };
            match g {
                Geometry::Point(c) => emit(std::slice::from_ref(c), None),
                Geometry::LineString(cs) | Geometry::CircularString(cs) => emit(cs, None),
                Geometry::CompoundCurve(segs) => {
                    let pts: Vec<Coord> = segs.iter().flat_map(|s| s.coords().iter().cloned()).collect();
                    emit(&pts, None);
                }
                Geometry::Polygon { exterior, interiors } => {
                    for (ring, r) in std::iter::once(exterior).chain(interiors).enumerate() {
                        emit(&r.0, Some(ring));
                    }
                }
                Geometry::CurvePolygon { exterior, interiors } => {
                    for (ring, c) in std::iter::once(exterior).chain(interiors).enumerate() {
                        let pts: Vec<Coord> = c.all_coords().into_iter().cloned().collect();
                        emit(&pts, Some(ring));
                    }
                }
                _ => unreachable!("explode returns simple geometries"),
            }
        }
    }
    out
}

/// Extracts every vertex, including each ring's repeated closing vertex, into a point
/// layer. Z/M and source attributes are preserved. Added fields are `source_fid` (text, to retain
/// all u64 IDs), `part_index`, `ring_index` (null outside polygons) and `vertex_index`, all indices
/// starting at 0. Parts are numbered in recursive traversal order; polygon exteriors are ring 0.
/// Field name collisions are resolved with `_2`, `_3`, etc. Empty/null geometries yield no points.
/// Each output point owns its source attributes; the returned layer's memory use therefore
/// grows with the number of vertices and the size of those attributes.
///
/// ```no_run
/// let ds = terrio::open_vector("roads.gpkg", &Default::default())?;
/// let nodes = terrio::ops::geometry::vertices(&ds.layers[0]);
/// terrio::write_vector(&[nodes], "nodes.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn vertices(layer: &Layer) -> Layer {
    let mut out = header(layer, Some(GeometryType::Point));
    extend_vertices_schema(&mut out);
    let mut next_fid = 1u64;
    out.features = expand_vertices_chunk(layer.features.iter().map(Cow::Borrowed), layer.schema.len(), &mut next_fid);
    out
}

pub(crate) fn header(layer: &Layer, ty: Option<GeometryType>) -> Layer {
    let mut out = Layer::new(layer.name.clone());
    out.crs = layer.crs.clone();
    out.schema = layer.schema.clone();
    out.geom_type = ty;
    out
}

pub(crate) fn unique_field(layer: &Layer, name: &str) -> String {
    let mut candidate = name.to_string();
    let mut suffix = 2;
    while layer.schema.fields().iter().any(|f| f.name.eq_ignore_ascii_case(&candidate)) {
        candidate = format!("{name}_{suffix}");
        suffix += 1;
    }
    candidate
}

#[derive(Default)]
struct Centroid {
    origin: (f64, f64),
    // Weighted sums in each dimension. Subtracting an origin avoids loss of precision for
    // small polygons with large projected coordinates.
    sums: [(f64, f64, f64); 3],
}

impl Centroid {
    fn add(&mut self, dim: usize, x: f64, y: f64, weight: f64) {
        let a = &mut self.sums[dim];
        a.0 += x * weight;
        a.1 += y * weight;
        a.2 += weight;
    }

    fn line(&mut self, cs: &[Coord], close: bool) {
        for c in cs {
            self.add(0, c.x - self.origin.0, c.y - self.origin.1, 1.0);
        }
        for (a, b) in cs.iter().zip(cs.iter().skip(1).chain(cs.first().filter(|_| close))) {
            let (ax, ay, bx, by) = (a.x - self.origin.0, a.y - self.origin.1, b.x - self.origin.0, b.y - self.origin.1);
            self.add(1, (ax + bx) / 2.0, (ay + by) / 2.0, (bx - ax).hypot(by - ay));
        }
    }

    fn ring(&mut self, r: &Ring, sign: f64) {
        self.line(&r.0, true);
        let (mut area, mut x, mut y) = (0.0, 0.0, 0.0);
        for (a, b) in r.0.iter().zip(r.0.iter().skip(1).chain(r.0.first())) {
            let (ax, ay, bx, by) = (a.x - self.origin.0, a.y - self.origin.1, b.x - self.origin.0, b.y - self.origin.1);
            let cross = ax * by - bx * ay;
            area += cross;
            x += (ax + bx) * cross;
            y += (ay + by) * cross;
        }
        if area != 0.0 {
            self.add(2, x / (3.0 * area), y / (3.0 * area), sign * area.abs());
        }
    }

    fn geometry(&mut self, g: &Geometry) {
        if g.is_curved() {
            return self.geometry(&g.to_linear());
        }
        match g {
            Geometry::Point(c) => self.add(0, c.x - self.origin.0, c.y - self.origin.1, 1.0),
            Geometry::MultiPoint(cs) => cs.iter().for_each(|c| self.add(0, c.x - self.origin.0, c.y - self.origin.1, 1.0)),
            Geometry::LineString(cs) => self.line(cs, false),
            Geometry::MultiLineString(ls) => ls.iter().for_each(|cs| self.line(cs, false)),
            Geometry::Polygon { exterior, interiors } => {
                self.ring(exterior, 1.0);
                interiors.iter().for_each(|r| self.ring(r, -1.0));
            }
            Geometry::MultiPolygon(ps) => {
                for (e, hs) in ps {
                    self.ring(e, 1.0);
                    hs.iter().for_each(|r| self.ring(r, -1.0));
                }
            }
            Geometry::GeometryCollection(gs) => gs.iter().for_each(|g| self.geometry(g)),
            Geometry::CircularString(_)
            | Geometry::CompoundCurve(_)
            | Geometry::CurvePolygon { .. }
            | Geometry::MultiCurve(_)
            | Geometry::MultiSurface(_) => unreachable!("linearized above"),
        }
    }

    fn point(&self) -> Option<Coord> {
        self.sums.iter().rev().find(|s| s.2 > 0.0).map(|&(x, y, w)| Coord::xy(self.origin.0 + x / w, self.origin.1 + y / w))
    }
}

fn tag_feature_error(index: usize, err: Error) -> Error {
    let msg = format!("feature {index}: {err}");
    match err {
        Error::InvalidArgument(_) => Error::InvalidArgument(msg),
        Error::InvalidData(_) => Error::InvalidData(msg),
        Error::Crs(_) => Error::Crs(msg),
        Error::Unsupported(_) => Error::Unsupported(msg),
        Error::Vector(_) => Error::InvalidData(msg),
        Error::ResourceLimit(_) => Error::ResourceLimit(msg),
        Error::Http(_) => Error::Http(msg),
        Error::Tls(_) => Error::Tls(msg),
        Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), msg)),
        other => other,
    }
}

/// Applies `f` in parallel over optional items, preserving `None` entries, forwarding any warnings
/// recorded on worker threads back to the caller thread tagged with their item index
/// (`feature {i}: ...`, matching error messages), even when another item fails, and reporting
/// the lowest failing index on error (matching [`crate::ops::simplify_dp::simplify_wkb_many`]).
pub fn map_opt_many<I, T, F>(items: &[Option<I>], f: F) -> Result<Vec<Option<T>>>
where
    I: Sync,
    T: Send,
    F: Fn(&I) -> Result<T> + Sync,
{
    let results: Vec<(Result<Option<T>>, Vec<String>)> = crate::par::map_range(items.len(), |i| match &items[i] {
        Some(item) => {
            let (res, warns) = crate::warnings::capture(|| f(item));
            (res.map(Some).map_err(|e| tag_feature_error(i, e)), warns)
        }
        None => (Ok(None), Vec::new()),
    });
    let mut out = Vec::with_capacity(results.len());
    let mut first_err: Option<Error> = None;
    for (i, (res, warns)) in results.into_iter().enumerate() {
        for warning in warns {
            crate::warnings::warn(format!("feature {i}: {warning}"));
        }
        match res {
            Ok(v) if first_err.is_none() => out.push(v),
            Ok(_) => {}
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(out)
}

/// Encodes `geometry` as ISO WKB when `srid` is `None`, or PostGIS EWKB with `srid` when `Some`.
pub fn encode_wkb_optional_srid(geometry: &Geometry, srid: Option<i32>) -> Vec<u8> {
    match srid {
        Some(code) => geometry.to_ewkb(Some(code)),
        None => geometry.to_wkb(),
    }
}

/// Returns whether reprojection from `src` to `dst` with `options` is an exact identity transform
/// (same known CRS and no differing or one-sided coordinate epochs).
pub fn is_identity_reprojection(
    src: &crate::crs::SpatialRef,
    dst: &crate::crs::SpatialRef,
    options: &crate::crs::TransformOptions,
) -> bool {
    crate::vector::geometry::is_identity_transform(src, dst, options)
}

/// Reprojects WKB/EWKB geometries in parallel using a single [`crate::crs::Transformer`],
/// preserving circular-arc control points and Z/M dimensions.
///
/// Writes ISO WKB when `srid` is `None`, or PostGIS EWKB with `srid` when `Some`.
pub fn reproject_wkb_many<B: AsRef<[u8]> + Sync>(
    items: &[Option<B>],
    src: &crate::crs::SpatialRef,
    dst: &crate::crs::SpatialRef,
    options: &crate::crs::TransformOptions,
    srid: Option<i32>,
) -> Result<Vec<Option<Vec<u8>>>> {
    reproject_wkb_many_with_options(items, src, dst, options, srid, &crate::vector::WkbReadOptions::default())
}

/// Reprojects WKB/EWKB geometries in parallel using a single [`crate::crs::Transformer`] and
/// WKB read options (such as `warn_unclosed_ring: false`).
pub fn reproject_wkb_many_with_options<B: AsRef<[u8]> + Sync>(
    items: &[Option<B>],
    src: &crate::crs::SpatialRef,
    dst: &crate::crs::SpatialRef,
    options: &crate::crs::TransformOptions,
    srid: Option<i32>,
    wkb_options: &crate::vector::WkbReadOptions,
) -> Result<Vec<Option<Vec<u8>>>> {
    options.validate()?;
    if is_identity_reprojection(src, dst, options) {
        return map_opt_many(items, |bytes| {
            let geom = Geometry::from_wkb_with_options(bytes.as_ref(), wkb_options).map_err(Error::from)?;
            Ok(encode_wkb_optional_srid(&geom, srid))
        });
    }
    let t = crate::crs::Transformer::with_options(src, dst, options)?;
    let res = reproject_wkb_many_with_transformer(items, &t, srid, wkb_options);
    if res.is_err() {
        t.suppress_warnings_on_drop();
    }
    res
}

/// Reprojects WKB/EWKB geometries in parallel using an existing [`crate::crs::Transformer`].
pub fn reproject_wkb_many_with_transformer<B: AsRef<[u8]> + Sync>(
    items: &[Option<B>],
    t: &crate::crs::Transformer,
    srid: Option<i32>,
    wkb_options: &crate::vector::WkbReadOptions,
) -> Result<Vec<Option<Vec<u8>>>> {
    let before = t.diagnostic_snapshot();
    let out = match map_opt_many(items, |bytes| {
        let geom = Geometry::from_wkb_with_options(bytes.as_ref(), wkb_options).map_err(Error::from)?;
        let projected = t.transform_geometry_unchecked(&geom)?;
        Ok(encode_wkb_optional_srid(&projected, srid))
    }) {
        Ok(out) => out,
        Err(err) => {
            t.restore_diagnostics_on_error(before);
            return Err(err);
        }
    };
    // Every coordinate call above propagates `ONLY_BEST=YES` / `ALLOW_BALLPARK=NO` directly;
    // avoid `check_policy()` here so a concurrent failing call on a shared `Transformer` cannot
    // spuriously fail this batch via shared diagnostic bits.
    t.flush_warnings();
    Ok(out)
}
