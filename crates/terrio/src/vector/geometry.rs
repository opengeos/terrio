// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbvector 0.1.6 src/geometry.rs.

//! Canonical geometry types shared by all vector format drivers.
//!
//! Every driver converts its native representation to/from these types, so
//! format conversion is simply: read → [`Geometry`] → write.

use super::error::{GeoError, VectorResult as Result};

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

// ── Geometry ──────────────────────────────────────────────────────────────────

/// The canonical geometry type covering OGC Simple Features.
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

    // ── Geometry type ─────────────────────────────────────────────────────────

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
        }
    }

    /// Returns `true` if any coordinate in the geometry has a Z value.
    pub fn has_z(&self) -> bool {
        self.all_coords().iter().any(|c| c.has_z())
    }

    /// Returns `true` if geometry has no coordinates/components.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Point(_) => false,
            Self::LineString(v) => v.is_empty(),
            Self::Polygon { exterior, .. } => exterior.is_empty(),
            Self::MultiPoint(v) => v.is_empty(),
            Self::MultiLineString(v) => v.is_empty(),
            Self::MultiPolygon(v) => v.is_empty(),
            Self::GeometryCollection(v) => v.is_empty(),
        }
    }

    // ── Coordinate access ─────────────────────────────────────────────────────

    /// Returns flattened coordinate references across all nested components.
    pub fn all_coords(&self) -> Vec<&Coord> {
        match self {
            Self::Point(c) => vec![c],
            Self::LineString(cs) => cs.iter().collect(),
            Self::Polygon { exterior, interiors } => exterior.0.iter().chain(interiors.iter().flat_map(|r| r.0.iter())).collect(),
            Self::MultiPoint(cs) => cs.iter().collect(),
            Self::MultiLineString(ls) => ls.iter().flat_map(|l| l.iter()).collect(),
            Self::MultiPolygon(ps) => ps.iter().flat_map(|(e, hs)| e.0.iter().chain(hs.iter().flat_map(|r| r.0.iter()))).collect(),
            Self::GeometryCollection(gs) => gs.iter().flat_map(|g| g.all_coords()).collect(),
        }
    }

    // ── Bounding box ──────────────────────────────────────────────────────────

    /// Computes an axis-aligned bounding box for the geometry.
    pub fn bbox(&self) -> Option<BBox> {
        let cs = self.all_coords();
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

    // ── WKT ───────────────────────────────────────────────────────────────────

    /// Serializes geometry to WKT text.
    pub fn to_wkt(&self) -> String {
        crate::drivers::vector::wkt::format(self)
    }

    // ── ISO WKB encode / decode ───────────────────────────────────────────────

    /// Encode to ISO WKB (little-endian), preserving Z and M dimensions.
    pub fn to_wkb(&self) -> Vec<u8> {
        crate::vector::to_wkb(self)
    }

    /// Decode from ISO WKB or EWKB.
    pub fn from_wkb(data: &[u8]) -> Result<Self> {
        crate::drivers::vector::wkb::from_wkb(data)
            .ok_or_else(|| GeoError::InvalidWkb { offset: 0, msg: "invalid or unsupported WKB geometry".into() })
    }

    // ── GeoPackage WKB (GP header + ISO WKB) ─────────────────────────────────

    /// Encode to GeoPackage WKB (`GP` header + ISO WKB + optional XY envelope).
    pub fn to_gpkg_wkb(&self, srs_id: i32) -> Vec<u8> {
        let bb = self.bbox();
        let env_flag: u8 = if bb.is_some() { 1 } else { 0 };
        let mut out = Vec::new();
        out.extend_from_slice(b"GP");
        out.push(0x00); // version
        out.push((env_flag << 1) | 0x01); // flags: env=XY, LE byte order
        out.extend_from_slice(&srs_id.to_le_bytes());
        if let Some(b) = bb {
            out.extend_from_slice(&b.min_x.to_le_bytes());
            out.extend_from_slice(&b.max_x.to_le_bytes());
            out.extend_from_slice(&b.min_y.to_le_bytes());
            out.extend_from_slice(&b.max_y.to_le_bytes());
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

// ── GeometryType ──────────────────────────────────────────────────────────────

/// Enumerates OGC Simple Features geometry classes.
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
