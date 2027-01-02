// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbvector 0.1.6 src/geometry.rs and extended with OGC SQL/MM
// (GDAL RFC 49) curved geometry types.

//! Canonical geometry types shared by all vector format drivers.
//!
//! Every driver converts its native representation to/from these types, so
//! format conversion is simply: read → [`Geometry`] → write.

use super::curve;
use super::error::{GeoError, VectorResult as Result};

/// Options for decoding ISO WKB and PostGIS EWKB geometries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WkbReadOptions {
    /// Emit a `"WKB: non-closed ring detected"` warning when a polygon or curve-polygon ring
    /// does not repeat its opening coordinate (default `true`).
    pub warn_unclosed_ring: bool,
}

impl Default for WkbReadOptions {
    fn default() -> Self {
        Self { warn_unclosed_ring: true }
    }
}

// ── Coordinate ────────────────────────────────────────────────────────────────

/// A 2-, 3-, or 4-D coordinate.
#[derive(Debug, Clone, PartialEq)]
pub struct Coord {
    /// X coordinate (or longitude for geographic CRS).
    pub x: f64,
    /// Y coordinate (or latitude for geographic CRS).
    pub y: f64,
    /// Optional Z coordinate (elevation/depth).
    pub z: Option<f64>,
    /// Optional measure value.
    pub m: Option<f64>,
}

impl Coord {
    /// Creates a 2D coordinate.
    pub fn xy(x: f64, y: f64) -> Self {
        Self { x, y, z: None, m: None }
    }

    /// Creates a 3D coordinate with Z.
    pub fn xyz(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z: Some(z), m: None }
    }

    /// Returns `true` when the coordinate has a Z value.
    pub fn has_z(&self) -> bool {
        self.z.is_some()
    }

    /// Returns `true` when the coordinate has a measure value.
    pub fn has_m(&self) -> bool {
        self.m.is_some()
    }
}

// ── Ring ─────────────────────────────────────────────────────────────────────

/// A closed linear ring (polygon boundary).
/// Stored without the closing duplicate point when it matches the start vertex.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ring(pub Vec<Coord>);

impl Ring {
    /// Creates a ring from coordinate sequence.
    pub fn new(coords: Vec<Coord>) -> Self {
        Self(coords)
    }

    /// Returns ring coordinates.
    pub fn coords(&self) -> &[Coord] {
        &self.0
    }

    /// Returns number of vertices.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` when ring has no vertices.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Signed area (positive = CCW, negative = CW).
    pub fn signed_area(&self) -> f64 {
        let n = self.0.len();
        if n < 3 {
            return 0.0;
        }
        let mut a = 0.0f64;
        for i in 0..n {
            let j = (i + 1) % n;
            a += self.0[i].x * self.0[j].y - self.0[j].x * self.0[i].y;
        }
        a * 0.5
    }
}

// ── Curve & Surface building blocks (OGC SQL/MM / GDAL RFC 49) ───────────────

/// A simple curve segment belonging to a [`Geometry::CompoundCurve`]: either a linear polyline
/// or a circular arc string.
#[derive(Debug, Clone, PartialEq)]
pub enum CurveSegment {
    /// Linear polyline segment (`LINESTRING`).
    LineString(Vec<Coord>),
    /// Circular arc string (`CIRCULARSTRING`: 3, 5, 7, ... control points).
    CircularString(Vec<Coord>),
}

impl CurveSegment {
    /// Returns the control-point coordinate slice.
    pub fn coords(&self) -> &[Coord] {
        match self {
            Self::LineString(cs) | Self::CircularString(cs) => cs,
        }
    }

    /// Returns mutable control-point coordinates.
    pub fn coords_mut(&mut self) -> &mut Vec<Coord> {
        match self {
            Self::LineString(cs) | Self::CircularString(cs) => cs,
        }
    }

    /// Returns `true` when this segment has no coordinates.
    pub fn is_empty(&self) -> bool {
        self.coords().is_empty()
    }

    /// Returns `true` if this segment is a circular arc string (`CircularString`).
    pub fn has_arcs(&self) -> bool {
        matches!(self, Self::CircularString(_))
    }

    /// Computes the exact axis-aligned bounding box of this segment.
    pub fn bbox(&self) -> Option<BBox> {
        match self {
            Self::LineString(cs) => coords_bbox(cs),
            Self::CircularString(cs) => curve::circular_string_bbox(cs),
        }
    }
}

/// A 1-D curve geometry usable as a [`Geometry::CurvePolygon`] boundary ring or a member of
/// [`Geometry::MultiCurve`].
#[derive(Debug, Clone, PartialEq)]
pub enum Curve {
    /// Linear path (`LINESTRING`).
    LineString(Vec<Coord>),
    /// Circular arc string (`CIRCULARSTRING`).
    CircularString(Vec<Coord>),
    /// Contiguous sequence of linear and circular segments (`COMPOUNDCURVE`).
    CompoundCurve(Vec<CurveSegment>),
}

impl Curve {
    /// Returns the geometry type discriminator of this curve.
    pub fn geom_type(&self) -> GeometryType {
        match self {
            Self::LineString(_) => GeometryType::LineString,
            Self::CircularString(_) => GeometryType::CircularString,
            Self::CompoundCurve(_) => GeometryType::CompoundCurve,
        }
    }

    /// Returns `true` when this curve has no coordinates/segments.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::LineString(cs) | Self::CircularString(cs) => cs.is_empty(),
            Self::CompoundCurve(segs) => segs.is_empty() || segs.iter().all(CurveSegment::is_empty),
        }
    }

    /// Returns flattened references to all control points.
    pub fn all_coords(&self) -> Vec<&Coord> {
        match self {
            Self::LineString(cs) | Self::CircularString(cs) => cs.iter().collect(),
            Self::CompoundCurve(segs) => segs.iter().flat_map(|s| s.coords().iter()).collect(),
        }
    }

    /// Computes the exact axis-aligned bounding box of this curve (accounting for arc extrema).
    pub fn bbox(&self) -> Option<BBox> {
        match self {
            Self::LineString(cs) => coords_bbox(cs),
            Self::CircularString(cs) => curve::circular_string_bbox(cs),
            Self::CompoundCurve(segs) => combine_bboxes(segs.iter().filter_map(CurveSegment::bbox)),
        }
    }

    /// Returns the first and last control points of this curve, or `None` when empty.
    pub fn endpoints(&self) -> Option<(&Coord, &Coord)> {
        match self {
            Self::LineString(cs) | Self::CircularString(cs) => cs.first().zip(cs.last()),
            Self::CompoundCurve(segs) => {
                let first = segs.iter().find_map(|s| s.coords().first());
                let last = segs.iter().rev().find_map(|s| s.coords().last());
                first.zip(last)
            }
        }
    }

    /// Returns `true` when this curve is empty or its start and end positions coincide spatially.
    pub fn is_closed(&self) -> bool {
        self.endpoints().is_none_or(|(start, end)| crate::vector::coord_spatial_eq(start, end))
    }

    /// Returns `true` if this curve is or contains a `CircularString` arc segment
    /// (matching GDAL 3.13.3's `OGRGeometry::hasCurveGeometry(TRUE)`).
    pub fn has_arcs(&self) -> bool {
        match self {
            Self::LineString(_) => false,
            Self::CircularString(_) => true,
            Self::CompoundCurve(segs) => segs.iter().any(CurveSegment::has_arcs),
        }
    }

    /// Converts this curve into a standalone [`Geometry`].
    pub fn into_geometry(self) -> Geometry {
        match self {
            Self::LineString(cs) => Geometry::LineString(cs),
            Self::CircularString(cs) => Geometry::CircularString(cs),
            Self::CompoundCurve(segs) => Geometry::CompoundCurve(segs),
        }
    }
}

/// A 2-D surface geometry usable as a member of [`Geometry::MultiSurface`].
#[derive(Debug, Clone, PartialEq)]
pub enum Surface {
    /// Linear polygon (`POLYGON`).
    Polygon {
        /// Exterior boundary ring.
        exterior: Ring,
        /// Interior hole rings.
        interiors: Vec<Ring>,
    },
    /// Curved polygon (`CURVEPOLYGON`).
    CurvePolygon {
        /// Exterior boundary curve (closed).
        exterior: Curve,
        /// Interior hole curves (closed).
        interiors: Vec<Curve>,
    },
}

impl Surface {
    /// Returns the geometry type discriminator of this surface.
    pub fn geom_type(&self) -> GeometryType {
        match self {
            Self::Polygon { .. } => GeometryType::Polygon,
            Self::CurvePolygon { .. } => GeometryType::CurvePolygon,
        }
    }

    /// Returns `true` when this surface has no exterior vertices/curves.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Polygon { exterior, .. } => exterior.is_empty(),
            Self::CurvePolygon { exterior, .. } => exterior.is_empty(),
        }
    }

    /// Returns `true` if this surface contains any `CircularString` arc segment
    /// (matching GDAL 3.13.3's `OGRGeometry::hasCurveGeometry(TRUE)`).
    pub fn has_arcs(&self) -> bool {
        match self {
            Self::Polygon { .. } => false,
            Self::CurvePolygon { exterior, interiors } => exterior.has_arcs() || interiors.iter().any(Curve::has_arcs),
        }
    }

    /// Returns flattened references to all vertices / control points.
    pub fn all_coords(&self) -> Vec<&Coord> {
        match self {
            Self::Polygon { exterior, interiors } => exterior.0.iter().chain(interiors.iter().flat_map(|r| r.0.iter())).collect(),
            Self::CurvePolygon { exterior, interiors } => {
                let mut out = exterior.all_coords();
                for r in interiors {
                    out.extend(r.all_coords());
                }
                out
            }
        }
    }

    /// Computes the exact axis-aligned bounding box of this surface.
    pub fn bbox(&self) -> Option<BBox> {
        match self {
            Self::Polygon { exterior, interiors } => {
                combine_bboxes(std::iter::once(&exterior.0).chain(interiors.iter().map(|r| &r.0)).filter_map(|cs| coords_bbox(cs)))
            }
            Self::CurvePolygon { exterior, interiors } => {
                combine_bboxes(std::iter::once(exterior).chain(interiors.iter()).filter_map(Curve::bbox))
            }
        }
    }

    /// Converts this surface into a standalone [`Geometry`].
    pub fn into_geometry(self) -> Geometry {
        match self {
            Self::Polygon { exterior, interiors } => Geometry::Polygon { exterior, interiors },
            Self::CurvePolygon { exterior, interiors } => Geometry::CurvePolygon { exterior, interiors },
        }
    }
}

fn coords_bbox(cs: &[Coord]) -> Option<BBox> {
    if cs.is_empty() {
        return None;
    }
    let mut b = BBox { min_x: f64::INFINITY, min_y: f64::INFINITY, max_x: f64::NEG_INFINITY, max_y: f64::NEG_INFINITY };
    for c in cs {
        b.min_x = b.min_x.min(c.x);
        b.max_x = b.max_x.max(c.x);
        b.min_y = b.min_y.min(c.y);
        b.max_y = b.max_y.max(c.y);
    }
    Some(b)
}

fn combine_bboxes(iter: impl Iterator<Item = BBox>) -> Option<BBox> {
    let mut out: Option<BBox> = None;
    for b in iter {
        match &mut out {
            None => out = Some(b),
            Some(acc) => acc.expand_to(&b),
        }
    }
    out
}

// ── Geometry ──────────────────────────────────────────────────────────────────

/// The canonical geometry type covering OGC Simple Features and ISO SQL/MM (GDAL RFC 49)
/// circular-arc curved geometries.
#[derive(Debug, Clone, PartialEq)]
pub enum Geometry {
    /// Single point geometry.
    Point(Coord),
    /// Connected path of vertices.
    LineString(Vec<Coord>),
    /// Polygon with one exterior ring and zero or more interior rings.
    Polygon {
        /// Exterior boundary ring.
        exterior: Ring,
        /// Interior hole rings.
        interiors: Vec<Ring>,
    },
    /// Set of points.
    MultiPoint(Vec<Coord>),
    /// Set of line strings.
    MultiLineString(Vec<Vec<Coord>>),
    /// Set of polygons.
    MultiPolygon(Vec<(Ring, Vec<Ring>)>),
    /// Heterogeneous set of geometries.
    GeometryCollection(Vec<Geometry>),
    /// Circular arc string (ISO WKB type 8): 3, 5, 7, ... control points defining contiguous
    /// 3-point circular arcs.
    CircularString(Vec<Coord>),
    /// Contiguous sequence of linear and circular segments (ISO WKB type 9).
    CompoundCurve(Vec<CurveSegment>),
    /// Surface bounded by an exterior curve and zero or more interior hole curves (ISO WKB type 10).
    CurvePolygon {
        /// Exterior boundary curve (closed).
        exterior: Curve,
        /// Interior hole curves (closed).
        interiors: Vec<Curve>,
    },
    /// Collection of curves: LineStrings, CircularStrings, and/or CompoundCurves (ISO WKB type 11).
    MultiCurve(Vec<Curve>),
    /// Collection of surfaces: Polygons and/or CurvePolygons (ISO WKB type 12).
    MultiSurface(Vec<Surface>),
}

impl Geometry {
    // ── Convenience constructors ──────────────────────────────────────────────

    /// Constructs a 2D point geometry.
    pub fn point(x: f64, y: f64) -> Self {
        Self::Point(Coord::xy(x, y))
    }

    /// Constructs a 3D point geometry.
    pub fn point_z(x: f64, y: f64, z: f64) -> Self {
        Self::Point(Coord::xyz(x, y, z))
    }

    /// Constructs a line string geometry.
    pub fn line_string(coords: Vec<Coord>) -> Self {
        Self::LineString(coords)
    }

    /// Constructs a polygon geometry from exterior and interior coordinate rings.
    pub fn polygon(exterior: Vec<Coord>, interiors: Vec<Vec<Coord>>) -> Self {
        Self::Polygon { exterior: Ring::new(exterior), interiors: interiors.into_iter().map(Ring::new).collect() }
    }

    /// Constructs a multipoint geometry.
    pub fn multi_point(pts: Vec<Coord>) -> Self {
        Self::MultiPoint(pts)
    }

    /// Constructs a multilinestring geometry.
    pub fn multi_line_string(lines: Vec<Vec<Coord>>) -> Self {
        Self::MultiLineString(lines)
    }

    /// Constructs a multipolygon geometry.
    pub fn multi_polygon(polys: Vec<(Vec<Coord>, Vec<Vec<Coord>>)>) -> Self {
        Self::MultiPolygon(polys.into_iter().map(|(e, hs)| (Ring::new(e), hs.into_iter().map(Ring::new).collect())).collect())
    }

    /// Constructs a circular string geometry from 3-point circular arc control points.
    pub fn circular_string(coords: Vec<Coord>) -> Self {
        Self::CircularString(coords)
    }

    // ── Geometry type & curve helpers ────────────────────────────────────────

    /// Returns the geometry type discriminator.
    pub fn geom_type(&self) -> GeometryType {
        match self {
            Self::Point(_) => GeometryType::Point,
            Self::LineString(_) => GeometryType::LineString,
            Self::Polygon { .. } => GeometryType::Polygon,
            Self::MultiPoint(_) => GeometryType::MultiPoint,
            Self::MultiLineString(_) => GeometryType::MultiLineString,
            Self::MultiPolygon(_) => GeometryType::MultiPolygon,
            Self::GeometryCollection(_) => GeometryType::GeometryCollection,
            Self::CircularString(_) => GeometryType::CircularString,
            Self::CompoundCurve(_) => GeometryType::CompoundCurve,
            Self::CurvePolygon { .. } => GeometryType::CurvePolygon,
            Self::MultiCurve(_) => GeometryType::MultiCurve,
            Self::MultiSurface(_) => GeometryType::MultiSurface,
        }
    }

    /// Returns `true` if this geometry is a curve type or contains a curve member
    /// (matching GDAL 3.13.3's `OGRGeometry::hasCurveGeometry(FALSE)`).
    pub fn is_curved(&self) -> bool {
        match self {
            Self::CircularString(_) | Self::CompoundCurve(_) | Self::CurvePolygon { .. } | Self::MultiCurve(_) | Self::MultiSurface(_) => {
                true
            }
            Self::GeometryCollection(gs) => gs.iter().any(Self::is_curved),
            _ => false,
        }
    }

    /// Returns `true` if this geometry is or contains a non-linear circular arc (`CircularString`),
    /// matching GDAL 3.13.3's `OGRGeometry::hasCurveGeometry(TRUE)`.
    ///
    /// Unlike [`is_curved`](Self::is_curved), arc-free curve containers such as a `CompoundCurve`
    /// of `LineString` segments, a `CurvePolygon` with linear rings, or an empty `MultiCurve` /
    /// `MultiSurface` return `false`.
    pub fn has_arcs(&self) -> bool {
        match self {
            Self::CircularString(_) => true,
            Self::CompoundCurve(segs) => segs.iter().any(CurveSegment::has_arcs),
            Self::CurvePolygon { exterior, interiors } => exterior.has_arcs() || interiors.iter().any(Curve::has_arcs),
            Self::MultiCurve(cs) => cs.iter().any(Curve::has_arcs),
            Self::MultiSurface(ss) => ss.iter().any(Surface::has_arcs),
            Self::GeometryCollection(gs) => gs.iter().any(Self::has_arcs),
            _ => false,
        }
    }

    /// Returns a linear OGC Simple Features equivalent of this geometry, interpolating any
    /// circular arcs using [`curve::DEFAULT_ARC_STEP_DEG`] (4 degrees, matching GDAL).
    pub fn to_linear(&self) -> Self {
        curve::to_linear(self, curve::DEFAULT_ARC_STEP_DEG)
    }

    /// Returns a linear OGC Simple Features equivalent of this geometry using a custom maximum
    /// angular step in degrees.
    pub fn to_linear_with_step(&self, max_angle_step_deg: f64) -> Self {
        curve::to_linear(self, max_angle_step_deg)
    }

    /// Promotes a linear geometry to its curved counterpart (`LineString` -> `CompoundCurve`,
    /// `Polygon` -> `CurvePolygon`, `MultiLineString` -> `MultiCurve`, `MultiPolygon` ->
    /// `MultiSurface`), matching GDAL's `set-geom-type --curve`.
    pub fn to_curve(&self) -> Self {
        curve::to_curve(self)
    }

    /// Returns a borrowed linear geometry when already linear, or an owned linearized copy when
    /// curved.
    pub fn as_linear(&self) -> std::borrow::Cow<'_, Self> {
        if self.is_curved() { std::borrow::Cow::Owned(self.to_linear()) } else { std::borrow::Cow::Borrowed(self) }
    }

    /// Returns `true` if any coordinate in the geometry has a Z value.
    pub fn has_z(&self) -> bool {
        self.all_coords().iter().any(|c| c.has_z())
    }

    /// Returns `true` if any coordinate in the geometry has an M (measure) value.
    pub fn has_m(&self) -> bool {
        self.all_coords().iter().any(|c| c.has_m())
    }

    /// Promotes a single-part geometry to its multi-part counterpart, preserving circular arcs and
    /// Z/M dimensions (`Point` -> `MultiPoint`, `LineString` -> `MultiLineString`, `Polygon` ->
    /// `MultiPolygon`, `CircularString` / `CompoundCurve` -> `MultiCurve`, `CurvePolygon` ->
    /// `MultiSurface`).
    ///
    /// Empty single geometries become empty multi geometries of the corresponding type; geometries
    /// that are already multi-part or collections are returned unchanged.
    pub fn to_multi(&self) -> Self {
        match self {
            Self::Point(c) => Self::MultiPoint(vec![c.clone()]),
            Self::LineString(cs) => {
                if cs.is_empty() {
                    Self::MultiLineString(Vec::new())
                } else {
                    Self::MultiLineString(vec![cs.clone()])
                }
            }
            Self::Polygon { exterior, interiors } => {
                if exterior.is_empty() && interiors.iter().all(Ring::is_empty) {
                    Self::MultiPolygon(Vec::new())
                } else {
                    Self::MultiPolygon(vec![(exterior.clone(), interiors.clone())])
                }
            }
            Self::CircularString(cs) => {
                if cs.is_empty() {
                    Self::MultiCurve(Vec::new())
                } else {
                    Self::MultiCurve(vec![Curve::CircularString(cs.clone())])
                }
            }
            Self::CompoundCurve(segs) => {
                if segs.is_empty() || segs.iter().all(CurveSegment::is_empty) {
                    Self::MultiCurve(Vec::new())
                } else {
                    Self::MultiCurve(vec![Curve::CompoundCurve(segs.clone())])
                }
            }
            Self::CurvePolygon { exterior, interiors } => {
                if exterior.is_empty() && interiors.iter().all(Curve::is_empty) {
                    Self::MultiSurface(Vec::new())
                } else {
                    Self::MultiSurface(vec![Surface::CurvePolygon { exterior: exterior.clone(), interiors: interiors.clone() }])
                }
            }
            Self::MultiPoint(_)
            | Self::MultiLineString(_)
            | Self::MultiPolygon(_)
            | Self::GeometryCollection(_)
            | Self::MultiCurve(_)
            | Self::MultiSurface(_) => self.clone(),
        }
    }

    /// Unwraps a single-member multi-part geometry or `GeometryCollection` to its single-part
    /// member, preserving circular arcs and Z/M dimensions (`MultiCurve([CircularString])` ->
    /// `CircularString`, `MultiCurve([CompoundCurve])` -> `CompoundCurve`,
    /// `MultiSurface([CurvePolygon])` -> `CurvePolygon`, etc.).
    ///
    /// Multi-part geometries with two or more members are returned unchanged. Empty multi-part
    /// geometries become empty single geometries (`MultiLineString` -> `LineString`,
    /// `MultiPolygon` -> `Polygon`, `MultiCurve` -> `CompoundCurve`, `MultiSurface` ->
    /// `CurvePolygon`), except empty `MultiPoint` and `GeometryCollection` which remain unchanged.
    pub fn to_single(&self) -> Self {
        match self {
            Self::MultiPoint(cs) if cs.len() == 1 => Self::Point(cs[0].clone()),
            Self::MultiLineString(ls) if ls.is_empty() => Self::LineString(Vec::new()),
            Self::MultiLineString(ls) if ls.len() == 1 => Self::LineString(ls[0].clone()),
            Self::MultiPolygon(ps) if ps.is_empty() => Self::Polygon { exterior: Ring::new(Vec::new()), interiors: Vec::new() },
            Self::MultiPolygon(ps) if ps.len() == 1 => Self::Polygon { exterior: ps[0].0.clone(), interiors: ps[0].1.clone() },
            Self::MultiCurve(cs) if cs.is_empty() => Self::CompoundCurve(Vec::new()),
            Self::MultiCurve(cs) if cs.len() == 1 => cs[0].clone().into_geometry(),
            Self::MultiSurface(ss) if ss.is_empty() => {
                Self::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() }
            }
            Self::MultiSurface(ss) if ss.len() == 1 => ss[0].clone().into_geometry(),
            Self::GeometryCollection(gs) if gs.len() == 1 => gs[0].clone(),
            _ => self.clone(),
        }
    }

    /// Converts this geometry toward `target`, matching GDAL 3.13.3's `OGRGeometryFactory::forceTo`
    /// while preserving existing Z/M dimensions and circular arcs when the target supports them.
    ///
    /// Conversions that cannot be performed leave the geometry unchanged.
    pub fn force_to(&self, target: GeometryType) -> Self {
        let spec = crate::ops::vector_geom::GeometryTypeSpec { base: Some(target), z: self.has_z(), m: self.has_m() };
        crate::ops::vector_geom::force_to(self.clone(), spec)
    }

    /// Converts this geometry toward `spec`, preserving existing Z/M dimensions when `spec` does
    /// not name explicit Z/M dimensions and applying `spec`'s Z/M dimensions when it does.
    ///
    /// Conversions that cannot be performed leave the geometry's type unchanged.
    pub fn force_to_spec(&self, spec: crate::ops::vector_geom::GeometryTypeSpec) -> Self {
        let Some(base) = spec.base else {
            return self.clone();
        };
        let resolved = if spec.z || spec.m {
            spec
        } else {
            crate::ops::vector_geom::GeometryTypeSpec { base: Some(base), z: self.has_z(), m: self.has_m() }
        };
        crate::ops::vector_geom::force_to(self.clone(), resolved)
    }

    /// Reprojects every coordinate (including circular-arc control points) from `src` to `dst`
    /// using `options`.
    ///
    /// When reprojecting many geometries between the same CRSs, construct one
    /// [`crate::crs::Transformer`] and call [`crate::crs::Transformer::transform_geometry`] to
    /// reuse the coordinate operation pipeline.
    pub fn reproject(
        &self,
        src: &crate::crs::SpatialRef,
        dst: &crate::crs::SpatialRef,
        options: &crate::crs::TransformOptions,
    ) -> crate::Result<Self> {
        options.validate()?;
        if is_identity_transform(src, dst, options) {
            return Ok(self.clone());
        }
        let t = crate::crs::Transformer::with_options(src, dst, options)?;
        let res = t.transform_geometry(self);
        if res.is_err() {
            t.suppress_warnings_on_drop();
        }
        res
    }

    /// Returns `true` if geometry has no coordinates/components.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Point(_) => false,
            Self::LineString(v) | Self::CircularString(v) => v.is_empty(),
            Self::Polygon { exterior, .. } => exterior.is_empty(),
            Self::MultiPoint(v) => v.is_empty(),
            Self::MultiLineString(v) => v.is_empty(),
            Self::MultiPolygon(v) => v.is_empty(),
            Self::GeometryCollection(v) => v.is_empty(),
            Self::CompoundCurve(v) => v.is_empty() || v.iter().all(CurveSegment::is_empty),
            Self::CurvePolygon { exterior, .. } => exterior.is_empty(),
            Self::MultiCurve(v) => v.is_empty(),
            Self::MultiSurface(v) => v.is_empty(),
        }
    }

    // ── Coordinate access ─────────────────────────────────────────────────────

    /// Returns flattened coordinate references across all nested components.
    pub fn all_coords(&self) -> Vec<&Coord> {
        match self {
            Self::Point(c) => vec![c],
            Self::LineString(cs) | Self::MultiPoint(cs) | Self::CircularString(cs) => cs.iter().collect(),
            Self::Polygon { exterior, interiors } => exterior.0.iter().chain(interiors.iter().flat_map(|r| r.0.iter())).collect(),
            Self::MultiLineString(ls) => ls.iter().flat_map(|l| l.iter()).collect(),
            Self::MultiPolygon(ps) => ps.iter().flat_map(|(e, hs)| e.0.iter().chain(hs.iter().flat_map(|r| r.0.iter()))).collect(),
            Self::GeometryCollection(gs) => gs.iter().flat_map(|g| g.all_coords()).collect(),
            Self::CompoundCurve(segs) => segs.iter().flat_map(|s| s.coords().iter()).collect(),
            Self::CurvePolygon { exterior, interiors } => {
                let mut out = exterior.all_coords();
                for r in interiors {
                    out.extend(r.all_coords());
                }
                out
            }
            Self::MultiCurve(cs) => cs.iter().flat_map(Curve::all_coords).collect(),
            Self::MultiSurface(ss) => ss.iter().flat_map(Surface::all_coords).collect(),
        }
    }

    // ── Bounding box ──────────────────────────────────────────────────────────

    /// Computes an exact axis-aligned bounding box for the geometry, including cardinal extrema of
    /// circular arcs.
    pub fn bbox(&self) -> Option<BBox> {
        match self {
            Self::Point(c) => coords_bbox(std::slice::from_ref(c)),
            Self::LineString(cs) | Self::MultiPoint(cs) => coords_bbox(cs),
            Self::Polygon { exterior, interiors } => {
                combine_bboxes(std::iter::once(&exterior.0).chain(interiors.iter().map(|r| &r.0)).filter_map(|cs| coords_bbox(cs)))
            }
            Self::MultiLineString(ls) => combine_bboxes(ls.iter().filter_map(|l| coords_bbox(l))),
            Self::MultiPolygon(ps) => combine_bboxes(
                ps.iter().flat_map(|(e, hs)| std::iter::once(&e.0).chain(hs.iter().map(|r| &r.0))).filter_map(|cs| coords_bbox(cs)),
            ),
            Self::GeometryCollection(gs) => combine_bboxes(gs.iter().filter_map(Self::bbox)),
            Self::CircularString(cs) => curve::circular_string_bbox(cs),
            Self::CompoundCurve(segs) => combine_bboxes(segs.iter().filter_map(CurveSegment::bbox)),
            Self::CurvePolygon { exterior, interiors } => {
                combine_bboxes(std::iter::once(exterior).chain(interiors.iter()).filter_map(Curve::bbox))
            }
            Self::MultiCurve(cs) => combine_bboxes(cs.iter().filter_map(Curve::bbox)),
            Self::MultiSurface(ss) => combine_bboxes(ss.iter().filter_map(Surface::bbox)),
        }
    }

    // ── WKT ───────────────────────────────────────────────────────────────────

    /// Serializes geometry to WKT text.
    pub fn to_wkt(&self) -> String {
        crate::drivers::vector::wkt::format(self)
    }

    /// Parses a geometry from WKT / ISO WKT text (including circular-arc curve types and empty
    /// non-point geometries).
    pub fn from_wkt(wkt: &str) -> crate::Result<Self> {
        crate::drivers::vector::wkt::parse_including_empty(wkt)
            .ok_or_else(|| crate::Error::InvalidData("invalid or unsupported WKT geometry".into()))
    }

    // ── GML ───────────────────────────────────────────────────────────────────

    /// Parses a single GML 2 or GML 3.2 geometry element (such as `<gml:Point>`, `<gml:Curve>`,
    /// `<gml:Polygon>`, `<gml:Surface>`, `<gml:MultiCurve>`, `<gml:MultiSurface>`) into a
    /// [`Geometry`], preserving circular-arc curves.
    ///
    /// Authority-order `srsName` values (OGC URNs and modern OGC URLs) with north/east axes are
    /// normalized to traditional GIS XY order, matching [`to_gml`](Self::to_gml) and the GML
    /// layer reader. Use [`from_gml_with_options`](Self::from_gml_with_options) with
    /// [`GmlSwapCoordinates::No`](crate::GmlSwapCoordinates::No) to keep file-order coordinates.
    pub fn from_gml(gml: &str) -> crate::Result<Self> {
        crate::drivers::vector::gml::parse_geometry(gml, &crate::GmlGeometryReadOptions::default())
    }

    /// Parses a single GML 2 or GML 3.2 geometry element with coordinate-axis options.
    pub fn from_gml_with_options(gml: &str, options: &crate::GmlGeometryReadOptions) -> crate::Result<Self> {
        crate::drivers::vector::gml::parse_geometry(gml, options)
    }

    /// Serializes this geometry to a GML 3.2 element (matching GDAL 3.13.3's
    /// `OGR_G_ExportToGML` with `FORMAT=GML32`).
    ///
    /// Set `options.compound_curve = GmlCompoundCurve::Curve` to encode `CompoundCurve`
    /// geometries and curved polygon boundaries as a single `<gml:Curve>` with `<gml:segments>`
    /// instead of `<gml:CompositeCurve>` / multiple `<gml:curveMember>` elements.
    pub fn to_gml(&self, options: &crate::GmlGeometryOptions) -> crate::Result<String> {
        crate::drivers::vector::gml::format_geometry(self, options)
    }

    // ── GeoJSON / JSON-FG ─────────────────────────────────────────────────────

    /// Parses a single GeoJSON or JSON-FG geometry string into a [`Geometry`], returning a
    /// descriptive error when invalid (matching GDAL 3.13.3's `OGR_G_CreateGeometryFromJson`).
    ///
    /// Supports both plain RFC 7946 GeoJSON geometry types (`Point`, `MultiPoint`, `LineString`,
    /// `MultiLineString`, `Polygon`, `MultiPolygon`, `GeometryCollection`) and JSON-FG
    /// circular-arc curve types (`CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`,
    /// `MultiSurface`).
    pub fn from_geojson(json: &str) -> crate::Result<Self> {
        crate::drivers::vector::geojson::parse_geometry(json)
    }

    /// Serializes this geometry to a GeoJSON or JSON-FG JSON string (matching GDAL 3.13.3's
    /// `OGR_G_ExportToJson`).
    ///
    /// With default options (`allow_curve: false`), curved geometries are linearized to plain
    /// GeoJSON types; set `options.allow_curve = true` (or call [`to_jsonfg`](Self::to_jsonfg))
    /// to emit JSON-FG curve geometries (`CircularString`, `CompoundCurve`, `CurvePolygon`,
    /// `MultiCurve`, `MultiSurface`).
    pub fn to_geojson(&self, options: &crate::GeoJsonGeometryOptions) -> crate::Result<String> {
        crate::drivers::vector::geojson::format_geometry(self, options)
    }

    /// Serializes this geometry to a JSON-FG geometry string, preserving circular-arc curve types
    /// (`CircularString`, `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`), matching
    /// GDAL 3.13.3's `OGR_G_ExportToJson(["ALLOW_CURVE=YES"])`.
    pub fn to_jsonfg(&self) -> crate::Result<String> {
        self.to_geojson(&crate::GeoJsonGeometryOptions { allow_curve: true, ..Default::default() })
    }

    // ── ISO WKB / EWKB encode / decode ────────────────────────────────────────

    /// Encode to ISO WKB (little-endian), preserving Z and M dimensions.
    pub fn to_wkb(&self) -> Vec<u8> {
        crate::vector::to_wkb(self)
    }

    /// Decode from ISO WKB or EWKB.
    pub fn from_wkb(data: &[u8]) -> Result<Self> {
        Self::from_wkb_with_options(data, &WkbReadOptions::default())
    }

    /// Decode from ISO WKB or EWKB using `options` (for example `warn_unclosed_ring: false` to
    /// skip the non-closed ring warning once the caller has already validated the geometry).
    pub fn from_wkb_with_options(data: &[u8], options: &WkbReadOptions) -> Result<Self> {
        crate::drivers::vector::wkb::from_wkb_result(data, options.warn_unclosed_ring)
    }

    /// Encode to little-endian PostGIS EWKB, preserving circular-arc curves, Z/M dimensions, and
    /// an optional SRID on the outermost geometry header.
    pub fn to_ewkb(&self, srid: Option<i32>) -> Vec<u8> {
        let mut out = Vec::new();
        crate::drivers::vector::wkb::write_ewkb(&mut out, self, srid);
        out
    }

    /// Decode from ISO WKB or PostGIS EWKB, returning `(geometry, srid)`.
    ///
    /// `srid` is `Some(srid)` when the outermost EWKB header carries the SRID flag
    /// (`0x2000_0000`), and `None` otherwise. Rejects invalid byte orders and trailing bytes.
    pub fn from_ewkb(data: &[u8]) -> Result<(Self, Option<i32>)> {
        Self::from_ewkb_with_options(data, &WkbReadOptions::default())
    }

    /// Decode from ISO WKB or PostGIS EWKB using `options`.
    pub fn from_ewkb_with_options(data: &[u8], options: &WkbReadOptions) -> Result<(Self, Option<i32>)> {
        crate::drivers::vector::wkb::from_ewkb_result(data, options.warn_unclosed_ring)
    }

    // ── GeoPackage WKB (GP header + ISO WKB) ─────────────────────────────────

    /// Encode to GeoPackage WKB (`GP` header + ISO WKB + optional XY envelope).
    ///
    /// Matches OGC GeoPackage and GDAL encoding: omits the envelope for `Point` geometries,
    /// sets the empty-geometry flag bit when the bounding box is empty, and delegates WKB
    /// serialization to the shared ISO WKB encoder (preserving Z, M, and ring closure).
    pub fn to_gpkg_wkb(&self, srs_id: i32) -> Vec<u8> {
        let bbox = self.bbox();
        let point = matches!(self, Geometry::Point(_));
        let envelope = if point { 0u8 } else { bbox.as_ref().map_or(0, |_| 1) };
        let empty = bbox.is_none();
        let mut out = vec![b'G', b'P', 0x00, 0x01 | (envelope << 1) | (u8::from(empty) << 4)];
        out.extend_from_slice(&srs_id.to_le_bytes());
        if let (1, Some(b)) = (envelope, &bbox) {
            for v in [b.min_x, b.max_x, b.min_y, b.max_y] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        crate::drivers::vector::wkb::write_iso_wkb(&mut out, self);
        out
    }

    /// Decode from GeoPackage WKB. Returns `(geometry, srs_id)`.
    pub fn from_gpkg_wkb(data: &[u8]) -> Result<(Self, i32)> {
        if data.len() < 8 || &data[0..2] != b"GP" {
            return Err(GeoError::InvalidWkb { offset: 0, msg: "missing GP magic".into() });
        }
        let flags = data[3];
        let srs_id = i32::from_le_bytes(data[4..8].try_into().unwrap());
        let env_type = (flags >> 1) & 0x07; // 0=none 1=XY 2=XYZ 3=XYM 4=XYZM
        let env_bytes: usize = match env_type {
            0 => 0,
            1 => 32,
            2 | 3 => 48,
            _ => 64,
        };
        let wkb_start = 8 + env_bytes;
        if data.len() < wkb_start {
            return Err(GeoError::InvalidWkb { offset: data.len(), msg: "truncated GeoPackage header".into() });
        }
        let geom = Self::from_wkb(&data[wkb_start..])?;
        Ok((geom, srs_id))
    }
}

/// Returns whether reprojection from `src` to `dst` with `options` is an exact identity transform
/// (same known CRS and no differing or one-sided coordinate epochs).
pub(crate) fn is_identity_transform(
    src: &crate::crs::SpatialRef,
    dst: &crate::crs::SpatialRef,
    options: &crate::crs::TransformOptions,
) -> bool {
    let same_epoch = match (options.source_coordinate_epoch, options.target_coordinate_epoch) {
        (Some(from), Some(to)) => from.is_finite() && from == to,
        (None, None) => true,
        _ => false,
    };
    !src.is_unknown() && src.same_as(dst) && same_epoch
}

// ── GeometryType ──────────────────────────────────────────────────────────────

/// Enumerates OGC Simple Features and ISO SQL/MM (GDAL RFC 49) geometry classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeometryType {
    /// Point geometry type.
    Point,
    /// LineString geometry type.
    LineString,
    /// Polygon geometry type.
    Polygon,
    /// MultiPoint geometry type.
    MultiPoint,
    /// MultiLineString geometry type.
    MultiLineString,
    /// MultiPolygon geometry type.
    MultiPolygon,
    /// GeometryCollection geometry type.
    GeometryCollection,
    /// CircularString geometry type (ISO WKB 8).
    CircularString,
    /// CompoundCurve geometry type (ISO WKB 9).
    CompoundCurve,
    /// CurvePolygon geometry type (ISO WKB 10).
    CurvePolygon,
    /// MultiCurve geometry type (ISO WKB 11).
    MultiCurve,
    /// MultiSurface geometry type (ISO WKB 12).
    MultiSurface,
}

impl GeometryType {
    /// Returns canonical geometry type name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Point => "Point",
            Self::LineString => "LineString",
            Self::Polygon => "Polygon",
            Self::MultiPoint => "MultiPoint",
            Self::MultiLineString => "MultiLineString",
            Self::MultiPolygon => "MultiPolygon",
            Self::GeometryCollection => "GeometryCollection",
            Self::CircularString => "CircularString",
            Self::CompoundCurve => "CompoundCurve",
            Self::CurvePolygon => "CurvePolygon",
            Self::MultiCurve => "MultiCurve",
            Self::MultiSurface => "MultiSurface",
        }
    }

    /// Returns ISO WKB base type code.
    pub fn wkb_type(self) -> u32 {
        match self {
            Self::Point => 1,
            Self::LineString => 2,
            Self::Polygon => 3,
            Self::MultiPoint => 4,
            Self::MultiLineString => 5,
            Self::MultiPolygon => 6,
            Self::GeometryCollection => 7,
            Self::CircularString => 8,
            Self::CompoundCurve => 9,
            Self::CurvePolygon => 10,
            Self::MultiCurve => 11,
            Self::MultiSurface => 12,
        }
    }

    /// Returns `true` if this is one of the five ISO SQL/MM curve types.
    pub fn is_curved(self) -> bool {
        matches!(self, Self::CircularString | Self::CompoundCurve | Self::CurvePolygon | Self::MultiCurve | Self::MultiSurface)
    }

    /// Returns the linear counterpart of a curve geometry type, or `self` if already linear.
    pub fn to_linear(self) -> Self {
        match self {
            Self::CircularString | Self::CompoundCurve => Self::LineString,
            Self::CurvePolygon => Self::Polygon,
            Self::MultiCurve => Self::MultiLineString,
            Self::MultiSurface => Self::MultiPolygon,
            other => other,
        }
    }

    /// Returns the curved counterpart of a linear geometry type (matching GDAL's `--curve`),
    /// or `self` if point/collection/already curved.
    pub fn to_curve(self) -> Self {
        match self {
            Self::LineString => Self::CompoundCurve,
            Self::Polygon => Self::CurvePolygon,
            Self::MultiLineString => Self::MultiCurve,
            Self::MultiPolygon => Self::MultiSurface,
            other => other,
        }
    }

    /// Returns the multi-part type that holds this single type, or `self` for the others.
    pub(crate) fn to_multi(self) -> Self {
        match self {
            Self::Point => Self::MultiPoint,
            Self::LineString => Self::MultiLineString,
            Self::Polygon => Self::MultiPolygon,
            Self::CircularString | Self::CompoundCurve => Self::MultiCurve,
            Self::CurvePolygon => Self::MultiSurface,
            other => other,
        }
    }

    /// Returns the type of the parts of this multi-part type, or `self` for the others.
    pub(crate) fn to_single(self) -> Self {
        match self {
            Self::MultiPoint => Self::Point,
            Self::MultiLineString => Self::LineString,
            Self::MultiPolygon => Self::Polygon,
            Self::MultiCurve => Self::CompoundCurve,
            Self::MultiSurface => Self::CurvePolygon,
            other => other,
        }
    }
}

impl std::fmt::Display for GeometryType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ── BBox ─────────────────────────────────────────────────────────────────────

/// Axis-aligned bounding box.
#[derive(Debug, Clone, PartialEq)]
pub struct BBox {
    /// Minimum x coordinate.
    pub min_x: f64,
    /// Minimum y coordinate.
    pub min_y: f64,
    /// Maximum x coordinate.
    pub max_x: f64,
    /// Maximum y coordinate.
    pub max_y: f64,
}

impl BBox {
    /// Creates a new bounding box from min/max coordinates.
    pub fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        Self { min_x, min_y, max_x, max_y }
    }

    /// Returns bounding box width.
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    /// Returns bounding box height.
    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    /// Returns center point as `(x, y)`.
    pub fn center(&self) -> (f64, f64) {
        ((self.min_x + self.max_x) * 0.5, (self.min_y + self.max_y) * 0.5)
    }

    /// Expands this bbox to include another bbox.
    pub fn expand_to(&mut self, other: &BBox) {
        self.min_x = self.min_x.min(other.min_x);
        self.min_y = self.min_y.min(other.min_y);
        self.max_x = self.max_x.max(other.max_x);
        self.max_y = self.max_y.max(other.max_y);
    }

    /// Returns `true` if point `(x, y)` lies inside or on the bbox boundary.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }

    /// Returns `true` if this bbox intersects another bbox.
    pub fn intersects(&self, o: &BBox) -> bool {
        self.min_x <= o.max_x && self.max_x >= o.min_x && self.min_y <= o.max_y && self.max_y >= o.min_y
    }
}
