// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalalg_vector_clip.cpp
// No code is translated from these sources.

//! Polygon clipping for vector features, with boundary-inclusive XY predicates.
//!
//! Clipping never reprojects the input. Only an explicitly referenced clip region is
//! transformed into the input layer's CRS. Points retain their coordinates; line cuts
//! interpolate source Z/M. Polygon topology is constructed in XY.
use crate::crs::SpatialRef;
use crate::vector::{Coord, Ring};
use crate::{Error, Feature, Geometry, GeometryType, Layer, RasterDataset, Result};
use geo::algorithm::kernels::{Kernel, Orientation, RobustKernel};
use geo::algorithm::line_intersection::{LineIntersection, line_intersection};
use geo::{Area, BooleanOps, BoundingRect, CoordsIter, Intersects};
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{AABB, RTree};
use std::collections::{BTreeMap, HashMap, HashSet};

use super::raster_clip::is_areal;
use super::topology::{from_polygons, polygons, require_valid, union};

/// A polygonal clipping region. An absent CRS means the input layer's coordinates.
#[derive(Debug, Clone)]
pub struct ClipRegion {
    /// Polygon or multipolygon; holes are honored. An empty multipolygon clips everything out.
    pub geometry: Geometry,
    /// Coordinate reference of the region, when different from the input's.
    pub crs: Option<SpatialRef>,
    /// The bounds, in `crs`, of the collection features of a template that hold points or lines
    /// beside their polygons. The region drops those members; `gdal raster clip --only-bbox`
    /// still takes their extent, and refuses to mask with such a template.
    pub(crate) dropped_extent: Option<(f64, f64, f64, f64)>,
}

/// Selection and attribute/SQL filtering of a vector clipping template.
#[derive(Debug, Clone, Default)]
pub struct ClipTemplateOptions {
    /// Select a template layer; otherwise exactly one layer is required after SQL.
    pub layer: Option<String>,
    /// OGR SQL WHERE subset supported by vector conversion; exclusive with SQL.
    pub where_clause: Option<String>,
    /// SELECT subset supported by vector conversion; exclusive with WHERE.
    pub sql: Option<String>,
}

impl ClipRegion {
    /// Constructs a finite, nonempty axis-aligned rectangle, in GIS XY axis order.
    pub fn bbox(bounds: [f64; 4], crs: Option<SpatialRef>) -> Result<Self> {
        let [x0, y0, x1, y1] = bounds;
        if bounds.iter().any(|v| !v.is_finite()) || x0 >= x1 || y0 >= y1 {
            return Err(Error::InvalidArgument("clip bbox requires finite xmin < xmax and ymin < ymax".into()));
        }
        Ok(Self {
            geometry: Geometry::Polygon {
                exterior: Ring(vec![Coord::xy(x0, y0), Coord::xy(x1, y0), Coord::xy(x1, y1), Coord::xy(x0, y1), Coord::xy(x0, y0)]),
                interiors: vec![],
            },
            crs,
            dropped_extent: None,
        })
    }

    /// The rectangle `(min_x, min_y, max_x, max_y)` outside which no feature of the input can reach
    /// the region, to read only the features near it (`VectorOpenOptions::spatial_filter`). `None`
    /// when the region has a CRS of its own, as the input's is not known before it is read, or is
    /// empty, or when `path` is not a local FlatGeobuf, GeoPackage or GeoParquet file, the formats
    /// whose filtered read keeps every feature that touches the rectangle: a service (WFS, OGC API
    /// Features) would apply it by its own rules, a tile archive selects tiles that overlap it and
    /// finds its layers in them, and other files are read whole anyway. A feature left out of the
    /// read is also left out of the clip, except that an invalid one is no longer refused.
    pub fn input_filter(&self, path: &str) -> Option<(f64, f64, f64, f64)> {
        use crate::formats::VectorDriver as D;
        let local = matches!(crate::vfs::Location::parse(path), crate::vfs::Location::Local(file) if file.is_file());
        let filtered = matches!(D::for_extension(path), Some(D::FlatGeobuf | D::GPKG | D::Parquet));
        if self.crs.is_some() || !local || !filtered {
            return None;
        }
        self.geometry.bbox().map(|b| (b.min_x, b.min_y, b.max_x, b.max_y))
    }

    /// Reads a polygon/multipolygon as WKT or GeoJSON. GeoJSON defaults to EPSG:4326,
    /// including a legacy embedded CRS when present; WKT defaults to the input layer's CRS.
    pub fn parse(text: &str, crs: Option<SpatialRef>) -> Result<Self> {
        let json = text.trim_start().starts_with('{');
        let (bytes, name) = if json {
            (text.as_bytes().to_vec(), "region.geojson")
        } else {
            (format!("WKT\n\"{}\"\n", text.replace('"', "\"\"")).into_bytes(), "region.csv")
        };
        let ds = crate::memory::open_vector_bytes(bytes, name, &Default::default())?;
        if ds.layers.len() != 1 || ds.layers[0].features.len() != 1 {
            return Err(Error::InvalidArgument("clip geometry must contain exactly one polygonal feature".into()));
        }
        let layer = &ds.layers[0];
        let geometry = layer.features[0].geometry.clone().ok_or_else(|| Error::InvalidArgument("null clip geometry".into()))?;
        require_valid(&geometry, 0)?;
        polygons(&geometry, 0)?;
        let crs = crs.or_else(|| json.then(|| SpatialRef::from_layer(layer)));
        Ok(Self { geometry, crs, dropped_extent: None })
    }

    /// Unions the areal features of a template layer, as GDAL 3.13.3's clip template does
    /// (`apps/gdalalg_clip_common.cpp`): nulls are ignored, points and lines are skipped with a
    /// warning, a collection with an areal member counts (its points and lines are dropped from
    /// the region), and invalid areal features are rejected. A template with no areal feature is
    /// an error ("no clipping geometry found"). Overlapping template polygons do not duplicate
    /// clipped features.
    pub fn from_layer(layer: &Layer) -> Result<Self> {
        let mut shapes = Vec::new();
        let mut skipped = false;
        let mut dropped: Vec<(f64, f64, f64, f64)> = Vec::new();
        for f in &layer.features {
            let Some(g) = &f.geometry else { continue };
            if !is_areal(g) {
                skipped = true;
                continue;
            }
            require_valid(g, f.fid)?;
            if has_non_areal_member(g) {
                dropped.extend(g.bbox().map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)));
            }
            let polygons = areal_polygons(g, f.fid)?;
            // An empty polygon clips nothing, as a null geometry.
            if !polygons.0.is_empty() {
                shapes.push(polygons);
            }
        }
        if skipped {
            crate::warnings::warn("non-polygonal geometry in the clipping template is ignored".into());
        }
        let geometry = match shapes.as_slice() {
            [] => return Err(Error::InvalidArgument("no clipping geometry found: the template has no polygons".into())),
            [shape] => from_polygons(shape.clone()),
            _ if shapes.iter().all(|s| s == &shapes[0]) => from_polygons(shapes[0].clone()),
            _ => from_polygons(union_regions(&shapes)?),
        };
        let crs = SpatialRef::from_layer(layer);
        Ok(Self { geometry, crs: (!crs.is_unknown()).then_some(crs), dropped_extent: crate::vector::extent_of(dropped.into_iter()) })
    }

    /// Selects/filters a vector template and unions its polygonal features.
    pub fn from_layers(layers: &[Layer], options: &ClipTemplateOptions) -> Result<Self> {
        if options.where_clause.is_some() && options.sql.is_some() {
            return Err(Error::InvalidArgument("like_where and like_sql are mutually exclusive".into()));
        }
        let selected = if let Some(name) = &options.layer {
            std::slice::from_ref(
                layers
                    .iter()
                    .find(|l| &l.name == name)
                    .ok_or_else(|| Error::InvalidArgument(format!("no template layer named '{name}'")))?,
            )
        } else {
            layers
        };
        if options.where_clause.is_none() && options.sql.is_none() {
            if selected.len() != 1 {
                return Err(Error::InvalidArgument("clip template needs one vector layer; select it with like_layer or like_sql".into()));
            }
            return Self::from_layer(&selected[0]);
        }
        let selected = super::vector_filter::translate(
            selected,
            &super::vector_filter::VectorTranslateOptions {
                where_clause: options.where_clause.clone(),
                sql: options.sql.clone(),
                ..Default::default()
            },
        )?;
        if selected.len() != 1 {
            return Err(Error::InvalidArgument("clip template needs one vector layer; select it with like_layer or like_sql".into()));
        }
        Self::from_layer(&selected[0])
    }

    /// Opens a native/remote template, using metadata-only raster reads where the driver
    /// supports lazy access. Vector selection uses the same options as in-memory templates.
    #[cfg(fs)]
    pub fn from_path(path: &str, options: &ClipTemplateOptions) -> Result<Self> {
        let kind = crate::inspection::identify(path, false)?;
        let may_raster = kind.as_ref().is_some_and(|i| i.kinds.contains(&crate::formats::Kind::Raster));
        let raster_only = may_raster && kind.as_ref().is_some_and(|i| !i.kinds.contains(&crate::formats::Kind::Vector));
        let vector_options = options.layer.is_some() || options.where_clause.is_some() || options.sql.is_some();
        if raster_only {
            if vector_options {
                return Err(Error::InvalidArgument("like_layer/where/sql require a vector template".into()));
            }
            return Self::from_raster(&crate::open_raster_lazy(path)?.header());
        }
        let read_options = crate::VectorOpenOptions { layers: options.layer.iter().cloned().collect(), ..Default::default() };
        match super::vector_filter::open_layers(path, &read_options) {
            Ok(layers) if layers.is_empty() && may_raster && !vector_options => Self::from_raster(&crate::open_raster_lazy(path)?.header()),
            Ok(layers) => Self::from_layers(&layers, options),
            Err(vector_error) if may_raster && !vector_options => match crate::open_raster_lazy(path) {
                Ok(raster) => Self::from_raster(&raster.header()),
                Err(_) => Err(vector_error),
            },
            Err(error) => Err(error),
        }
    }

    /// The rectangular bounds of a raster template, including rotated affine grids.
    /// No raster pixels are needed.
    pub fn from_raster(source: &RasterDataset) -> Result<Self> {
        let gt = source.geo_transform();
        let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for (x, y) in [
            (0., 0.),
            (source.raster.cols as f64, 0.),
            (0., source.raster.rows as f64),
            (source.raster.cols as f64, source.raster.rows as f64),
        ] {
            let (x, y) = (gt[0] + gt[1] * x + gt[2] * y, gt[3] + gt[4] * x + gt[5] * y);
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x);
            bounds[3] = bounds[3].max(y);
        }
        Self::bbox(bounds, (!source.crs().is_unknown()).then(|| source.crs()))
    }
}

/// Whether a collection holds a member that is not areal (a point or a line).
fn has_non_areal_member(g: &Geometry) -> bool {
    matches!(g, Geometry::GeometryCollection(gs) if gs.iter().any(|m| !is_areal(m) || has_non_areal_member(m)))
}

fn areal_polygons(g: &Geometry, fid: u64) -> Result<geo::MultiPolygon<f64>> {
    match g {
        // A collection's members are validated one by one and may overlap: union them, as the
        // features of a template are unioned.
        Geometry::GeometryCollection(gs) => {
            let mut parts = gs.iter().filter(|m| is_areal(m)).map(|m| areal_polygons(m, fid)).collect::<Result<Vec<_>>>()?;
            parts.retain(|p| !p.0.is_empty());
            match parts.len() {
                0 | 1 => Ok(parts.pop().unwrap_or(geo::MultiPolygon(vec![]))),
                _ => union_regions(&parts),
            }
        }
        _ => polygons(g, fid),
    }
}

/// Clips features to a region, preserving attributes, schema, layer name and CRS.
/// Null/empty results are omitted. Single-type layers split multipart results and
/// omit lower-dimensional contacts; multi-type layers keep their declared type, or its straight
/// counterpart for curves: curves become straight segments.
/// Unspecified/collection layers retain boundary-only line/point intersections.
/// Output feature IDs are sequential from 1, including after multipart splitting.
/// Invalid geometries and explicit known/unknown CRS mismatches are errors.
/// Region vertices are reprojected without densification; edges are straight in
/// the input CRS after transformation, matching GDAL 3.13.3 vector clipping.
pub fn clip(layer: &Layer, region: &ClipRegion) -> Result<Layer> {
    let mask = region_mask(layer, region)?;
    // The mask strokes curves, so the parts are straight.
    let mut out = super::geometry::header(layer, layer.geom_type.map(GeometryType::to_linear));
    out.features = clip_features(&layer.features, layer.geom_type, &mask)?;
    for (k, f) in out.features.iter_mut().enumerate() {
        f.fid = k as u64 + 1;
        f.attributes.resize(layer.schema.len(), crate::FieldValue::Null);
    }
    Ok(out)
}

/// The mask of a region in the CRS of `layer`, whose features are not read.
pub(super) fn region_mask(layer: &Layer, region: &ClipRegion) -> Result<Mask> {
    require_valid(&region.geometry, 0)?;
    let target = SpatialRef::from_layer(layer);
    let transformed = if let Some(crs) = &region.crs {
        if crs.is_unknown() != target.is_unknown() {
            return Err(Error::Crs("cannot transform a clipping region between known and unknown CRSs".into()));
        }
        if !crs.is_unknown() && !crs.same_as(&target) {
            let mut template = Layer::new("clip");
            crs.apply_to_layer(&mut template);
            template.features.push(Feature { fid: 1, geometry: Some(region.geometry.clone()), attributes: vec![] });
            Some(crate::vector::reproject_layer(&template, &target)?.features.remove(0).geometry.unwrap())
        } else {
            None
        }
    } else {
        None
    };
    let geometry = transformed.as_ref().unwrap_or(&region.geometry);
    // The original region was already checked above. Reprojection can change
    // topology, so only transformed geometry needs a second validation.
    if transformed.is_some() {
        require_valid(geometry, 0)?;
    }
    Ok(Mask::new(polygons(geometry, 0)?).with_noded_lines())
}

/// The parts inside the mask of features of the declared type `ty`, in the features' order, each with
/// the id and the attributes of the one it comes from.
pub(super) fn clip_features(features: &[Feature], ty: Option<GeometryType>, mask: &Mask) -> Result<Vec<Feature>> {
    // The pool pays off only for many features.
    clip_features_on(features, ty, mask, crate::par::threads() > 1 && features.len() >= 512)
}

/// [`clip_features`]. Chunked, the features are clipped in chunks on the pool and gathered in order, so
/// the output and the first error are those of a sequential pass.
fn clip_features_on(features: &[Feature], ty: Option<GeometryType>, mask: &Mask, chunked: bool) -> Result<Vec<Feature>> {
    let keep_lower = matches!(ty, None | Some(GeometryType::GeometryCollection));
    let one = |f: &Feature, into: &mut Vec<Feature>| -> Result<()> {
        let Some(g) = &f.geometry else { return Ok(()) };
        require_valid(g, f.fid)?;
        let mut parts = Vec::new();
        mask.intersection(g, keep_lower, &mut parts)?;
        for geometry in fit_type(parts, ty) {
            into.push(Feature { fid: f.fid, geometry: Some(geometry), attributes: f.attributes.clone() });
        }
        Ok(())
    };
    let n = features.len();
    if !chunked {
        let mut out = Vec::new();
        features.iter().try_for_each(|f| one(f, &mut out))?;
        return Ok(out);
    }
    let size = crate::par::chunk_len(n, 256);
    let chunks = crate::par::map_range(n.div_ceil(size), |c| {
        let mut out = Vec::new();
        features[c * size..n.min((c + 1) * size)].iter().try_for_each(|f| one(f, &mut out)).map(|()| out)
    });
    Ok(chunks.into_iter().collect::<Result<Vec<_>>>()?.into_iter().flatten().collect())
}

/// The cuts of each segment of a line made by its own meetings, by segment: a point by the bits of its
/// fraction along the segment (non-negative, so in order), kept once, so that many segments meeting
/// at the same points cost memory per distinct point.
type SelfCuts = HashMap<usize, BTreeMap<u64, Coord>>;

/// A segment of a clipped line, and the part (line of a multi-line) it belongs to.
struct Segment<'a> {
    a: &'a Coord,
    b: &'a Coord,
    part: usize,
    /// Its extent: x min, x max, y min, y max.
    span: [f64; 4],
}

pub(super) struct Mask {
    area: geo::MultiPolygon<f64>,
    bounds: Option<geo::Rect<f64>>,
    edges: Vec<geo::Line<f64>>,
    index: RTree<GeomWithData<Rectangle<[f64; 2]>, usize>>,
    vertices: RTree<[f64; 2]>,
    /// Whether a line is cut where it meets itself, as GEOS's overlay does.
    node_lines: bool,
}

fn envelope(line: geo::Line<f64>) -> AABB<[f64; 2]> {
    AABB::from_corners(
        [line.start.x.min(line.end.x), line.start.y.min(line.end.y)],
        [line.start.x.max(line.end.x), line.start.y.max(line.end.y)],
    )
}
fn xy(c: &Coord) -> geo::Coord<f64> {
    geo::coord! { x: c.x, y: c.y }
}
fn same(a: &Coord, b: &Coord) -> bool {
    a.x == b.x && a.y == b.y
}
/// The bits of a coordinate's XY, with -0.0 as 0.0, to hash and compare points exactly.
fn point_key(c: &Coord) -> [u64; 2] {
    [if c.x == 0.0 { 0 } else { c.x.to_bits() }, if c.y == 0.0 { 0 } else { c.y.to_bits() }]
}
/// Which side of a line a point is on, 1 or -1, by plain floating point with a margin for its rounding;
/// 0 when the point may lie on the line.
fn side(l: geo::Line<f64>, p: geo::Coord<f64>) -> i8 {
    let a = (l.end.x - l.start.x) * (p.y - l.start.y);
    let b = (l.end.y - l.start.y) * (p.x - l.start.x);
    let margin = 1e-12 * (a.abs() + b.abs());
    if a - b > margin {
        1
    } else if b - a > margin {
        -1
    } else {
        0
    }
}
/// Whether two segments surely do not meet: each lies wholly to one side of the other's line.
fn surely_apart(a: geo::Line<f64>, b: geo::Line<f64>) -> bool {
    side(a, b.start) * side(a, b.end) > 0 || side(b, a.start) * side(b, a.end) > 0
}
fn point(c: &Coord) -> geo::Point<f64> {
    geo::Point(xy(c))
}
fn interpolate(a: &Coord, b: &Coord, t: f64, c: geo::Coord<f64>) -> Coord {
    if t == 0.0 {
        return a.clone();
    }
    if t == 1.0 {
        return b.clone();
    }
    Coord { x: c.x, y: c.y, z: a.z.zip(b.z).map(|(a, b)| a + t * (b - a)), m: a.m.zip(b.m).map(|(a, b)| a + t * (b - a)) }
}
fn fraction(line: geo::Line<f64>, c: geo::Coord<f64>) -> f64 {
    let dx = line.end.x - line.start.x;
    let dy = line.end.y - line.start.y;
    (if dx.abs() >= dy.abs() { (c.x - line.start.x) / dx } else { (c.y - line.start.y) / dy }).clamp(0.0, 1.0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PointLocation {
    Outside,
    Boundary,
    Interior,
}

impl Mask {
    pub(super) fn new(area: geo::MultiPolygon<f64>) -> Self {
        let edges: Vec<_> = area.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors())).flat_map(|r| r.lines()).collect();
        let index =
            RTree::bulk_load(edges.iter().enumerate().map(|(i, l)| GeomWithData::new(Rectangle::from_aabb(envelope(*l)), i)).collect());
        let bounds = area.bounding_rect();
        let vertices = RTree::bulk_load(area.coords_iter().map(|c| [c.x, c.y]).collect());
        Self { area, bounds, edges, index, vertices, node_lines: false }
    }
    /// Cuts the lines it clips where they meet themselves or one another, as GEOS's overlay (and
    /// so `gdal vector clip`) does: a line crossing itself comes out as one line per loop and tail.
    pub(super) fn with_noded_lines(mut self) -> Self {
        self.node_lines = true;
        self
    }
    fn locate(&self, p: geo::Coord<f64>) -> PointLocation {
        let Some(bounds) = self.bounds else {
            return PointLocation::Outside;
        };
        if p.x < bounds.min().x || p.x > bounds.max().x || p.y < bounds.min().y || p.y > bounds.max().y {
            return PointLocation::Outside;
        }
        let ray = AABB::from_corners([p.x, p.y], [bounds.max().x, p.y]);
        let mut inside = false;
        for entry in self.index.locate_in_envelope_intersecting(ray) {
            let edge = self.edges[entry.data];
            let orientation = RobustKernel::orient2d(edge.start, edge.end, p);
            if orientation == Orientation::Collinear
                && p.x >= edge.start.x.min(edge.end.x)
                && p.x <= edge.start.x.max(edge.end.x)
                && p.y >= edge.start.y.min(edge.end.y)
                && p.y <= edge.start.y.max(edge.end.y)
            {
                return PointLocation::Boundary;
            }
            // Half-open vertical intervals count shared vertices only once.
            if (edge.start.y > p.y) != (edge.end.y > p.y)
                && ((edge.start.y < edge.end.y && orientation == Orientation::CounterClockwise)
                    || (edge.start.y > edge.end.y && orientation == Orientation::Clockwise))
            {
                inside = !inside;
            }
        }
        if inside { PointLocation::Interior } else { PointLocation::Outside }
    }
    pub(super) fn covers(&self, p: geo::Coord<f64>) -> bool {
        self.locate(p) != PointLocation::Outside
    }
    fn contains_strictly(&self, p: geo::Coord<f64>) -> bool {
        self.locate(p) == PointLocation::Interior
    }
    fn edges_at(&self, line: geo::Line<f64>) -> impl Iterator<Item = geo::Line<f64>> + '_ {
        self.index.locate_in_envelope_intersecting(envelope(line)).map(|e| self.edges[e.data])
    }
    /// The cuts of a line's own segments: where two of them meet other than end to end (a crossing,
    /// a vertex on another segment, an overlap), as the cuts of each segment, and the meeting points.
    /// A crossing takes the mean Z and M of its two segments, as GEOS does.
    fn self_nodes(&self, parts: &[&[Coord]]) -> (SelfCuts, HashSet<[u64; 2]>) {
        let mut cuts = SelfCuts::new();
        let mut nodes = HashSet::new();
        // Cuts matter only where the line is inside the region, so a line outside its bounds has none.
        let Some(bounds) = self.bounds else {
            return (cuts, nodes);
        };
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for coords in parts {
            for c in *coords {
                lo = [lo[0].min(c.x), lo[1].min(c.y)];
                hi = [hi[0].max(c.x), hi[1].max(c.y)];
            }
        }
        if lo[0] > bounds.max().x || hi[0] < bounds.min().x || lo[1] > bounds.max().y || hi[1] < bounds.min().y {
            return (cuts, nodes);
        }
        let mut segments = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
        for (part, coords) in parts.iter().enumerate() {
            for p in coords.windows(2).filter(|p| !same(&p[0], &p[1])) {
                let span = [p[0].x.min(p[1].x), p[0].x.max(p[1].x), p[0].y.min(p[1].y), p[0].y.max(p[1].y)];
                segments.push(Segment { a: &p[0], b: &p[1], part, span });
            }
        }
        let n = segments.len();
        if n < 2 {
            return (cuts, nodes);
        }
        let line = |i: usize| geo::Line::new(xy(segments[i].a), xy(segments[i].b));
        let mut pair = |i: usize, j: usize| {
            let (si, sj) = (&segments[i], &segments[j]);
            let (li, lj) = (line(i), line(j));
            // Segments next to each other, or the ends of a closed line, share a vertex, and meet
            // elsewhere only by retracing one another.
            let neighbours = si.part == sj.part
                && (j == i + 1
                    || ((i == 0 || segments[i - 1].part != si.part)
                        && (j + 1 == n || segments[j + 1].part != sj.part)
                        && same(si.a, sj.b)));
            if if neighbours { side(li, lj.end) != 0 } else { surely_apart(li, lj) } {
                return;
            }
            let Some(hit) = line_intersection(li, lj) else { return };
            let points = match hit {
                LineIntersection::SinglePoint { intersection, .. } if !neighbours => [Some(intersection), None],
                LineIntersection::SinglePoint { .. } => return,
                LineIntersection::Collinear { intersection } => [Some(intersection.start), Some(intersection.end)],
            };
            for c in points.into_iter().flatten() {
                let (ti, tj) = (fraction(li, c), fraction(lj, c));
                let (ci, cj) = (interpolate(si.a, si.b, ti, c), interpolate(sj.a, sj.b, tj, c));
                // A vertex of the line, where the meeting is at one, gives its Z/M to both segments (the
                // earlier one when both are vertices); else it is the mean of the two, as GEOS does.
                let mean = |a: Option<f64>, b: Option<f64>| a.zip(b).map(|(a, b)| (a + b) / 2.0);
                let node = if ti == 0.0 || ti == 1.0 {
                    ci
                } else if tj == 0.0 || tj == 1.0 {
                    cj
                } else {
                    Coord { x: ci.x, y: ci.y, z: mean(ci.z, cj.z), m: mean(ci.m, cj.m) }
                };
                nodes.insert(point_key(&node));
                // `+ 0.0` turns -0.0 into 0.0.
                cuts.entry(j).or_default().entry((tj + 0.0).to_bits()).or_insert_with(|| node.clone());
                cuts.entry(i).or_default().entry((ti + 0.0).to_bits()).or_insert(node);
            }
        };
        let meets = |a: &[f64; 4], b: &[f64; 4]| a[0] <= b[1] && b[0] <= a[1] && a[2] <= b[3] && b[2] <= a[3];
        if n > 32 {
            let tree = RTree::bulk_load(
                segments
                    .iter()
                    .enumerate()
                    .map(|(i, s)| GeomWithData::new(Rectangle::from_corners([s.span[0], s.span[2]], [s.span[1], s.span[3]]), i))
                    .collect(),
            );
            // The pairs in the order of the brute-force loop below, so that where three or more
            // segments meet at one point, the same pair gives it its Z/M whatever the line's length.
            let mut found = Vec::new();
            for (i, segment) in segments.iter().enumerate() {
                let s = segment.span;
                found.clear();
                found.extend(
                    tree.locate_in_envelope_intersecting(AABB::from_corners([s[0], s[2]], [s[1], s[3]])).map(|e| e.data).filter(|&j| j > i),
                );
                found.sort_unstable();
                found.iter().for_each(|&j| pair(i, j));
            }
        } else {
            for (i, si) in segments.iter().enumerate() {
                for (j, sj) in segments.iter().enumerate().skip(i + 1) {
                    if meets(&si.span, &sj.span) {
                        pair(i, j);
                    }
                }
            }
        }
        (cuts, nodes)
    }
    /// Clips the lines of one geometry. With `node_lines`, they are cut where they meet themselves or
    /// one another, as GEOS's overlay cuts them; the cuts are found on the source segments.
    fn line(&self, parts: &[&[Coord]], keep_lower: bool, out: &mut Vec<Geometry>) {
        let (self_cuts, mut nodes) = if self.node_lines { self.self_nodes(parts) } else { Default::default() };
        let mut lines: Vec<Vec<Coord>> = Vec::new();
        let mut contacts = Vec::new();
        // Lines retracing one another leave the same piece twice; GEOS keeps one. Only overlapping
        // segments (or identical parts) can repeat a piece, and each records a node, so the check
        // runs only when there is one. A piece is a straight segment, its two ends identify it.
        let mut pieces = HashSet::new();
        let mut index = 0;
        for coords in parts {
            let part_start = lines.len();
            for pair in coords.windows(2) {
                if same(&pair[0], &pair[1]) {
                    continue;
                }
                let segment_index = index;
                index += 1;
                let (a, b) = (&pair[0], &pair[1]);
                let segment = geo::Line::new(xy(a), xy(b));
                // A meeting's point comes first: where the cuts share a fraction, the first is kept.
                let mut cuts: Vec<_> = self_cuts
                    .get(&segment_index)
                    .map(|m| m.iter().map(|(t, c)| (f64::from_bits(*t), c.clone())).collect())
                    .unwrap_or_default();
                let meetings = cuts.len();
                cuts.extend([(0.0, a.clone()), (1.0, b.clone())]);
                for edge in self.edges_at(segment) {
                    if let Some(hit) = line_intersection(segment, edge) {
                        let points = match hit {
                            LineIntersection::SinglePoint { intersection, .. } => vec![intersection],
                            LineIntersection::Collinear { intersection } => vec![intersection.start, intersection.end],
                        };
                        for c in points {
                            let t = fraction(segment, c);
                            let cut = interpolate(a, b, t, c);
                            // An edge cut within rounding of a meeting is the meeting: a crossing a few ulps
                            // off the edge would otherwise leave a piece of that length. Require coordinate-level
                            // agreement too so a very long segment does not snap distinct boundary cuts to a
                            // distant meeting with a nearby fraction.
                            let near_meeting = |m: &(f64, Coord)| {
                                if (m.0 - t).abs() > 1e-12 {
                                    return false;
                                }
                                let scale = 1.0_f64.max(cut.x.abs()).max(cut.y.abs()).max(m.1.x.abs()).max(m.1.y.abs());
                                let tol = 1e-12 * scale;
                                (m.1.x - cut.x).abs() <= tol && (m.1.y - cut.y).abs() <= tol
                            };
                            let (t, cut) = cuts[..meetings].iter().find(|m| near_meeting(m)).cloned().unwrap_or((t, cut));
                            // A vertex on the region's edge is a node, where the line is cut as it touches the edge.
                            if self.node_lines && (t == 0.0 || t == 1.0) {
                                nodes.insert(point_key(&cut));
                            }
                            cuts.push((t, cut));
                        }
                    }
                }
                cuts.sort_by(|a, b| a.0.total_cmp(&b.0));
                cuts.dedup_by(|a, b| a.0 == b.0);
                for cut in cuts.windows(2) {
                    let mid = geo::Point::new(cut[0].1.x * 0.5 + cut[1].1.x * 0.5, cut[0].1.y * 0.5 + cut[1].1.y * 0.5);
                    if self.covers(mid.0) {
                        let start = &cut[0].1;
                        let end = &cut[1].1;
                        let (from, to) = (point_key(start), point_key(end));
                        // A piece that rounding made a point is dropped only where cuts are noded, so that
                        // layer_algebra's lines are as before.
                        if (self.node_lines && same(start, end)) || (!nodes.is_empty() && !pieces.insert((from.min(to), from.max(to)))) {
                            continue;
                        }
                        let joins = lines.len() > part_start && !nodes.contains(&from);
                        if let Some(last) = lines.last_mut().filter(|l| joins && same(l.last().unwrap(), start)) {
                            last.push(end.clone());
                        } else {
                            lines.push(vec![start.clone(), end.clone()]);
                        }
                    }
                }
                if keep_lower {
                    contacts.extend(cuts.into_iter().map(|(_, c)| c).filter(|c| self.covers(xy(c))));
                }
            }
        }
        if !contacts.is_empty() {
            let segments: Vec<_> = lines
                .iter()
                .map(Vec::as_slice)
                .chain(out.iter().filter_map(|g| if let Geometry::LineString(cs) = g { Some(cs.as_slice()) } else { None }))
                .flat_map(|l| l.windows(2))
                .map(|p| geo::Line::new(xy(&p[0]), xy(&p[1])))
                .collect();
            let segment_index = RTree::bulk_load(
                segments.iter().enumerate().map(|(i, l)| GeomWithData::new(Rectangle::from_aabb(envelope(*l)), i)).collect(),
            );
            let on_line = |c: &Coord| {
                segment_index
                    .locate_in_envelope_intersecting(AABB::from_point([c.x, c.y]))
                    .any(|entry| segments[entry.data].intersects(&point(c)))
            };
            out.retain(|g| !matches!(g, Geometry::Point(c) if on_line(c)));
            let mut points: HashSet<_> =
                out.iter().filter_map(|g| if let Geometry::Point(c) = g { Some(point_key(c)) } else { None }).collect();
            for c in contacts {
                if !on_line(&c) && points.insert(point_key(&c)) {
                    out.push(Geometry::Point(c));
                }
            }
        }
        out.extend(lines.into_iter().map(Geometry::LineString));
    }
    pub(super) fn intersection(&self, g: &Geometry, keep_lower: bool, out: &mut Vec<Geometry>) -> Result<()> {
        if g.is_curved() {
            return self.intersection(&g.to_linear(), keep_lower, out);
        }
        match g {
            Geometry::Point(c) => {
                if self.covers(xy(c)) {
                    out.push(g.clone());
                }
            }
            Geometry::MultiPoint(cs) => {
                for c in cs {
                    self.intersection(&Geometry::Point(c.clone()), keep_lower, out)?;
                }
            }
            Geometry::LineString(cs) => self.line(&[cs], keep_lower, out),
            Geometry::MultiLineString(ls) => self.line(&ls.iter().map(Vec::as_slice).collect::<Vec<_>>(), keep_lower, out),
            Geometry::Polygon { .. } | Geometry::MultiPolygon(_) => {
                let shape = polygons(g, 0).expect("validated polygon");
                // Disjoint bounds cannot produce area or boundary contacts.
                if !shape.bounding_rect().zip(self.bounds).is_some_and(|(a, b)| a.intersects(&b)) {
                    return Ok(());
                }
                let result = self.polygon_intersection(&shape)?;
                if keep_lower {
                    self.polygon_contacts(&shape, &result, out);
                }
                out.extend(super::vector_filter::explode(&from_polygons(result)).into_iter().filter(|g| !g.all_coords().is_empty()));
            }
            Geometry::GeometryCollection(gs) => {
                for g in gs {
                    self.intersection(g, keep_lower, out)?;
                }
            }
            Geometry::CircularString(_)
            | Geometry::CompoundCurve(_)
            | Geometry::CurvePolygon { .. }
            | Geometry::MultiCurve(_)
            | Geometry::MultiSurface(_) => unreachable!("linearized above"),
        }
        Ok(())
    }
    fn polygon_intersection(&self, shape: &geo::MultiPolygon<f64>) -> Result<geo::MultiPolygon<f64>> {
        // The polygon engine computes topology on an integer grid. Restore its
        // vertices from the original floating coordinates and robust segment
        // intersections, so shallow-angle cuts do not amplify grid rounding.
        // Every vertex of a linear polygon intersection belongs to this set.
        let source_index = Mask::new(shape.clone());
        let mut exact: Vec<[f64; 2]> = shape.coords_iter().filter(|c| self.covers(*c)).map(|c| [c.x, c.y]).collect();
        let covered = exact.len();
        if let Some(bounds) = source_index.bounds {
            exact.extend(
                self.vertices
                    .locate_in_envelope_intersecting(AABB::from_corners([bounds.min().x, bounds.min().y], [bounds.max().x, bounds.max().y]))
                    .filter(|c| source_index.covers(geo::coord! {x:c[0],y:c[1]}))
                    .copied(),
            );
        }
        for ring in shape.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors())) {
            for line in ring.lines() {
                for edge in self.edges_at(line) {
                    match line_intersection(line, edge) {
                        Some(LineIntersection::SinglePoint { intersection: c, .. }) => exact.push([c.x, c.y]),
                        Some(LineIntersection::Collinear { intersection: l }) => {
                            exact.push([l.start.x, l.start.y]);
                            exact.push([l.end.x, l.end.y]);
                        }
                        None => {}
                    }
                }
            }
        }
        // A polygon wholly inside the region, which no region edge meets and no part of the
        // region lies inside, is the intersection itself: returned with all its vertices, as GEOS
        // returns it, where the polygon engine would drop those its grid makes collinear.
        if covered == shape.coords_count() && exact.len() == covered {
            return Ok(shape.clone());
        }
        let result = shape.intersection(&self.area);
        restore_polygon_vertices(result, exact)
    }

    /// Subtracts `self.area` from `shape`, restoring output vertices to the exact floating-point
    /// input vertices and segment intersections rather than keeping `geo`'s integer-grid rounding.
    pub(super) fn polygon_difference(&self, shape: &geo::MultiPolygon<f64>) -> Result<geo::MultiPolygon<f64>> {
        let Some(mask_bounds) = self.bounds else {
            return Ok(shape.clone());
        };
        if !shape.bounding_rect().is_some_and(|b| b.intersects(&mask_bounds)) {
            return Ok(shape.clone());
        }
        let mut untouched = Vec::new();
        let mut affected = Vec::new();
        for poly in &shape.0 {
            if poly.bounding_rect().is_some_and(|b| b.intersects(&mask_bounds)) {
                affected.push(poly.clone());
            } else {
                untouched.push(poly.clone());
            }
        }
        if affected.is_empty() {
            return Ok(shape.clone());
        }
        let affected = geo::MultiPolygon(affected);
        if affected.intersection(&self.area).0.is_empty() {
            return Ok(shape.clone());
        }
        let result = affected.difference(&self.area);
        if result.0.is_empty() {
            return Ok(geo::MultiPolygon(untouched));
        }
        let source_index = Mask::new(affected.clone());
        let mut exact: Vec<[f64; 2]> = affected.coords_iter().filter(|c| !self.contains_strictly(*c)).map(|c| [c.x, c.y]).collect();
        if let Some(bounds) = source_index.bounds {
            exact.extend(
                self.vertices
                    .locate_in_envelope_intersecting(AABB::from_corners([bounds.min().x, bounds.min().y], [bounds.max().x, bounds.max().y]))
                    .filter(|c| source_index.covers(geo::coord! {x:c[0],y:c[1]}))
                    .copied(),
            );
        }
        for ring in affected.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors())) {
            for line in ring.lines() {
                for edge in self.edges_at(line) {
                    match line_intersection(line, edge) {
                        Some(LineIntersection::SinglePoint { intersection: c, is_proper: true }) => exact.push([c.x, c.y]),
                        // Improper intersections and collinear overlaps meet at an existing
                        // endpoint of `line` or `edge`, already added verbatim above; avoid
                        // introducing a 1-ULP-shifted copy beside an exact input vertex.
                        Some(LineIntersection::SinglePoint { .. } | LineIntersection::Collinear { .. }) | None => {}
                    }
                }
            }
        }
        let restored = restore_polygon_vertices(result, exact)?;
        untouched.extend(restored.0);
        Ok(geo::MultiPolygon(untouched))
    }

    fn polygon_contacts(&self, shape: &geo::MultiPolygon<f64>, area: &geo::MultiPolygon<f64>, out: &mut Vec<Geometry>) {
        let result_index = Mask::new(area.clone());
        let mut contacts = Vec::new();
        for ring in shape.iter().flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors())) {
            for line in ring.lines() {
                for edge in self.edges_at(line) {
                    if let Some(hit) = line_intersection(line, edge) {
                        match hit {
                            LineIntersection::SinglePoint { intersection: c, .. } => {
                                if !result_index.covers(c) {
                                    contacts.push(Geometry::Point(Coord::xy(c.x, c.y)));
                                }
                            }
                            LineIntersection::Collinear { intersection: l } => {
                                if !result_index.covers(geo::coord! {x:l.start.x * 0.5 + l.end.x * 0.5,y:l.start.y * 0.5 + l.end.y * 0.5}) {
                                    contacts.push(Geometry::LineString(vec![Coord::xy(l.start.x, l.start.y), Coord::xy(l.end.x, l.end.y)]));
                                }
                            }
                        }
                    }
                }
            }
        }
        let all_lines: Vec<_> = contacts.iter().filter_map(|g| if let Geometry::LineString(l) = g { Some(l) } else { None }).collect();
        let mut points = Vec::new();
        for g in &contacts {
            if let Geometry::Point(c) = g
                && !all_lines.iter().flat_map(|l| l.windows(2)).any(|p| geo::Line::new(xy(&p[0]), xy(&p[1])).intersects(&point(c)))
                && !points.iter().any(|p| same(p, c))
            {
                points.push(c.clone());
            }
        }
        out.extend(points.into_iter().map(Geometry::Point));
        out.extend(contacts.into_iter().filter(|g| matches!(g, Geometry::LineString(_))));
    }
}

pub(super) fn union_regions(shapes: &[geo::MultiPolygon<f64>]) -> Result<geo::MultiPolygon<f64>> {
    let all = Mask::new(geo::MultiPolygon(shapes.iter().flat_map(|s| s.0.iter().cloned()).collect()));
    let mut exact: Vec<_> = all.area.coords_iter().map(|c| [c.x, c.y]).collect();
    for (i, line) in all.edges.iter().copied().enumerate() {
        for candidate in all.index.locate_in_envelope_intersecting(envelope(line)) {
            if candidate.data <= i {
                continue;
            }
            match line_intersection(line, all.edges[candidate.data]) {
                Some(LineIntersection::SinglePoint { intersection: c, .. }) => exact.push([c.x, c.y]),
                Some(LineIntersection::Collinear { intersection: l }) => {
                    exact.push([l.start.x, l.start.y]);
                    exact.push([l.end.x, l.end.y]);
                }
                None => {}
            }
        }
    }
    restore_polygon_vertices(union(shapes.iter()), exact)
}

fn restore_polygon_vertices(mut result: geo::MultiPolygon<f64>, exact: Vec<[f64; 2]>) -> Result<geo::MultiPolygon<f64>> {
    if result.0.is_empty() {
        return Ok(result);
    }
    if exact.is_empty() {
        return Err(Error::InvalidData("cannot reconstruct polygon clip vertices".into()));
    }
    let vertices = RTree::bulk_load(exact);
    let restore = |mut ring: geo::LineString<f64>| {
        for c in &mut ring.0 {
            let p = vertices.nearest_neighbor([c.x, c.y]).expect("nonempty vertex index");
            c.x = p[0];
            c.y = p[1];
        }
        ring.0.dedup();
        // The polygon engine drops vertices collinear with their neighbours. GEOS keeps every
        // input vertex and edge intersection on the result's boundary, so they are put back.
        let mut kept = Vec::with_capacity(ring.0.len());
        for pair in ring.0.windows(2) {
            let line = geo::Line::new(pair[0], pair[1]);
            kept.push(line.start);
            let mut on: Vec<_> = vertices
                .locate_in_envelope_intersecting(envelope(line))
                .map(|p| geo::coord! {x:p[0],y:p[1]})
                .filter(|&p| p != line.start && p != line.end && RobustKernel::orient2d(line.start, line.end, p) == Orientation::Collinear)
                .collect();
            on.sort_by(|p, q| fraction(line, *p).total_cmp(&fraction(line, *q)));
            on.dedup();
            kept.extend(on);
        }
        kept.extend(ring.0.last().copied());
        ring.0 = kept;
        if ring.0.len() < 4 || geo::Polygon::new(ring.clone(), vec![]).unsigned_area() == 0.0 {
            return Err(Error::InvalidData("polygon clip ring collapsed during floating-precision reconstruction".into()));
        }
        Ok(ring)
    };
    result.0 = result
        .0
        .into_iter()
        .map(|p| {
            let (outer, holes) = p.into_inner();
            Ok(geo::Polygon::new(restore(outer)?, holes.into_iter().map(restore).collect::<Result<Vec<_>>>()?))
        })
        .collect::<Result<Vec<_>>>()?;
    require_valid(&from_polygons(result.clone()), 0)
        .map_err(|e| Error::InvalidData(format!("polygon clip topology could not be reconstructed at floating precision: {e}")))?;
    Ok(result)
}

fn fit_type(parts: Vec<Geometry>, ty: Option<GeometryType>) -> Vec<Geometry> {
    use GeometryType as T;
    if parts.is_empty() {
        return vec![];
    }
    // Clipped curves are straight segments.
    let ty = ty.map(GeometryType::to_linear);
    match ty {
        Some(T::Point | T::LineString | T::Polygon) => parts.into_iter().filter(|g| Some(g.geom_type()) == ty).collect(),
        Some(T::MultiPoint) => {
            let cs = parts.into_iter().filter_map(|g| if let Geometry::Point(c) = g { Some(c) } else { None }).collect::<Vec<_>>();
            if cs.is_empty() { vec![] } else { vec![Geometry::MultiPoint(cs)] }
        }
        Some(T::MultiLineString) => {
            let ls = parts.into_iter().filter_map(|g| if let Geometry::LineString(l) = g { Some(l) } else { None }).collect::<Vec<_>>();
            if ls.is_empty() { vec![] } else { vec![Geometry::MultiLineString(ls)] }
        }
        Some(T::MultiPolygon) => {
            let ps = parts
                .into_iter()
                .filter_map(|g| if let Geometry::Polygon { exterior, interiors } = g { Some((exterior, interiors)) } else { None })
                .collect::<Vec<_>>();
            if ps.is_empty() { vec![] } else { vec![Geometry::MultiPolygon(ps)] }
        }
        Some(T::GeometryCollection) => vec![Geometry::GeometryCollection(parts)],
        Some(T::CircularString | T::CompoundCurve | T::CurvePolygon | T::MultiCurve | T::MultiSurface) => unreachable!("linearized above"),
        None => {
            let ty = parts[0].geom_type();
            if parts.iter().all(|g| g.geom_type() == ty) {
                if parts.len() == 1 {
                    parts
                } else {
                    let multi = match ty {
                        T::Point => T::MultiPoint,
                        T::LineString => T::MultiLineString,
                        T::Polygon => T::MultiPolygon,
                        _ => T::GeometryCollection,
                    };
                    fit_type(parts, Some(multi))
                }
            } else {
                vec![Geometry::GeometryCollection(parts)]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FieldDef, FieldType, FieldValue};
    use geo::polygon;
    fn geometry(wkt: &str) -> Geometry {
        let bytes = format!("WKT\n\"{wkt}\"\n").into_bytes();
        crate::memory::open_vector_bytes(bytes, "g.csv", &Default::default()).unwrap().layers[0].features[0].geometry.clone().unwrap()
    }
    fn layer(wkt: &str, ty: Option<GeometryType>) -> Layer {
        let mut layer = Layer::new("source");
        layer.geom_type = ty;
        layer.schema.add_field(FieldDef::new("id", FieldType::Integer));
        layer.features.push(Feature { fid: 77, geometry: Some(geometry(wkt)), attributes: vec![FieldValue::Integer(5)] });
        layer
    }
    fn bbox() -> ClipRegion {
        ClipRegion::bbox([0., 0., 2., 2.], None).unwrap()
    }
    /// The input's read is limited to the region's bounds only where they are in the input's CRS and the
    /// region is not empty.
    #[test]
    fn input_filter_is_the_bounds_of_a_region_in_the_inputs_crs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.fgb");
        std::fs::write(&file, b"").unwrap();
        let local = file.to_str().unwrap();
        assert_eq!(bbox().input_filter(local), Some((0., 0., 2., 2.)));
        let triangle = ClipRegion::parse("POLYGON ((0 0,4 0,1 3,0 0))", None).unwrap();
        assert_eq!(triangle.input_filter(local), Some((0., 0., 4., 3.)));
        let own_crs = ClipRegion::bbox([0., 0., 2., 2.], Some(SpatialRef::parse("EPSG:3857").unwrap())).unwrap();
        assert_eq!(own_crs.input_filter(local), None);
        assert_eq!(ClipRegion { geometry: Geometry::MultiPolygon(vec![]), crs: None, dropped_extent: None }.input_filter(local), None);
        // A service applies a box by its own rules, and a remote file is read whole: no filter.
        for path in
            ["WFS:http://127.0.0.1/ows?typename=a", "OAPIF:http://127.0.0.1/collections/a", "https://127.0.0.1/a.fgb", "s3://b/a.fgb"]
        {
            assert_eq!(bbox().input_filter(path), None, "{path}");
        }
        assert_eq!(bbox().input_filter(dir.path().join("missing.fgb").to_str().unwrap()), None);
        // Tile archives select overlapping tiles only and find their layers in them; other files
        // are read whole: no filter. The three formats with a filtered read take it.
        for (name, filtered) in [("a.mbtiles", false), ("a.pmtiles", false), ("a.geojson", false), ("a.gpkg", true), ("a.parquet", true)] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"").unwrap();
            assert_eq!(bbox().input_filter(path.to_str().unwrap()).is_some(), filtered, "{name}");
        }
    }
    /// A layer declared with any type keeps its clipped features. Curves become straight segments, and
    /// the declared type the straight one, which a GeoPackage can keep.
    #[test]
    fn layers_of_every_type_keep_their_clipped_features() {
        use GeometryType as T;
        let arc = "CIRCULARSTRING (-1 1,1 1.5,3 1)";
        let line = "COMPOUNDCURVE ((-1 0.5,1 0.5),CIRCULARSTRING (1 0.5,2 1,3 0.5))";
        let area = "CURVEPOLYGON (COMPOUNDCURVE ((-1 0.5,1 0.5),CIRCULARSTRING (1 0.5,1.5 1,1 1.5),(1 1.5,-1 1.5,-1 0.5)))";
        for (wkt, declared, clipped) in [
            ("POINT (1 1)", T::Point, T::Point),
            ("LINESTRING (-1 1,3 1)", T::LineString, T::LineString),
            ("POLYGON ((-1 0.5,1 0.5,1 1.5,-1 1.5,-1 0.5))", T::Polygon, T::Polygon),
            (arc, T::CircularString, T::LineString),
            (line, T::CompoundCurve, T::LineString),
            (area, T::CurvePolygon, T::Polygon),
            (&format!("MULTICURVE ({arc})"), T::MultiCurve, T::MultiLineString),
            (&format!("MULTISURFACE ({area})"), T::MultiSurface, T::MultiPolygon),
        ] {
            let untyped = clip(&layer(wkt, None), &bbox()).unwrap();
            assert_eq!(untyped.features.len(), 1, "{wkt}");
            let out = clip(&layer(wkt, Some(declared)), &bbox()).unwrap();
            assert_eq!(out.geom_type, Some(clipped), "{wkt}");
            assert_eq!(out.features.len(), 1, "{wkt}");
            assert_eq!(out.features[0].geometry.as_ref().unwrap().geom_type(), clipped, "{wkt}");
            assert_eq!(out.features[0].attributes, [FieldValue::Integer(5)], "{wkt}");
            for preserve_declared_geometry_type in [false, true].into_iter().filter(|_| cfg!(feature = "sqlite")) {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("out.gpkg").to_str().unwrap().to_string();
                let options = crate::VectorWriteOptions { preserve_declared_geometry_type, ..Default::default() };
                crate::write_vector(std::slice::from_ref(&out), &path, &options).unwrap();
                let back = crate::open_vector(&path, &Default::default()).unwrap().layers.remove(0);
                assert_eq!((back.geom_type, back.features.len()), (Some(clipped), 1), "{wkt}");
                assert_eq!(back.features[0].geometry.as_ref().unwrap().geom_type(), clipped, "{wkt}");
            }
        }
    }
    /// A polygon inside the region keeps all its vertices, and a clipped one those collinear with
    /// their neighbours on the result's boundary, as `gdal vector clip` (GDAL 3.13.3, GEOS) keeps
    /// them; rings may start elsewhere and turn the other way.
    #[test]
    fn clipped_polygons_keep_collinear_vertices() {
        for (wkt, gdal) in [
            ("POLYGON ((0.5 0.5,1 0.5,1.5 0.5,1.5 1.5,0.5 1.5,0.5 0.5))", "POLYGON ((0.5 1.5,1.5 1.5,1.5 0.5,1.0 0.5,0.5 0.5,0.5 1.5))"),
            (
                "POLYGON ((1.5 1.5,0.5 1.5,0.5 0.5,1 0.5,1.5 0.5,1.5 1.5),(0.8 0.8,1.2 0.8,1.2 1.2,1 1.2,0.8 1.2,0.8 0.8))",
                "POLYGON ((1.5 0.5,1.0 0.5,0.5 0.5,0.5 1.5,1.5 1.5,1.5 0.5),(1.2 0.8,1.2 1.2,1.0 1.2,0.8 1.2,0.8 0.8,1.2 0.8))",
            ),
            // Nearly collinear: the polygon engine's grid would merge it.
            (
                "POLYGON ((0.5 0.5,1 0.50000000000000011,1.5 0.5,1.5 1.5,0.5 1.5,0.5 0.5))",
                "POLYGON ((0.5 1.5,1.5 1.5,1.5 0.5,1.0 0.50000000000000011,0.5 0.5,0.5 1.5))",
            ),
            (
                "POLYGON ((1.5 1.5,0.5 1.5,0.5 0.5,1 0.5,2.5 0.5,1.5 1.5))",
                "POLYGON ((1.0 0.5,0.5 0.5,0.5 1.5,1.5 1.5,2 1,2.0 0.5,1.0 0.5))",
            ),
        ] {
            let out = clip(&layer(wkt, Some(GeometryType::Polygon)), &bbox()).unwrap();
            let rings = |g: &Geometry| -> Vec<Vec<[u64; 2]>> {
                let Geometry::Polygon { exterior, interiors } = g else { panic!("{g:?}") };
                std::iter::once(exterior)
                    .chain(interiors)
                    .map(|r| {
                        let mut cs: Vec<_> = r.coords().iter().map(|c| [c.x.to_bits(), c.y.to_bits()]).collect();
                        cs.sort();
                        cs.dedup();
                        cs
                    })
                    .collect()
            };
            assert_eq!(out.features.len(), 1, "{wkt}");
            assert_eq!(rings(out.features[0].geometry.as_ref().unwrap()), rings(&geometry(gdal)), "{wkt}");
        }
    }
    #[test]
    fn collapsed_restored_exteriors_and_holes_are_errors() {
        let square = geo::polygon![(x:0.,y:0.),(x:2.,y:0.),(x:2.,y:2.),(x:0.,y:2.),(x:0.,y:0.)];
        assert!(restore_polygon_vertices(geo::MultiPolygon(vec![square.clone()]), vec![[0., 0.]]).is_err());
        let hole = geo::LineString::from(vec![(0.5, 0.5), (0.6, 0.5), (0.6, 0.6), (0.5, 0.6), (0.5, 0.5)]);
        let p = geo::Polygon::new(square.exterior().clone(), vec![hole]);
        assert!(restore_polygon_vertices(geo::MultiPolygon(vec![p]), vec![[0., 0.], [2., 0.], [2., 2.], [0., 2.]]).is_err());
    }
    #[test]
    fn later_line_contacts_do_not_duplicate_retained_segments() {
        for (input, expected) in [
            ("MULTILINESTRING ((-1 0,3 0),(-1 1,1 -1))", "LINESTRING (0 0,2 0)"),
            ("MULTILINESTRING ((-1 -1,0 0),(-1 0,1 0))", "LINESTRING (0 0,1 0)"),
        ] {
            let out = clip(&layer(input, None), &bbox()).unwrap();
            assert_eq!(out.features[0].geometry, Some(geometry(expected)), "{input}");
        }
    }
    #[test]
    fn points_include_outer_and_hole_boundaries_but_not_hole_interiors() {
        let region = ClipRegion::parse("POLYGON ((0 0,4 0,4 4,0 4,0 0),(1 1,1 3,3 3,3 1,1 1))", None).unwrap();
        let input = layer("MULTIPOINT ((0 0),(1 2),(2 2),(4 4),(5 5))", Some(GeometryType::MultiPoint));
        let out = clip(&input, &region).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry.as_ref().unwrap().all_coords().len(), 3);
        assert_eq!(out.features[0].attributes, input.features[0].attributes);
        assert_eq!(out.schema.fields()[0].name, input.schema.fields()[0].name);
        assert_eq!(out.name, input.name);
    }
    #[test]
    fn lines_split_at_holes_and_honor_single_or_multi_layer_types() {
        let region = ClipRegion::parse("POLYGON ((0 0,4 0,4 4,0 4,0 0),(1 1,1 3,3 3,3 1,1 1))", None).unwrap();
        let mut input = layer("LINESTRING (-1 2,5 2)", Some(GeometryType::LineString));
        let out = clip(&input, &region).unwrap();
        assert_eq!(out.features.len(), 2);
        assert_eq!(out.features[0].geometry, Some(geometry("LINESTRING (0 2,1 2)")));
        assert_eq!(out.features[1].geometry, Some(geometry("LINESTRING (3 2,4 2)")));
        assert_eq!(out.features.iter().map(|f| f.fid).collect::<Vec<_>>(), vec![1, 2]);
        input.geom_type = Some(GeometryType::MultiLineString);
        let out = clip(&input, &region).unwrap();
        assert_eq!(out.features.len(), 1);
        assert!(matches!(out.features[0].geometry,Some(Geometry::MultiLineString(ref ls)) if ls.len()==2));
    }
    #[test]
    fn line_boundary_overlap_and_isolated_tangent_contacts() {
        let mut input = layer("LINESTRING (-1 0,3 0)", Some(GeometryType::LineString));
        let out = clip(&input, &bbox()).unwrap();
        assert_eq!(out.features[0].geometry, Some(geometry("LINESTRING (0 0,2 0)")));
        input.features[0].geometry = Some(geometry("LINESTRING (-1 1,1 -1)"));
        assert!(clip(&input, &bbox()).unwrap().features.is_empty());
        input.geom_type = None;
        assert_eq!(clip(&input, &bbox()).unwrap().features[0].geometry, Some(geometry("POINT (0 0)")));
    }
    #[test]
    fn line_cuts_interpolate_z_and_m_without_changing_retained_points() {
        let mut input = layer("LINESTRING (-1 1,3 1)", Some(GeometryType::LineString));
        input.features[0].geometry = Some(Geometry::LineString(vec![
            Coord { x: -1., y: 1., z: Some(0.), m: Some(100.) },
            Coord { x: 3., y: 1., z: Some(40.), m: Some(140.) },
        ]));
        let out = clip(&input, &bbox()).unwrap();
        let cs = out.features[0].geometry.as_ref().unwrap().all_coords();
        assert_eq!((cs[0].z, cs[0].m, cs[1].z, cs[1].m), (Some(10.), Some(110.), Some(30.), Some(130.)));
    }
    #[test]
    fn polygon_contacts_are_retained_only_for_unspecified_or_collection_layers() {
        let mut input = layer("POLYGON ((2 0,3 0,3 2,2 2,2 0))", Some(GeometryType::Polygon));
        assert!(clip(&input, &bbox()).unwrap().features.is_empty());
        input.geom_type = None;
        let out = clip(&input, &bbox()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert!(matches!(out.features[0].geometry, Some(Geometry::LineString(_))));
        input.features[0].geometry = Some(geometry("POLYGON ((2 2,3 2,3 3,2 3,2 2))"));
        assert_eq!(clip(&input, &bbox()).unwrap().features[0].geometry, Some(geometry("POINT (2 2)")));
    }
    #[test]
    fn polygon_intersection_area_and_mixed_collection() {
        use geo::Area;
        let input = layer("GEOMETRYCOLLECTION (POLYGON ((1 1,3 1,3 3,1 3,1 1)),LINESTRING (-1 0,3 0),POINT (0 2),POINT (5 5))", None);
        let out = clip(&input, &bbox()).unwrap();
        let g = out.features[0].geometry.as_ref().unwrap();
        assert!((super::super::topology::to_geo(g).unsigned_area() - 1.0).abs() < 1e-12);
        assert!(matches!(g,Geometry::GeometryCollection(gs) if gs.len()==3));
    }
    #[test]
    fn template_overlaps_are_unioned_and_empty_templates_are_errors() {
        let mut template = layer("POLYGON ((0 0,2 0,2 2,0 2,0 0))", Some(GeometryType::Polygon));
        template.features.push(Feature { fid: 2, geometry: Some(geometry("POLYGON ((1 0,3 0,3 2,1 2,1 0))")), attributes: vec![] });
        let input = layer("LINESTRING (-1 1,4 1)", None);
        let out = clip(&input, &ClipRegion::from_layer(&template).unwrap()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, Some(geometry("LINESTRING (0 1,3 1)")));
        template.features.clear();
        // GDAL 3.13.3: "No clipping geometry found".
        assert!(matches!(ClipRegion::from_layer(&template), Err(Error::InvalidArgument(_))));
        // An empty polygon clips nothing, so a template of only empty polygons is the same error.
        template.features.push(Feature { fid: 3, geometry: Some(Geometry::MultiPolygon(vec![])), attributes: vec![] });
        assert!(ClipRegion::from_layer(&template).unwrap_err().to_string().contains("no clipping geometry found"));
    }

    #[test]
    fn a_template_collection_of_overlapping_polygons_is_unioned() {
        let template = layer("GEOMETRYCOLLECTION (POLYGON ((0 0,2 0,2 2,0 2,0 0)),POLYGON ((1 0,3 0,3 2,1 2,1 0)))", None);
        let out = clip(&layer("LINESTRING (-1 1,4 1)", None), &ClipRegion::from_layer(&template).unwrap()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, Some(geometry("LINESTRING (0 1,3 1)")));
    }
    #[test]
    fn bbox_and_geometry_validation_and_known_unknown_crs_mismatches() {
        for bounds in [[0., 0., 0., 1.], [1., 0., 0., 1.], [0., 0., 1., f64::NAN]] {
            assert!(ClipRegion::bbox(bounds, None).is_err());
        }
        assert!(ClipRegion::parse("POINT (1 1)", None).is_err());
        assert!(ClipRegion::parse("POLYGON ((0 0,2 2,0 2,2 0,0 0))", None).is_err());
        let input = layer("POINT (1 1)", None);
        let region = ClipRegion::bbox([0., 0., 2., 2.], Some(SpatialRef::from_epsg(4326).unwrap())).unwrap();
        assert!(clip(&input, &region).unwrap_err().to_string().contains("known and unknown"));
    }
    #[test]
    fn indexed_point_predicate_matches_independent_geometry_predicate() {
        let region =
            ClipRegion::parse("MULTIPOLYGON (((0 0,4 0,4 4,0 4,0 0),(1 1,1 3,3 3,3 1,1 1)),((5 0,6 0,6 4,5 4,5 0)))", None).unwrap();
        let mask = Mask::new(polygons(&region.geometry, 0).unwrap());
        for x in -4..=28 {
            for y in -4..=20 {
                let p = geo::coord! {x:x as f64/4.,y:y as f64/4.};
                assert_eq!(mask.covers(p), mask.area.intersects(&geo::Point(p)), "{p:?}");
            }
        }
    }

    /// Each part of a clipped line, as its XY vertices, within 1e-9 of the expected ones.
    fn assert_parts(out: &Layer, expected: &[&str], what: &str) {
        let parts: Vec<Vec<(f64, f64)>> =
            out.features.iter().map(|f| f.geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y)).collect()).collect();
        let want: Vec<Vec<(f64, f64)>> = expected.iter().map(|w| geometry(w).all_coords().iter().map(|c| (c.x, c.y)).collect()).collect();
        assert_eq!(parts.len(), want.len(), "{what}: {parts:?}");
        for (p, w) in parts.iter().zip(&want) {
            assert!(
                p.len() == w.len() && p.iter().zip(w).all(|(p, w)| (p.0 - w.0).abs() < 1e-9 && (p.1 - w.1).abs() < 1e-9),
                "{what}: {parts:?}"
            );
        }
    }
    /// A line that meets itself is cut there, as `gdal vector clip` (GDAL 3.13.3, GEOS 3.14) cuts it:
    /// one line per loop and tail, in the order along the source, whether it lies inside the region
    /// or crosses its edge, and a line meeting only its own ends stays whole. A line is cut likewise
    /// where a vertex touches the region's edge.
    #[test]
    fn lines_are_cut_where_they_meet_themselves() {
        for (input, expected) in [
            (
                "LINESTRING (0.25 0.25,1.75 1.75,1.75 0.25,0.25 1.75)",
                &["LINESTRING (0.25 0.25,1 1)", "LINESTRING (1 1,1.75 1.75,1.75 0.25,1 1)", "LINESTRING (1 1,0.25 1.75)"][..],
            ),
            (
                "LINESTRING (0.25 0.25,3 3,3 0.25,0.25 1.75)",
                &[
                    "LINESTRING (0.25 0.25,1.22058823529412 1.22058823529412)",
                    "LINESTRING (1.22058823529412 1.22058823529412,2 2)",
                    "LINESTRING (2 0.795454545454545,1.22058823529412 1.22058823529412)",
                    "LINESTRING (1.22058823529412 1.22058823529412,0.25 1.75)",
                ],
            ),
            // A vertex on the line's earlier crossing point is the same node.
            (
                "LINESTRING (0.25 0.25,1.75 1.75,1.75 0.25,1 1,0.25 1.75)",
                &["LINESTRING (0.25 0.25,1 1)", "LINESTRING (1 1,1.75 1.75,1.75 0.25,1 1)", "LINESTRING (1 1,0.25 1.75)"],
            ),
            // A vertex on another segment of the line (a T) is a node.
            (
                "LINESTRING (0.25 0.25,1.25 0.25,1.25 1.25,0.75 0.25,0.75 0.75)",
                &[
                    "LINESTRING (0.25 0.25,0.75 0.25)",
                    "LINESTRING (0.75 0.25,1.25 0.25,1.25 1.25,0.75 0.25)",
                    "LINESTRING (0.75 0.25,0.75 0.75)",
                ],
            ),
            // A closed line without a crossing, and one starting on a loop it closes, are kept whole or cut at the crossing only.
            (
                "LINESTRING (0.25 0.25,1.75 0.25,1.75 1.75,0.25 1.75,0.25 0.25)",
                &["LINESTRING (0.25 0.25,1.75 0.25,1.75 1.75,0.25 1.75,0.25 0.25)"],
            ),
            (
                "LINESTRING (0.25 0.25,1.75 1.75,1.75 0.25,0.25 1.75,0.25 0.25)",
                &["LINESTRING (0.25 0.25,1 1)", "LINESTRING (1 1,1.75 1.75,1.75 0.25,1 1)", "LINESTRING (1 1,0.25 1.75,0.25 0.25)"],
            ),
            // Lines retracing one another leave each piece once.
            ("LINESTRING (0.25 0.25,1.25 0.25,0.75 0.25)", &["LINESTRING (0.25 0.25,0.75 0.25)", "LINESTRING (0.75 0.25,1.25 0.25)"]),
            // The lines of a multi-line are cut where they cross one another.
            (
                "MULTILINESTRING ((0.25 0.25,1.75 1.75),(0.25 1.75,1.75 0.25))",
                &["LINESTRING (0.25 0.25,1 1)", "LINESTRING (1 1,1.75 1.75)", "LINESTRING (0.25 1.75,1 1)", "LINESTRING (1 1,1.75 0.25)"],
            ),
            // A line turning back from a vertex on the region's edge is cut there.
            ("LINESTRING (0.5 0.5,2 1,0.75 1.5)", &["LINESTRING (0.5 0.5,2 1)", "LINESTRING (2 1,0.75 1.5)"]),
            // A line wholly inside the region, with no self-meeting, stays whole.
            ("LINESTRING (0.25 0.25,1.75 0.25,1.75 1.75,0.25 1.75)", &["LINESTRING (0.25 0.25,1.75 0.25,1.75 1.75,0.25 1.75)"]),
        ] {
            for ty in [Some(GeometryType::LineString), None] {
                let out = clip(&layer(input, ty), &bbox()).unwrap();
                if ty.is_some() {
                    assert_parts(&out, expected, input);
                    assert!(out.features.iter().all(|f| f.fid > 0 && f.attributes == vec![FieldValue::Integer(5)]), "{input}");
                } else {
                    let total: usize = out.features.iter().map(|f| f.geometry.as_ref().unwrap().all_coords().len()).sum();
                    assert_eq!(total, expected.iter().map(|w| geometry(w).all_coords().len()).sum::<usize>(), "{input}");
                }
            }
        }
    }
    /// A crossing takes the mean Z and M of the two segments that cross, as GEOS does.
    #[test]
    fn a_crossing_takes_the_mean_z_and_m() {
        let mut input = layer("LINESTRING (0.25 0.25,1.75 1.75,1.75 0.25,0.25 1.75)", Some(GeometryType::LineString));
        input.features[0].geometry = Some(Geometry::LineString(vec![
            Coord { x: 0.25, y: 0.25, z: Some(1.), m: Some(10.) },
            Coord { x: 1.75, y: 1.75, z: Some(2.), m: Some(20.) },
            Coord { x: 1.75, y: 0.25, z: Some(3.), m: Some(30.) },
            Coord { x: 0.25, y: 1.75, z: Some(4.), m: Some(40.) },
        ]));
        let out = clip(&input, &bbox()).unwrap();
        let ends: Vec<_> = out
            .features
            .iter()
            .map(|f| f.geometry.as_ref().unwrap().all_coords())
            .map(|c| (c[0].z, c[0].m, c.last().unwrap().z, c.last().unwrap().m))
            .collect();
        assert_eq!(
            ends,
            vec![
                (Some(1.), Some(10.), Some(2.5), Some(25.)),
                (Some(2.5), Some(25.), Some(2.5), Some(25.)),
                (Some(2.5), Some(25.), Some(4.), Some(40.))
            ]
        );
    }
    /// A long line (the segments are indexed) is cut at its one crossing, and the pieces are as long as the line.
    #[test]
    fn long_lines_are_cut_where_they_meet_themselves() {
        let mut coords: Vec<_> = (0..=40).map(|i| Coord::xy(0.1 + 0.04 * i as f64, 0.5 + (i % 2) as f64 * 0.01)).collect();
        coords.extend([Coord::xy(1.7, 1.0), Coord::xy(1.0, 1.0), Coord::xy(1.0, 0.2)]);
        let length = |cs: &[Coord]| cs.windows(2).map(|p| (p[1].x - p[0].x).hypot(p[1].y - p[0].y)).sum::<f64>();
        let mut input = layer("LINESTRING (0 0,1 1)", Some(GeometryType::LineString));
        input.features[0].geometry = Some(Geometry::LineString(coords.clone()));
        let out = clip(&input, &bbox()).unwrap();
        let parts: Vec<_> =
            out.features.iter().map(|f| f.geometry.as_ref().unwrap().all_coords().into_iter().cloned().collect::<Vec<_>>()).collect();
        assert_eq!(parts.len(), 3);
        assert!((parts.iter().map(|p| length(p)).sum::<f64>() - length(&coords)).abs() < 1e-9);
        assert_eq!(parts[0].last().unwrap().x, 1.0);
        assert_eq!((parts[1][0].x, parts[1][0].y), (1.0, parts[0].last().unwrap().y));
        assert_eq!(parts[1].first().map(|c| (c.x, c.y)), parts[1].last().map(|c| (c.x, c.y)));
    }

    /// A vertex on another segment of the line gives its own Z/M to the meeting, on both sides, and the
    /// first of two vertices at one point gives it, as GEOS does; elsewhere a crossing takes the mean.
    #[test]
    fn a_vertex_on_another_segment_keeps_its_z_and_m() {
        let zm = |xyzm: &[[f64; 4]]| {
            let mut input = layer("LINESTRING (0 0,1 1)", Some(GeometryType::LineString));
            input.features[0].geometry =
                Some(Geometry::LineString(xyzm.iter().map(|c| Coord { x: c[0], y: c[1], z: Some(c[2]), m: Some(c[3]) }).collect()));
            let out = clip(&input, &bbox()).unwrap();
            out.features
                .iter()
                .map(|f| f.geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y, c.z.unwrap(), c.m.unwrap())).collect())
                .collect::<Vec<Vec<_>>>()
        };
        // GDAL 3.13.3 (GEOS 3.14.1): a T, the vertex (0.75 0.25 9) on the first segment.
        let t = zm(&[[0.25, 0.25, 1., 10.], [1.25, 0.25, 1., 10.], [1.25, 1.25, 1., 10.], [0.75, 0.25, 9., 90.], [0.75, 0.75, 1., 10.]]);
        assert_eq!(
            t,
            vec![
                vec![(0.25, 0.25, 1., 10.), (0.75, 0.25, 9., 90.)],
                vec![(0.75, 0.25, 9., 90.), (1.25, 0.25, 1., 10.), (1.25, 1.25, 1., 10.), (0.75, 0.25, 9., 90.)],
                vec![(0.75, 0.25, 9., 90.), (0.75, 0.75, 1., 10.)],
            ]
        );
        // The same point a vertex twice, with 5 and then 7 (the way back along the second piece is the same piece).
        let v = zm(&[[0.2, 0.2, 1., 10.], [1., 1., 5., 50.], [1.8, 0.2, 2., 20.], [1., 1., 7., 70.], [0.2, 1.8, 3., 30.]]);
        assert_eq!(
            v,
            vec![
                vec![(0.2, 0.2, 1., 10.), (1., 1., 5., 50.)],
                vec![(1., 1., 5., 50.), (1.8, 0.2, 2., 20.)],
                vec![(1., 1., 5., 50.), (0.2, 1.8, 3., 30.)],
            ]
        );
    }
    /// Many features clipped in chunks on the pool, whatever its size, come out as a pass over the
    /// features gives them: the same parts, attributes and sequential ids, and the first error.
    #[test]
    fn chunked_clipping_keeps_the_order_and_ids() {
        let wkts = [
            "LINESTRING (0.25 0.25,1.75 1.75,1.75 0.25,0.25 1.75)",
            "LINESTRING (-1 1,3 1)",
            "LINESTRING (5 5,6 6)",
            "LINESTRING (0.5 0.5,1.5 0.5)",
        ];
        let mut input = layer(wkts[0], Some(GeometryType::LineString));
        input.features = (0..2000u64)
            .map(|i| Feature { fid: i, geometry: Some(geometry(wkts[i as usize % 4])), attributes: vec![FieldValue::Integer(i as i64)] })
            .collect();
        let mask = region_mask(&input, &bbox()).unwrap();
        let sequential = clip_features_on(&input.features, input.geom_type, &mask, false).unwrap();
        let chunked = clip_features_on(&input.features, input.geom_type, &mask, true).unwrap();
        assert_eq!(sequential.len(), 2000 / 4 * 5);
        let flat = |fs: &[Feature]| fs.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        assert_eq!(flat(&sequential), flat(&chunked));
        // Each part keeps the id of its feature.
        assert!(chunked.iter().all(|f| f.attributes == [FieldValue::Integer(f.fid as i64)]));
        // Each feature on its own gives the same parts, ids from 1 in order.
        let whole = clip(&input, &bbox()).unwrap();
        let mut single = crate::ops::geometry::header(&input, input.geom_type);
        single.schema = input.schema.clone();
        let mut parts = Vec::new();
        for f in &input.features {
            single.features = vec![f.clone()];
            parts.extend(clip(&single, &bbox()).unwrap().features.into_iter().map(|o| (o.geometry, o.attributes)));
        }
        assert_eq!(whole.features.len(), parts.len());
        for (k, (f, (g, a))) in whole.features.iter().zip(parts).enumerate() {
            assert_eq!((f.fid, &f.geometry, &f.attributes), (k as u64 + 1, &g, &a));
        }
        // The first error in feature order, not the first to fail.
        input.features[1500].geometry = Some(geometry("LINESTRING (0 0,1 1)"));
        if let Some(Geometry::LineString(cs)) = &mut input.features[1500].geometry {
            cs[1] = cs[0].clone();
        }
        input.features[300].geometry = input.features[1500].geometry.clone();
        input.features[1500].fid = 1500;
        input.features[300].fid = 300;
        let seq = clip_features_on(&input.features, input.geom_type, &mask, false).unwrap_err().to_string();
        assert!(seq.contains("300"), "{seq}");
        assert_eq!(clip_features_on(&input.features, input.geom_type, &mask, true).unwrap_err().to_string(), seq);
    }

    /// A meeting on the region's edge keeps its mean Z/M, not the edge cut's (GDAL 3.13.3, GEOS 3.14.1).
    #[test]
    fn a_crossing_on_the_region_edge_keeps_its_mean_z_and_m() {
        let line = |a: [f64; 2], b: [f64; 2], z: f64, m: f64| {
            vec![Coord { x: a[0], y: a[1], z: Some(z), m: Some(m) }, Coord { x: b[0], y: b[1], z: Some(z), m: Some(m) }]
        };
        let mut input = layer("LINESTRING (0 0,1 1)", Some(GeometryType::LineString));
        input.features[0].geometry =
            Some(Geometry::MultiLineString(vec![line([-1., 0.5], [1., 1.5], 0., 1.), line([-1., 1.5], [1., 0.5], 10., 3.)]));
        let out = clip(&input, &bbox()).unwrap();
        let parts: Vec<Vec<(f64, f64, f64, f64)>> = out
            .features
            .iter()
            .map(|f| f.geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y, c.z.unwrap(), c.m.unwrap())).collect())
            .collect();
        assert_eq!(parts, vec![vec![(0., 1., 5., 2.), (1., 1.5, 0., 1.)], vec![(0., 1., 5., 2.), (1., 0.5, 10., 3.)]]);
    }

    /// On a very long segment, a self-meeting outside the mask whose fraction is within 1e-12 of
    /// the boundary crossings must not collapse those distinct boundary cuts into the meeting.
    #[test]
    fn long_segment_boundary_cuts_do_not_snap_to_distant_meeting() {
        let input = layer("MULTILINESTRING ((-10000000000000 1,10000000000000 1),(3 0.5,3 1.5))", Some(GeometryType::MultiLineString));
        let out = clip(&input, &bbox()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, Some(geometry("MULTILINESTRING ((0 1,2 1))")));
    }
    /// A very long segment keeps its edge crossings apart from a meeting, whether the meeting is far from them
    /// or between them (GDAL 3.13.3).
    #[test]
    fn a_very_long_segment_keeps_its_edge_crossings() {
        for (input, expected) in [
            ("MULTILINESTRING ((-10000000000000 1,10000000000000 1),(3 0.5,3 1.5))", &["LINESTRING (0 1,2 1)"][..]),
            (
                "MULTILINESTRING ((-10000000000000 1,10000000000000 1),(1 0.5,1 1.5))",
                &["LINESTRING (0 1,1 1)", "LINESTRING (1 1,2 1)", "LINESTRING (1 0.5,1 1)", "LINESTRING (1 1,1 1.5)"],
            ),
        ] {
            let out = clip(&layer(input, Some(GeometryType::LineString)), &bbox()).unwrap();
            assert_parts(&out, expected, input);
        }
    }
    /// A line retracing the same segment thousands of times is clipped to that segment, and its cuts
    /// are kept once (they were once stored for every pair of segments).
    #[test]
    fn a_retraced_segment_is_cut_once() {
        let coords: Vec<_> = (0..=1200).map(|i| Coord::xy(if i % 2 == 0 { 0.25 } else { 1.75 }, 1.0)).collect();
        let mut input = layer("LINESTRING (0 0,1 1)", Some(GeometryType::LineString));
        input.features[0].geometry = Some(Geometry::LineString(coords));
        let out = clip(&input, &bbox()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, Some(geometry("LINESTRING (0.25 1,1.75 1)")));
    }

    /// The parts of a multi-line are clipped together, and a lone contact point of one that lies on the
    /// clipped line of another is dropped, whatever their order, as GDAL 3.13.3 gives it.
    #[test]
    fn contacts_of_a_multi_line_are_checked_against_all_its_parts() {
        for (input, expected) in [
            ("MULTILINESTRING ((-1 -1,0 0),(0 0,1 1))", "LINESTRING (0 0,1 1)"),
            ("MULTILINESTRING ((0 0,1 1),(-1 -1,0 0))", "LINESTRING (0 0,1 1)"),
            ("MULTILINESTRING ((-1 -1,0 0),(-1 1,0 1,0.5 1))", "GEOMETRYCOLLECTION (POINT (0 0),LINESTRING (0 1,0.5 1))"),
        ] {
            let out = clip(&layer(input, None), &bbox()).unwrap();
            assert_eq!(out.features.len(), 1, "{input}");
            assert_eq!(out.features[0].geometry, Some(geometry(expected)), "{input}");
        }
    }

    /// A straight run of neighbouring segments, whatever the number of its vertices, stays one line,
    /// with its own Z, as GDAL 3.13.3 gives it: a shared vertex is not a meeting.
    #[test]
    fn a_straight_run_of_segments_stays_whole() {
        for input in [
            "LINESTRING (0.25 0.25,0.5 0.5,1.75 1.75)",
            "LINESTRING (0.25 0.25,0.5 0.5,0.75 0.75,1 1,1.75 1.75)",
            "LINESTRING (0.25 1,0.5 1,1.75 1)",
            "LINESTRING Z (0.25 0.25 1,0.5 0.5 2,1.75 1.75 3)",
        ] {
            let out = clip(&layer(input, Some(GeometryType::LineString)), &bbox()).unwrap();
            assert_eq!(out.features.len(), 1, "{input}");
            assert_eq!(out.features[0].geometry, Some(geometry(input)), "{input}");
        }
    }

    /// Where three segments meet at one point, the Z of the meeting on each piece is the same whether
    /// the line has few segments or many (the indexed search), and GDAL 3.13.3's (GEOS 3.14.1).
    #[test]
    fn a_triple_point_gets_the_same_z_whatever_the_number_of_segments() {
        let triple = [(0.2, 0.2, 1.), (1.8, 1.8, 2.), (1.8, 0.2, 3.), (0.2, 1.8, 4.), (1., 0.2, 5.), (1., 1.8, 6.)];
        let parts_of = |pts: &[(f64, f64, f64)]| {
            let mut input = layer("LINESTRING (0 0,1 1)", Some(GeometryType::LineString));
            input.features[0].geometry =
                Some(Geometry::LineString(pts.iter().map(|&(x, y, z)| Coord { x, y, z: Some(z), m: None }).collect()));
            let out = clip(&input, &bbox()).unwrap();
            out.features
                .iter()
                .map(|f| f.geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y, c.z.unwrap())).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        let few = parts_of(&triple);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // GDAL: the meeting at (1 1) is 2.5 on the first pieces, 3.5 on the last two.
        let gdal = [
            vec![(0.2, 0.2, 1.), (0.7333333333, 0.7333333333, 3.)],
            vec![(0.7333333333, 0.7333333333, 3.), (1., 1., 2.5)],
            vec![(1., 1., 2.5), (1.8, 1.8, 2.), (1.8, 0.2, 3.), (1., 1., 2.5)],
            vec![(1., 1., 2.5), (0.2, 1.8, 4.), (0.7333333333, 0.7333333333, 3.)],
            vec![(0.7333333333, 0.7333333333, 3.), (1., 0.2, 5.), (1., 1., 3.5)],
            vec![(1., 1., 3.5), (1., 1.8, 6.)],
        ];
        assert_eq!(few.len(), gdal.len());
        for (f, g) in few.iter().zip(&gdal) {
            assert!(f.len() == g.len() && f.iter().zip(g).all(|(a, b)| close(a.0, b.0) && close(a.1, b.1) && close(a.2, b.2)), "{few:?}");
        }
        // The same line after forty more segments elsewhere in the region: the indexed search.
        let mut many: Vec<_> = (0..40).map(|i| (0.05 + 0.002 * i as f64, 0.05 + (i % 2) as f64 * 0.01, 7.)).collect();
        many.push((0.05, 1.95, 9.));
        many.extend(triple);
        let after = parts_of(&many);
        // (the first piece begins with the tail's vertices, which run on into the triple's first piece)
        assert_eq!(after.len(), few.len());
        assert_eq!(&after[1..], &few[1..]);
        assert_eq!(&after[0][after[0].len() - few[0].len()..], &few[0][..]);
    }

    /// Two segments crossing within rounding of the region's edge are cut into two pieces with no piece of
    /// rounding's length between them (GDAL 3.13.3 gives the same two, with the segments' own Z there).
    #[test]
    fn a_crossing_a_few_ulps_off_the_edge_leaves_no_sliver() {
        let region = ClipRegion::bbox([0.1, 0.1, 0.7, 0.9], None).unwrap();
        let input = layer(
            "LINESTRING (0.436499788630848 0.6528749508162636,0.963500211369152 0.7163064423678217,0.7925797511747484 0.578481572682058,0.6074202488252515 0.7906998205020273)",
            Some(GeometryType::LineString),
        );
        let out = clip(&input, &region).unwrap();
        let parts: Vec<Vec<(f64, f64)>> =
            out.features.iter().map(|f| f.geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y)).collect()).collect();
        assert_eq!(parts.len(), 2, "{parts:?}");
        let (end, start) = (parts[0].last().unwrap(), parts[1][0]);
        assert!((end.0 - 0.7).abs() < 1e-12 && (end.1 - 0.684591).abs() < 1e-6 && (start.0 - 0.7).abs() < 1e-12, "{parts:?}");
        assert!(parts.iter().all(|p| p.len() == 2 && (p[0].0 - p[1].0).hypot(p[0].1 - p[1].1) > 1e-3), "{parts:?}");
    }

    #[test]
    fn dense_contained_untyped_lines_do_not_emit_spurious_contacts() {
        let mut input = layer("LINESTRING (0 1,2 1)", None);
        let coords: Vec<_> = (0..=10000).map(|i| Coord::xy(i as f64 / 5000., 1.)).collect();
        input.features[0].geometry = Some(Geometry::LineString(coords.clone()));
        let out = clip(&input, &bbox()).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, Some(Geometry::LineString(coords)));
    }

    #[test]
    fn shallow_polygon_cuts_restore_original_floating_vertices() {
        use geo::Area;
        let x0 = 1_000_000.05;
        let x1 = 1_000_000.1;
        let input = layer("POLYGON ((1000000 0,1000000.1 100000,999999 100000,1000000 0))", Some(GeometryType::Polygon));
        let region = ClipRegion::bbox([x0, 0., 2_000_000., 200_000.], None).unwrap();
        let out = clip(&input, &region).unwrap();
        let y0 = 100_000. * ((x0 - 1_000_000.) / (x1 - 1_000_000.));
        let expected = 0.5 * (x1 - x0) * (100_000. - y0);
        let actual = super::super::topology::to_geo(out.features[0].geometry.as_ref().unwrap()).unsigned_area();
        assert!((actual - expected).abs() / expected < 1e-9, "{actual} vs {expected}");
    }

    #[test]
    fn crsless_geojson_region_defaults_to_wgs84_for_projected_inputs() {
        let region = ClipRegion::parse(r#"{"type":"Polygon","coordinates":[[[0,0],[2,0],[2,2],[0,2],[0,0]]]}"#, None).unwrap();
        assert_eq!(region.crs.as_ref().unwrap().epsg, Some(4326));
        let mut input = layer("POINT (111319.49079327357 111325.1428663851)", Some(GeometryType::Point));
        SpatialRef::from_epsg(3857).unwrap().apply_to_layer(&mut input);
        let out = clip(&input, &region).unwrap();
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry, input.features[0].geometry);
        assert!(SpatialRef::from_layer(&out).same_as(&SpatialRef::from_layer(&input)));
    }

    #[test]
    fn only_the_region_is_reprojected() {
        let mut input = layer("POINT (1 1)", Some(GeometryType::Point));
        SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut input);
        let region = ClipRegion::bbox([0., 0., 200_000., 200_000.], Some(SpatialRef::from_epsg(3857).unwrap())).unwrap();
        let out = clip(&input, &region).unwrap();
        assert_eq!(out.features[0].geometry, input.features[0].geometry);
        assert!(SpatialRef::from_layer(&out).same_as(&SpatialRef::from_layer(&input)));
    }
}
