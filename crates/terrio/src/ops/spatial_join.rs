//! Joins the features of two layers by location, as GeoPandas' `sjoin` does: each feature is given
//! the fields of the features of the other layer that it intersects, lies within or contains.

use std::sync::{Arc, OnceLock};

use geo::algorithm::indexed::IntervalTreeMultiPolygon;
use geo::orient::{Direction, Orient};
use geo::{BoundingRect, Contains, CoordsIter, Intersects, LinesIter};
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{AABB, Envelope as _, RTree};

use super::topology::to_geo;
use crate::crs::SpatialRef;
#[cfg(feature = "parquet")]
use crate::drivers::vector::{
    geoparquet::{Column, column_value, field_type, list_type},
    geoparquet_stored::StoredColumns,
    profile::{FieldProfile, LayerProfile},
};
use crate::vector::FieldDef;
use crate::{Error, Feature, FieldValue, Geometry, Layer, Result};

type Envelope = AABB<[f64; 2]>;

/// What a feature must be to a feature of the other layer to be joined to it, as GEOS defines it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpatialPredicate {
    /// They have a point in common, be it on their boundaries.
    #[default]
    Intersects,
    /// No point of it is outside the other, and their interiors have a point in common.
    Within,
    /// The other is within it.
    Contains,
}

impl std::str::FromStr for SpatialPredicate {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "intersects" => Ok(Self::Intersects),
            "within" => Ok(Self::Within),
            "contains" => Ok(Self::Contains),
            _ => Err(Error::InvalidArgument(format!("unknown predicate '{s}': use intersects, within or contains"))),
        }
    }
}

/// The features of the first layer that a join keeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JoinType {
    /// Those with a match.
    #[default]
    Inner,
    /// All: the fields of the other layer are null in those without a match.
    Left,
}

impl std::str::FromStr for JoinType {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "inner" => Ok(Self::Inner),
            "left" => Ok(Self::Left),
            _ => Err(Error::InvalidArgument(format!("unknown join '{s}': use inner or left"))),
        }
    }
}

/// The layer whose fields are joined, indexed: see [`spatial_join`] and
/// [`crate::ops::vector_filter::VectorTranslateOptions::join`].
#[derive(Clone)]
pub struct SpatialJoin(Arc<Joined>);

struct Joined {
    crs: SpatialRef,
    fields: Vec<FieldDef>,
    /// What the values of each field are, which decides the type of its GeoParquet column.
    #[cfg(feature = "parquet")]
    profile: Vec<FieldProfile>,
    /// The geometries of the features that have one, and their values in the same order.
    shapes: Vec<Shape>,
    values: Values,
    index: RTree<GeomWithData<Rectangle<[f64; 2]>, usize>>,
    predicate: SpatialPredicate,
    how: JoinType,
}

/// The values of the features joined.
enum Values {
    Features(Vec<Vec<FieldValue>>),
    /// The columns of a GeoParquet file as it stores them, and the row of each feature.
    #[cfg(feature = "parquet")]
    Columns(StoredColumns, Vec<u64>),
}

/// A feature and its match, if any, by their places in their layers.
type Pair = (usize, Option<usize>);

/// Adds the values joined to the attributes of a feature, from the place of its pair and its match.
type AddValues<'a> = dyn Fn(usize, Option<usize>, &mut Vec<FieldValue>) + Sync + 'a;

/// The most features joined at once to values taken from columns: an Arrow array of text holds 2 GB.
#[cfg(feature = "parquet")]
const JOINED_AT_ONCE: usize = 8192;

impl std::fmt::Debug for SpatialJoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let j = &self.0;
        f.debug_struct("SpatialJoin").field("features", &j.shapes.len()).field("predicate", &j.predicate).field("how", &j.how).finish()
    }
}

impl SpatialJoin {
    /// Indexes the features of `right`, whose fields are joined.
    pub fn new(right: &Layer, predicate: SpatialPredicate, how: JoinType) -> Self {
        let shapes = crate::par::map_range(right.features.len(), |i| right.features[i].geometry.as_ref().and_then(Shape::new));
        let width = right.schema.len();
        let rows = shapes.into_iter().zip(&right.features).filter_map(|(shape, f)| {
            let mut values = f.attributes.clone();
            values.resize(width, FieldValue::Null);
            Some((shape?, values))
        });
        let (shapes, values) = rows.unzip();
        Self::index(right, shapes, Values::Features(values), predicate, how)
    }

    /// Indexes the features of a GeoParquet file as [`Self::new`] does those of its layer, but keeps
    /// their values in the columns the file stores: a GeoParquet file that
    /// [`crate::stream::convert`] writes has them with their types, such as the lists of an embedding,
    /// which are text in a layer. `None` for another format, or a file that cannot be read so: open its
    /// layer for [`Self::new`].
    #[cfg(feature = "parquet")]
    #[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
    pub fn from_parquet(path: &str, options: &crate::VectorOpenOptions, predicate: SpatialPredicate, how: JoinType) -> Option<Self> {
        let name = crate::vfs::Location::parse(path).file_name();
        if crate::formats::VectorDriver::for_extension(&name) != Some(crate::formats::VectorDriver::Parquet) {
            return None;
        }
        // An error here is found again, and given, by the opening of the layer.
        let mut readers = crate::stream::open_layers(path, options, crate::stream::DEFAULT_CHUNK).ok()?;
        let mut reader = readers.pop()?;
        let mut columns = crate::stream::store_all_columns(&mut reader, None, &Default::default())?;
        let right = reader.layer().clone();
        let (mut shapes, mut rows) = (Vec::new(), Vec::new());
        while let Some(chunk) = reader.read_chunk(crate::stream::DEFAULT_CHUNK).ok()? {
            let read = crate::par::map_range(chunk.features.len(), |i| chunk.features[i].geometry.as_ref().and_then(Shape::new));
            for (shape, f) in read.into_iter().zip(&chunk.features) {
                if let Some(shape) = shape {
                    shapes.push(shape);
                    rows.push(f.fid);
                }
            }
        }
        columns.write_in_any_order().ok().filter(|&can| can)?;
        Some(Self::index(&right, shapes, Values::Columns(columns, rows), predicate, how))
    }

    /// `right` has the fields and the CRS, and the features `new` takes its profile from.
    fn index(right: &Layer, shapes: Vec<Shape>, values: Values, predicate: SpatialPredicate, how: JoinType) -> Self {
        let boxes = shapes.iter().enumerate().map(|(i, s)| GeomWithData::new(Rectangle::from_aabb(s.envelope), i)).collect();
        Self(Arc::new(Joined {
            crs: SpatialRef::from_layer(right),
            fields: right.schema.fields().to_vec(),
            #[cfg(feature = "parquet")]
            profile: LayerProfile::of(right).fields,
            shapes,
            values,
            index: RTree::bulk_load(boxes),
            predicate,
            how,
        }))
    }

    /// The box of the features joined: a feature outside it has no match.
    pub(crate) fn bounds(&self) -> Option<(f64, f64, f64, f64)> {
        let root = self.0.index.root().envelope();
        let ([x0, y0], [x1, y1]) = (root.lower(), root.upper());
        (!self.0.shapes.is_empty()).then_some((x0, y0, x1, y1))
    }

    /// Whether features without a match are left out.
    pub(crate) fn is_inner(&self) -> bool {
        self.0.how == JoinType::Inner
    }

    /// Refuses a layer in `crs` when the features joined are in another.
    pub(crate) fn check_crs(&self, crs: &SpatialRef) -> Result<()> {
        let other = &self.0.crs;
        if crs.is_unknown() != other.is_unknown() || (!crs.is_unknown() && !crs.same_as(other)) {
            return Err(Error::Crs("a spatial join needs two layers in the same CRS: reproject one of them first".into()));
        }
        Ok(())
    }

    /// The number of fields joined.
    #[cfg(feature = "parquet")]
    pub(crate) fn width(&self) -> usize {
        self.0.fields.len()
    }

    /// What the values of each field joined are, for those that are not in [`Self::columns`].
    #[cfg(feature = "parquet")]
    pub(crate) fn profile(&self) -> &[FieldProfile] {
        &self.0.profile
    }

    /// The columns of the fields joined, when they are kept as a GeoParquet file stores them.
    #[cfg(feature = "parquet")]
    pub(crate) fn columns(&self) -> Option<&StoredColumns> {
        match &self.0.values {
            Values::Columns(columns, _) if !self.0.fields.is_empty() => Some(columns),
            _ => None,
        }
    }

    /// Adds the fields joined to those of `layer`. One whose name `layer` has already, whatever its
    /// case, is named `<name>_right`.
    pub(crate) fn extend_schema(&self, layer: &mut Layer) {
        for field in &self.0.fields {
            let mut field = field.clone();
            // Null in the features without a match.
            field.nullable |= !self.is_inner();
            if layer.schema.fields().iter().any(|f| f.name.eq_ignore_ascii_case(&field.name)) {
                field.name = super::geometry::unique_field(layer, &format!("{}_right", field.name));
            }
            layer.schema.add_field(field);
        }
    }

    /// Joins `features`, which have `width` fields: one is written for each match, in the order of the
    /// features and of their matches, numbered from `next_fid`, or as the features without it. With
    /// `by_row`, for a writer that takes the values from [`Self::columns`], the first of the fields
    /// joined has the number of their row, and the others are null.
    pub(crate) fn apply(&self, features: &[Feature], width: usize, next_fid: Option<&mut u64>, by_row: bool) -> Result<Vec<Feature>> {
        let j = &*self.0;
        let found = crate::par::map_range(features.len(), |i| {
            let matches = features[i].geometry.as_ref().and_then(Shape::new).map(|s| self.matches(&s)).unwrap_or_default();
            if matches.is_empty() && j.how == JoinType::Left {
                return vec![(i, None)];
            }
            matches.into_iter().map(|k| (i, Some(k))).collect::<Vec<_>>()
        });
        let pairs: Vec<Pair> = found.into_iter().flatten().collect();
        #[cfg(not(feature = "parquet"))]
        let _ = by_row;
        let join = |pairs: &[Pair], values: &AddValues| {
            crate::par::map_range(pairs.len(), |at| {
                let (i, k) = pairs[at];
                let f = &features[i];
                let mut attributes = Vec::with_capacity(width + j.fields.len());
                attributes.extend_from_slice(&f.attributes);
                attributes.resize(width, FieldValue::Null);
                values(at, k, &mut attributes);
                attributes.resize(width + j.fields.len(), FieldValue::Null);
                Feature { fid: f.fid, geometry: f.geometry.clone(), attributes }
            })
        };
        let mut out = match &j.values {
            Values::Features(values) => join(&pairs, &|_, k, to| to.extend_from_slice(k.map_or(&[], |k| &values[k]))),
            #[cfg(feature = "parquet")]
            Values::Columns(_, rows) if by_row => {
                join(&pairs, &|_, k, to| to.push(k.map_or(FieldValue::Null, |k| FieldValue::Integer(rows[k] as i64))))
            }
            #[cfg(feature = "parquet")]
            Values::Columns(columns, rows) => {
                let cells: Vec<Column> = columns
                    .fields()
                    .map(|f| Column { path: Vec::new(), field_type: field_type(f.data_type()), list: list_type(f.data_type()) })
                    .collect();
                let mut out = Vec::with_capacity(pairs.len());
                for pairs in pairs.chunks(JOINED_AT_ONCE) {
                    let arrays = columns.gather(pairs.iter().map(|(_, k)| k.map(|k| rows[k])))?;
                    out.extend(join(pairs, &|at, _, to| {
                        to.extend(cells.iter().zip(&arrays).map(|(c, a)| column_value(c, a.as_ref(), at)))
                    }));
                }
                out
            }
        };
        if let Some(next_fid) = next_fid {
            for f in &mut out {
                f.fid = *next_fid;
                *next_fid += 1;
            }
        }
        Ok(out)
    }

    /// The rows the predicate holds for, in their order.
    fn matches(&self, shape: &Shape) -> Vec<usize> {
        let j = &*self.0;
        let mut near: Vec<usize> = j.index.locate_in_envelope_intersecting(shape.envelope).map(|e| e.data).collect();
        near.retain(|&k| match j.predicate {
            SpatialPredicate::Intersects => shape.intersects(&j.shapes[k]),
            SpatialPredicate::Within => j.shapes[k].contains(shape),
            SpatialPredicate::Contains => shape.contains(&j.shapes[k]),
        });
        near.sort_unstable();
        near
    }
}

/// Joins the features of `left` to those of `right`: a feature of `left` is written once for each
/// feature of `right` that `predicate` holds for, with its own geometry and fields and the fields of
/// that feature (named `<name>_right` when `left` has the name). Geometries are planar: coordinates
/// are compared as they are, without their Z and M. One without a geometry has no match.
///
/// # Errors
///
/// If the layers have different CRSs.
pub fn spatial_join(left: &Layer, right: &Layer, predicate: SpatialPredicate, how: JoinType) -> Result<Layer> {
    let join = SpatialJoin::new(right, predicate, how);
    let mut out = super::geometry::header(left, left.geom_type);
    join.check_crs(&SpatialRef::from_layer(left))?;
    join.extend_schema(&mut out);
    out.features = join.apply(&left.features, left.schema.len(), Some(&mut 1), false)?;
    Ok(out)
}

/// The number of vertices from which a polygon is indexed: under it, testing every edge is as fast.
const LARGE: usize = 64;

/// A geometry that is not empty, with its bounding box and, once needed, the edges of its polygons.
struct Shape {
    geometry: geo::Geometry<f64>,
    envelope: Envelope,
    edges: OnceLock<Option<Edges>>,
}

/// The edges of polygons, indexed by their boxes and by their rows.
struct Edges {
    boxes: RTree<GeomWithData<Rectangle<[f64; 2]>, geo::Line<f64>>>,
    rows: IntervalTreeMultiPolygon<f64>,
}

/// Where a shape is to polygons.
enum Place {
    /// On an edge, at least by a point.
    Edge,
    /// On no edge: parts of it are inside when `any`, and all of them when `all`.
    Apart { any: bool, all: bool },
}

fn box_of(l: &geo::Line<f64>) -> Envelope {
    AABB::from_corners([l.start.x, l.start.y], [l.end.x, l.end.y])
}

impl Shape {
    fn new(g: &Geometry) -> Option<Self> {
        let geometry = to_geo(g);
        // The box of a coordinate that is not a number may leave it out.
        if !geometry.coords_iter().all(|c| c.x.is_finite() && c.y.is_finite()) {
            return None;
        }
        let r = geometry.bounding_rect()?;
        let envelope = AABB::from_corners([r.min().x, r.min().y], [r.max().x, r.max().y]);
        Some(Self { geometry, envelope, edges: OnceLock::new() })
    }

    /// The edges of a large polygon.
    fn edges(&self) -> Option<&Edges> {
        let index = || {
            let polygons = match &self.geometry {
                geo::Geometry::Polygon(p) if p.coords_count() >= LARGE => geo::MultiPolygon(vec![p.clone()]),
                geo::Geometry::MultiPolygon(p) if p.coords_count() >= LARGE => p.clone(),
                _ => return None,
            };
            // The rows count the turns of the rings around a point: a hole has to turn the other way.
            let polygons = polygons.orient(Direction::Default);
            let boxes = polygons.lines_iter().map(|l| GeomWithData::new(Rectangle::from_aabb(box_of(&l)), l)).collect();
            Some(Edges { boxes: RTree::bulk_load(boxes), rows: IntervalTreeMultiPolygon::new(&polygons) })
        };
        self.edges.get_or_init(index).as_ref()
    }

    /// Whether the point is in the shape or on its boundary.
    fn covers(&self, c: geo::Coord<f64>) -> bool {
        match self.edges() {
            Some(edges) => edges.rows.intersects(&c),
            None => self.geometry.intersects(&c),
        }
    }

    /// Whether a point of the line is in the shape or on its boundary.
    fn meets(&self, line: &geo::Line<f64>) -> bool {
        match self.edges() {
            Some(edges) => {
                edges.rows.intersects(&line.start)
                    || edges.boxes.locate_in_envelope_intersecting(box_of(line)).any(|e| e.data.intersects(line))
            }
            None => self.geometry.intersects(line),
        }
    }

    /// Where `other` is to the shape, a large polygon (`None` for another).
    fn place(&self, other: &Shape) -> Option<Place> {
        let edges = self.edges()?;
        if edges.boxes.locate_in_envelope_intersecting(other.envelope).any(|e| other.meets(&e.data)) {
            return Some(Place::Edge);
        }
        // No edge goes through a part: any of its points tells where it is.
        use geo::Geometry::{LineString, Point, Polygon};
        let one = matches!(other.geometry, Point(_) | LineString(_) | Polygon(_));
        let (mut any, mut all) = (false, true);
        for c in other.geometry.coords_iter().take(if one { 1 } else { usize::MAX }) {
            let inside = self.covers(c);
            any |= inside;
            all &= inside;
        }
        Some(Place::Apart { any, all })
    }

    /// Whether they have a point in common.
    fn intersects(&self, other: &Shape) -> bool {
        match self.place(other).or_else(|| other.place(self)) {
            Some(Place::Edge) => true,
            Some(Place::Apart { any, .. }) => any,
            None => self.geometry.intersects(&other.geometry),
        }
    }

    /// Whether `other` is within the shape.
    fn contains(&self, other: &Shape) -> bool {
        if !self.envelope.contains_envelope(&other.envelope) {
            return false;
        }
        match self.place(other) {
            Some(Place::Apart { all, .. }) => all,
            _ => other.geometry.coords_iter().all(|c| self.covers(c)) && self.geometry.contains(&other.geometry),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::FieldType;
    use geo::Relate;

    fn layer(name: &str, fields: &[&str], wkts: &[&str]) -> Layer {
        let mut l = Layer::new(name);
        fields.iter().for_each(|f| l.schema.add_field(FieldDef::new(*f, FieldType::Integer)));
        for (i, wkt) in wkts.iter().enumerate() {
            let geometry = (!wkt.is_empty()).then(|| Geometry::from_wkt(wkt).expect(wkt));
            l.features.push(Feature { fid: 100 + i as u64, geometry, attributes: vec![FieldValue::Integer(i as i64); fields.len()] });
        }
        l
    }

    /// A circle, or a ring when it has a hole (a negative radius turns the other way), of `n` vertices
    /// each.
    fn round(x: f64, y: f64, r: f64, hole: Option<f64>, n: usize) -> String {
        let ring = |r: f64| {
            let at = |i: usize| (i % n) as f64 / n as f64 * std::f64::consts::TAU;
            (0..=n).map(|i| format!("{} {}", x + r * at(i).cos(), y + r.abs() * at(i).sin())).collect::<Vec<_>>().join(",")
        };
        format!("(({}){})", ring(r), hole.map(|h| format!(",({})", ring(h))).unwrap_or_default())
    }

    /// Every type of geometry against every other, small and large polygons, with holes and parts,
    /// that cross, touch by an edge or a corner, hold each other or are apart: the pairs joined are
    /// those of the DE-9IM relations of the geometries.
    #[test]
    fn joins_the_pairs_the_predicates_hold_for() {
        let mut wkts: Vec<String> = [
            "",
            "POLYGON EMPTY",
            "POINT (2 2)",
            "POINT Z (4 4 7)",
            "MULTIPOINT ((2 2),(9 9))",
            "LINESTRING (0 0,4 4)",
            "LINESTRING (4 0,4 4)",
            "LINESTRING (1 1,1.5 1.5)",
            "MULTILINESTRING ((0 9,9 0),(20 20,21 21))",
            "POLYGON ((0 0,4 0,4 4,0 4,0 0))",
            "POLYGON ((4 0,8 0,8 4,4 4,4 0))",
            "POLYGON ((4 4,8 4,8 8,4 8,4 4))",
            "POLYGON ((1 1,2 1,2 2,1 2,1 1))",
            "POLYGON ((-5 -5,30 -5,30 30,-5 30,-5 -5),(0 0,4 0,4 4,0 4,0 0))",
            "MULTIPOLYGON (((0 0,4 0,4 4,0 4,0 0)),((20 20,24 20,24 24,20 24,20 20)))",
            "GEOMETRYCOLLECTION (POINT (2 2),LINESTRING (0 0,1 1))",
            "CURVEPOLYGON (CIRCULARSTRING (0 0,2 2,4 0,2 -2,0 0))",
        ]
        .map(String::from)
        .to_vec();
        for (x, y, r, hole) in [
            (2., 2., 3., None),
            (2., 2., 30., None),
            (2., 2., 30., Some(3.)),
            (2., 2., 30., Some(-3.)),
            (5., 5., -9., Some(8.)),
            (4., 2., 2., None),
        ] {
            wkts.push(format!("POLYGON {}", round(x, y, r, hole, 100)));
        }
        wkts.push(format!("MULTIPOLYGON ({},{})", round(2., 2., 3., Some(0.5), 80), round(21., 21., 2., None, 80)));
        let wkts: Vec<&str> = wkts.iter().map(String::as_str).collect();
        let (left, right) = (layer("left", &["a"], &wkts), layer("right", &["b"], &wkts));
        let shapes: Vec<_> = left.features.iter().map(|f| f.geometry.as_ref().and_then(Shape::new).map(|s| s.geometry)).collect();
        for (predicate, few) in [(SpatialPredicate::Intersects, 200), (SpatialPredicate::Within, 40), (SpatialPredicate::Contains, 40)] {
            let holds = |i: usize, j: usize| {
                let (Some(a), Some(b)) = (&shapes[i], &shapes[j]) else { return false };
                let m = a.relate(b);
                match predicate {
                    SpatialPredicate::Intersects => m.is_intersects(),
                    SpatialPredicate::Within => m.is_within(),
                    SpatialPredicate::Contains => m.is_contains(),
                }
            };
            for how in [JoinType::Inner, JoinType::Left] {
                let mut expected = Vec::new();
                for i in 0..wkts.len() {
                    let found: Vec<usize> = (0..wkts.len()).filter(|&j| holds(i, j)).collect();
                    expected.extend(found.iter().map(|&j| (i, Some(j))));
                    if found.is_empty() && how == JoinType::Left {
                        expected.push((i, None));
                    }
                }
                assert!(expected.len() > few, "{predicate:?}: {}", expected.len());
                let joined = spatial_join(&left, &right, predicate, how).unwrap();
                let got = joined.features.iter().map(|f| {
                    let at = |v: &FieldValue| v.as_i64().map(|i| i as usize);
                    (at(&f.attributes[0]).unwrap(), at(&f.attributes[1]))
                });
                let got: Vec<_> = got.collect();
                for (g, e) in got.iter().zip(&expected) {
                    assert_eq!(g, e, "{predicate:?}: {} | {}", wkts[e.0], wkts[e.1.unwrap_or(0)]);
                }
                assert_eq!(got.len(), expected.len());
                for (k, (f, (i, _))) in joined.features.iter().zip(&expected).enumerate() {
                    assert_eq!((f.fid, &f.geometry), (k as u64 + 1, &left.features[*i].geometry));
                }
            }
        }
    }

    /// With another operation, on parts of the features and of the input's rows.
    #[test]
    fn joins_between_the_other_operations_of_a_translation() {
        use crate::ops::vector_filter::{Translator, VectorTranslateOptions};
        use crate::ops::vector_geom::GeometryOp;
        let left = layer("left", &["a", "b"], &["MULTIPOINT ((1 1),(2 2))", "POINT (50 50)", "MULTIPOINT ((3 3),(4 4))"]);
        let right = layer("right", &["c"], &["POLYGON ((0 0,9 0,9 9,0 9,0 0))"]);
        for how in [JoinType::Inner, JoinType::Left] {
            let join = SpatialJoin::new(&right, SpatialPredicate::Intersects, how);
            let options = VectorTranslateOptions {
                join: Some(join),
                select: Some(vec!["b".into()]),
                geometry_op: Some(GeometryOp::Singlepart),
                ..Default::default()
            };
            // Only an inner join needs no more than the features near the other layer.
            let near = (how == JoinType::Inner).then_some((0.0, 0.0, 9.0, 9.0));
            assert_eq!((options.read_filter("in.gpkg"), options.read_filter("in.fgb")), (near, None));
            // A limit counts the features read, those without a match too.
            assert_eq!(VectorTranslateOptions { limit: Some(1), ..options.clone() }.read_filter("in.gpkg"), None);
            let mut translator = Translator::new(&left, &options).unwrap();
            let mut fids = Vec::new();
            for f in &left.features {
                let mut chunk = left.clone();
                chunk.features = vec![f.clone()];
                let out = translator.apply(chunk).unwrap();
                assert_eq!(out.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["b", "c"]);
                fids.extend(out.features.iter().map(|f| f.fid));
            }
            assert_eq!(fids, (1..=if how == JoinType::Inner { 4 } else { 5 }).collect::<Vec<_>>());
        }
    }

    /// A field joined that takes the name of a list left out by the selection is not written as that list,
    /// but as the one the options give it.
    #[cfg(feature = "parquet")]
    #[test]
    fn a_field_joined_has_not_the_list_type_of_a_field_left_out() {
        use crate::ops::vector_schema::{OgrFieldType, OgrType};
        use crate::stream::{ConvertOptions, convert};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let point = r#"{"type":"Point","coordinates":[1,1]}"#;
        let features = format!(r#"{{"type":"Feature","properties":{{"id":1,"tags":[1,2]}},"geometry":{point}}}"#);
        std::fs::write(path("in.geojson"), format!(r#"{{"type":"FeatureCollection","features":[{features}]}}"#)).unwrap();
        let mut right = layer("right", &[], &["POLYGON ((0 0,9 0,9 9,0 9,0 0))"]);
        right.crs = Layer::new("").with_epsg(4326).crs;
        right.schema.add_field(FieldDef::new("tags", FieldType::Json));
        right.features[0].attributes = vec![FieldValue::Text("[3,4]".into())];
        convert(&path("in.geojson"), &path("in.parquet"), &Default::default()).unwrap();
        let integers = OgrType::new(OgrFieldType::IntegerList);
        let given = std::collections::BTreeMap::from([("tags".to_string(), integers)]);
        let id = || Some(vec!["id".to_string()]);
        for sort in [None, Some(Default::default())] {
            let mut options = ConvertOptions { sort, ..Default::default() };
            options.translate.join = Some(SpatialJoin::new(&right, Default::default(), Default::default()));
            for (input, select, given, lists) in [
                ("in.geojson", None, Default::default(), vec!["tags"]),
                ("in.geojson", id(), Default::default(), vec![]),
                ("in.geojson", id(), given.clone(), vec!["tags"]),
                ("in.parquet", id(), Default::default(), vec![]),
                ("in.parquet", id(), given.clone(), vec!["tags"]),
            ] {
                options.translate.select = select;
                options.write.parquet.list_types = given;
                let out = path("out.parquet");
                convert(&path(input), &out, &options).unwrap();
                let file = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(&out).unwrap());
                let schema = file.unwrap().schema().clone();
                let found = schema.fields().iter().filter(|f| matches!(f.data_type(), arrow_schema::DataType::List(_)));
                assert_eq!(found.map(|f| f.name().as_str()).collect::<Vec<_>>(), lists, "{input}, {sort:?}");
                std::fs::remove_file(out).unwrap();
            }
        }
    }

    #[test]
    fn fields_have_names_of_their_own_and_the_layers_one_crs() {
        let left = layer("left", &["id", "Name", "name_right"], &["POINT (1 1)"]);
        let mut right = layer("right", &["ID", "name", "class"], &["POINT (1 1)", "POINT (1 1)"]);
        right.features[1].attributes.truncate(1);
        let joined = spatial_join(&left, &right, Default::default(), Default::default()).unwrap();
        let names: Vec<_> = joined.schema.fields().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["id", "Name", "name_right", "ID_right", "name_right_2", "class"]);
        assert!(joined.features.iter().all(|f| f.attributes.len() == 6));
        assert_eq!(joined.features[1].attributes[4..], [FieldValue::Null, FieldValue::Null]);

        // A left layer without a match, with no feature to match, or one that is nowhere.
        let nowhere = Feature { fid: 1, geometry: Some(Geometry::Point(crate::vector::Coord::xy(f64::NAN, 1.0))), attributes: Vec::new() };
        for features in [vec![], vec![nowhere.clone()]] {
            let mut none = right.clone();
            none.features = features;
            none.schema = Default::default();
            right.schema.fields().iter().for_each(|f| none.schema.add_field(f.clone().not_null()));
            for (how, count) in [(JoinType::Inner, 0), (JoinType::Left, 1)] {
                let joined = spatial_join(&left, &none, Default::default(), how).unwrap();
                assert_eq!((joined.features.len(), joined.schema.len()), (count, 6));
                assert!(joined.features.iter().all(|f| f.attributes[3..].iter().all(|v| *v == FieldValue::Null)));
                assert!(joined.schema.fields()[3..].iter().all(|f| f.nullable == (how == JoinType::Left)));
            }
        }
        let mut lost = left.clone();
        lost.features = vec![nowhere];
        assert_eq!(spatial_join(&lost, &right, Default::default(), JoinType::Left).unwrap().features.len(), 1);

        let join = |a: &Layer, b: &Layer| spatial_join(a, b, Default::default(), Default::default());
        let (l4326, r4326, r3857) = (left.clone().with_epsg(4326), right.clone().with_epsg(4326), right.clone().with_epsg(3857));
        assert_eq!(join(&l4326, &r4326).unwrap().crs_epsg(), Some(4326));
        for (a, b) in [(&l4326, &r3857), (&l4326, &right), (&left, &r4326)] {
            assert!(join(a, b).unwrap_err().to_string().contains("same CRS"));
        }
    }
}
