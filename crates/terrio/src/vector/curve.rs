// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Written to match GDAL v3.13.3 RFC 49 circular-arc semantics
// (OGRGeometryFactory::GetCurveParameters, curveToLineString, OGRCircularString::getEnvelope).
// No code is translated from GDAL sources.

//! Circular arc mathematics, exact arc envelopes, and OGR-compatible curve linearisation /
//! promotion for ISO SQL/MM (GDAL RFC 49) curved geometries.

use super::geometry::{BBox, Coord, Curve, CurveSegment, Geometry, Ring, Surface};
use std::f64::consts::{FRAC_PI_2, PI, TAU};

/// Default maximum angular step in degrees when linearising circular arcs (matches GDAL's
/// `OGR_ARC_STEPSIZE` default of 4.0 degrees).
pub const DEFAULT_ARC_STEP_DEG: f64 = 4.0;

/// Minimum allowed angular step in degrees when linearising circular arcs (prevents overflow and
/// runaway allocations when callers pass near-zero step sizes to [`Geometry::to_linear_with_step`]).
pub const MIN_ARC_STEP_DEG: f64 = 1e-3;

/// Parameters of a circular arc defined by three control points `(p0, p1, p2)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArcParams {
    /// Circle center X.
    pub cx: f64,
    /// Circle center Y.
    pub cy: f64,
    /// Circle radius (always positive and finite).
    pub radius: f64,
    /// Angle at `p0` in radians.
    pub a0: f64,
    /// Angle at `p1` in radians, unwrapped along the sweep direction.
    pub a1: f64,
    /// Angle at `p2` in radians, unwrapped along the sweep direction (`a0 < a1 < a2` for CCW,
    /// `a0 > a1 > a2` for CW).
    pub a2: f64,
}

impl ArcParams {
    /// Computes circle center, radius, and unwrapped angles for a 3-point circular arc
    /// `(p0, p1, p2)`. Returns `None` if the points are collinear, coincident, or non-finite.
    ///
    /// Follows ISO SQL/MM and GDAL RFC 49: when `p0` and `p2` coincide in XY while `p1` differs,
    /// the arc is a full counter-clockwise circle with diameter `p0–p1`.
    pub fn from_three_points(p0: &Coord, p1: &Coord, p2: &Coord) -> Option<Self> {
        if ![p0.x, p0.y, p1.x, p1.y, p2.x, p2.y].iter().all(|v| v.is_finite()) {
            return None;
        }
        // Full circle: p0 == p2 in XY, p1 != p0 defines the opposite point of the diameter.
        if (p0.x - p2.x).abs() <= 1e-12 && (p0.y - p2.y).abs() <= 1e-12 {
            let dx = p1.x - p0.x;
            let dy = p1.y - p0.y;
            let diam = dx.hypot(dy);
            if diam <= 1e-12 || !diam.is_finite() {
                return None;
            }
            let cx = 0.5 * (p0.x + p1.x);
            let cy = 0.5 * (p0.y + p1.y);
            let radius = 0.5 * diam;
            let a0 = (p0.y - cy).atan2(p0.x - cx);
            return Some(Self { cx, cy, radius, a0, a1: a0 + PI, a2: a0 + TAU });
        }

        let ax = p1.x - p0.x;
        let ay = p1.y - p0.y;
        let bx = p2.x - p0.x;
        let by = p2.y - p0.y;
        let d = 2.0 * (ax * by - ay * bx);
        let scale = (ax * ax + ay * ay).max(bx * bx + by * by);
        if scale == 0.0 || d.abs() <= 1e-12 * scale {
            return None;
        }
        let a2_len = ax * ax + ay * ay;
        let b2_len = bx * bx + by * by;
        let ux = (by * a2_len - ay * b2_len) / d;
        let uy = (ax * b2_len - bx * a2_len) / d;
        let radius = ux.hypot(uy);
        if !radius.is_finite() || radius == 0.0 || radius > 1e12 * scale.sqrt() {
            return None;
        }
        let cx = p0.x + ux;
        let cy = p0.y + uy;
        let a0 = (p0.y - cy).atan2(p0.x - cx);
        let raw_a1 = (p1.y - cy).atan2(p1.x - cx);
        let raw_a2 = (p2.y - cy).atan2(p2.x - cx);

        let (a1, a2) = if d > 0.0 {
            // Counter-clockwise: a0 < a1 < a2
            let mut a1 = raw_a1;
            while a1 <= a0 {
                a1 += TAU;
            }
            let mut a2 = raw_a2;
            while a2 <= a1 {
                a2 += TAU;
            }
            (a1, a2)
        } else {
            // Clockwise: a0 > a1 > a2
            let mut a1 = raw_a1;
            while a1 >= a0 {
                a1 -= TAU;
            }
            let mut a2 = raw_a2;
            while a2 >= a1 {
                a2 -= TAU;
            }
            (a1, a2)
        };
        Some(Self { cx, cy, radius, a0, a1, a2 })
    }

    /// Expands `bbox` to cover this circular arc, including any cardinal extrema (0, pi/2, pi,
    /// 3*pi/2) that lie within the arc's angular sweep.
    pub fn expand_bbox(&self, bbox: &mut BBox) {
        let lo = self.a0.min(self.a2);
        let hi = self.a0.max(self.a2);
        // Check each cardinal direction k * (pi/2) for k in 0..4.
        for k in 0..4 {
            let base = (k as f64) * FRAC_PI_2;
            // Smallest m such that base + m * TAU >= lo.
            let m = ((lo - base) / TAU).ceil();
            let candidate = base + m * TAU;
            if candidate <= hi + 1e-12 {
                let (ex, ey) = match k {
                    0 => (self.cx + self.radius, self.cy),
                    1 => (self.cx, self.cy + self.radius),
                    2 => (self.cx - self.radius, self.cy),
                    _ => (self.cx, self.cy - self.radius),
                };
                bbox.min_x = bbox.min_x.min(ex);
                bbox.max_x = bbox.max_x.max(ex);
                bbox.min_y = bbox.min_y.min(ey);
                bbox.max_y = bbox.max_y.max(ey);
            }
        }
    }
}

/// Computes the exact axis-aligned bounding box of a `CircularString`, accounting for curved
/// arc extrema beyond the control points.
pub fn circular_string_bbox(coords: &[Coord]) -> Option<BBox> {
    if coords.is_empty() {
        return None;
    }
    let mut b = BBox { min_x: f64::INFINITY, min_y: f64::INFINITY, max_x: f64::NEG_INFINITY, max_y: f64::NEG_INFINITY };
    for c in coords {
        b.min_x = b.min_x.min(c.x);
        b.max_x = b.max_x.max(c.x);
        b.min_y = b.min_y.min(c.y);
        b.max_y = b.max_y.max(c.y);
    }
    let mut i = 0;
    while i + 2 < coords.len() {
        if let Some(arc) = ArcParams::from_three_points(&coords[i], &coords[i + 1], &coords[i + 2]) {
            arc.expand_bbox(&mut b);
        }
        i += 2;
    }
    Some(b)
}

fn lerp_opt(a: Option<f64>, b: Option<f64>, t: f64) -> Option<f64> {
    match (a, b) {
        (Some(va), Some(vb)) => Some(va + (vb - va) * t),
        (Some(va), None) => Some(va),
        (None, Some(vb)) => Some(vb),
        (None, None) => None,
    }
}

/// Linearises a single 3-point circular arc `(p0, p1, p2)` into vertices appended to `out`.
/// When `include_start` is `false`, `p0` is omitted (for chaining contiguous arcs without
/// duplicating shared endpoints).
pub fn linearize_arc(p0: &Coord, p1: &Coord, p2: &Coord, max_angle_step_deg: f64, include_start: bool, out: &mut Vec<Coord>) {
    let step_deg = if max_angle_step_deg.is_finite() && max_angle_step_deg > 0.0 {
        max_angle_step_deg.max(MIN_ARC_STEP_DEG)
    } else {
        DEFAULT_ARC_STEP_DEG
    };
    let Some(arc) = ArcParams::from_three_points(p0, p1, p2) else {
        // Collinear or degenerate: emit straight polyline segments p0 -> p1 -> p2.
        if include_start {
            out.push(p0.clone());
        }
        out.push(p1.clone());
        out.push(p2.clone());
        return;
    };

    let sweep = arc.a2 - arc.a0;
    let sweep_deg = sweep.abs().to_degrees();
    // Match GDAL 3.13.3 OGRGeometryFactory::curveToLineString vertex count (even, >= 8).
    let n_pts = (((((sweep_deg / step_deg + 0.5).floor() as usize) / 2) + 1) * 2).max(8);
    let n_segs = n_pts - 1;
    let step = sweep / (n_segs as f64);

    if include_start {
        out.push(p0.clone());
    }
    let span1 = arc.a1 - arc.a0;
    let span2 = arc.a2 - arc.a1;
    for k in 1..n_segs {
        let a = arc.a0 + step * (k as f64);
        let x = arc.cx + arc.radius * a.cos();
        let y = arc.cy + arc.radius * a.sin();
        // Piecewise-linear Z/M interpolation across p0..p1 and p1..p2 (reduces to exact linear
        // interpolation when p1 is at the midpoint).
        let (z, m) = if (sweep > 0.0 && a <= arc.a1) || (sweep < 0.0 && a >= arc.a1) {
            let t = if span1.abs() > 0.0 { ((a - arc.a0) / span1).clamp(0.0, 1.0) } else { 0.0 };
            (lerp_opt(p0.z, p1.z, t), lerp_opt(p0.m, p1.m, t))
        } else {
            let t = if span2.abs() > 0.0 { ((a - arc.a1) / span2).clamp(0.0, 1.0) } else { 1.0 };
            (lerp_opt(p1.z, p2.z, t), lerp_opt(p1.m, p2.m, t))
        };
        out.push(Coord { x, y, z, m });
    }
    out.push(p2.clone());
}

/// Returns whether `len` is a valid ISO SQL/MM `CircularString` control-point count:
/// either 0 (empty) or an odd integer `>= 3` (`3, 5, 7, ...`).
pub fn is_valid_circular_string_len(len: usize) -> bool {
    len == 0 || (len >= 3 && len % 2 == 1)
}

/// Linearises a `CircularString` into a `LineString` coordinate sequence.
pub fn linearize_circular_string(coords: &[Coord], max_angle_step_deg: f64) -> Vec<Coord> {
    if coords.len() < 3 {
        return coords.to_vec();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < coords.len() {
        linearize_arc(&coords[i], &coords[i + 1], &coords[i + 2], max_angle_step_deg, i == 0, &mut out);
        i += 2;
    }
    // Preserve a trailing orphan point if the input had an even point count.
    if i + 1 < coords.len() {
        out.push(coords[i + 1].clone());
    }
    out
}

/// Linearises a `CompoundCurve` into a single `LineString` coordinate sequence, avoiding
/// duplicated vertices at segment joins.
pub fn linearize_compound_curve(segments: &[CurveSegment], max_angle_step_deg: f64) -> Vec<Coord> {
    let mut out: Vec<Coord> = Vec::new();
    for seg in segments {
        let pts = match seg {
            CurveSegment::LineString(cs) => cs.clone(),
            CurveSegment::CircularString(cs) => linearize_circular_string(cs, max_angle_step_deg),
        };
        for (idx, c) in pts.into_iter().enumerate() {
            if idx == 0 && out.last().is_some_and(|prev| crate::vector::coord_eq(prev, &c)) {
                continue;
            }
            out.push(c);
        }
    }
    out
}

/// Linearises any single [`Curve`] into a coordinate sequence.
pub fn linearize_curve(curve: &Curve, max_angle_step_deg: f64) -> Vec<Coord> {
    match curve {
        Curve::LineString(cs) => cs.clone(),
        Curve::CircularString(cs) => linearize_circular_string(cs, max_angle_step_deg),
        Curve::CompoundCurve(segs) => linearize_compound_curve(segs, max_angle_step_deg),
    }
}

/// Linearises a [`Curve`] ring into a [`Ring`] (applying terrio's `open_ring` convention).
pub fn linearize_curve_ring(curve: &Curve, max_angle_step_deg: f64) -> Ring {
    crate::vector::open_ring(linearize_curve(curve, max_angle_step_deg))
}

/// Linearises a [`Surface`] into `(exterior, interiors)` linear rings.
pub fn linearize_surface(surface: &Surface, max_angle_step_deg: f64) -> (Ring, Vec<Ring>) {
    match surface {
        Surface::Polygon { exterior, interiors } => (exterior.clone(), interiors.clone()),
        Surface::CurvePolygon { exterior, interiors } => (
            linearize_curve_ring(exterior, max_angle_step_deg),
            interiors.iter().map(|r| linearize_curve_ring(r, max_angle_step_deg)).collect(),
        ),
    }
}

/// Converts any [`Geometry`] into its linear OGC Simple Features equivalent, matching GDAL's
/// `OGRGeometry::getLinearGeometry` / `set-geom-type --linear`.
pub fn to_linear(geometry: &Geometry, max_angle_step_deg: f64) -> Geometry {
    match geometry {
        Geometry::Point(_)
        | Geometry::LineString(_)
        | Geometry::Polygon { .. }
        | Geometry::MultiPoint(_)
        | Geometry::MultiLineString(_)
        | Geometry::MultiPolygon(_) => geometry.clone(),
        Geometry::GeometryCollection(gs) => Geometry::GeometryCollection(gs.iter().map(|g| to_linear(g, max_angle_step_deg)).collect()),
        Geometry::CircularString(cs) => Geometry::LineString(linearize_circular_string(cs, max_angle_step_deg)),
        Geometry::CompoundCurve(segs) => Geometry::LineString(linearize_compound_curve(segs, max_angle_step_deg)),
        Geometry::CurvePolygon { exterior, interiors } => Geometry::Polygon {
            exterior: linearize_curve_ring(exterior, max_angle_step_deg),
            interiors: interiors.iter().map(|r| linearize_curve_ring(r, max_angle_step_deg)).collect(),
        },
        Geometry::MultiCurve(curves) => Geometry::MultiLineString(curves.iter().map(|c| linearize_curve(c, max_angle_step_deg)).collect()),
        Geometry::MultiSurface(surfaces) => {
            Geometry::MultiPolygon(surfaces.iter().map(|s| linearize_surface(s, max_angle_step_deg)).collect())
        }
    }
}

/// Converts a linear `Ring` into a closed `Curve::LineString` suitable for a `CurvePolygon`.
pub fn ring_to_closed_curve(ring: &Ring) -> Curve {
    if ring.0.is_empty() {
        return Curve::LineString(Vec::new());
    }
    let mut coords = ring.0.clone();
    if crate::vector::ring_needs_closing(&coords) {
        coords.push(coords[0].clone());
    }
    Curve::LineString(coords)
}

/// Promotes a linear [`Geometry`] to its curved counterpart, matching GDAL's
/// `gdal vector set-geom-type --curve`:
/// - `LineString` -> `CompoundCurve([LineString])`
/// - `Polygon` -> `CurvePolygon`
/// - `MultiLineString` -> `MultiCurve`
/// - `MultiPolygon` -> `MultiSurface`
/// - Points and already-curved geometries remain unchanged; `GeometryCollection` converts recursively.
pub fn to_curve(geometry: &Geometry) -> Geometry {
    match geometry {
        Geometry::Point(_)
        | Geometry::MultiPoint(_)
        | Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => geometry.clone(),
        Geometry::LineString(cs) => {
            if cs.is_empty() {
                Geometry::CompoundCurve(Vec::new())
            } else {
                Geometry::CompoundCurve(vec![CurveSegment::LineString(cs.clone())])
            }
        }
        Geometry::Polygon { exterior, interiors } => Geometry::CurvePolygon {
            exterior: ring_to_closed_curve(exterior),
            interiors: interiors.iter().map(ring_to_closed_curve).collect(),
        },
        Geometry::MultiLineString(lines) => Geometry::MultiCurve(lines.iter().cloned().map(Curve::LineString).collect()),
        Geometry::MultiPolygon(polys) => {
            Geometry::MultiSurface(polys.iter().map(|(e, hs)| Surface::Polygon { exterior: e.clone(), interiors: hs.clone() }).collect())
        }
        Geometry::GeometryCollection(gs) => Geometry::GeometryCollection(gs.iter().map(to_curve).collect()),
    }
}

/// Builds a 5-point `CircularString` representing a full circle from center `(cx, cy, z)` and
/// `radius`, matching GDAL's GML `CircleByCenterPoint` conversion (west, north, east, south, west).
pub fn circle_by_center_point(center: &Coord, radius: f64) -> Vec<Coord> {
    let pt = |x: f64, y: f64| Coord { x, y, z: center.z, m: center.m };
    vec![
        pt(center.x - radius, center.y),
        pt(center.x, center.y + radius),
        pt(center.x + radius, center.y),
        pt(center.x, center.y - radius),
        pt(center.x - radius, center.y),
    ]
}

/// Builds a 3-point `CircularString` from center, radius, and start/end angles in radians,
/// matching GDAL 3.13.3's GML `ArcByCenterPoint` conversion (`gml2ogrgeometry.cpp`):
/// the arc sweeps linearly from `start_rad` to `end_rad` (counter-clockwise when
/// `end_rad > start_rad`, clockwise when `end_rad < start_rad`; arcs crossing 0° use
/// continuous angles such as `-10°` to `10°` or `350°` to `370°`).
pub fn arc_by_center_point(center: &Coord, radius: f64, start_rad: f64, end_rad: f64) -> Vec<Coord> {
    let mid_rad = 0.5 * (start_rad + end_rad);
    let pt = |a: f64| Coord { x: center.x + radius * a.cos(), y: center.y + radius * a.sin(), z: center.z, m: center.m };
    vec![pt(start_rad), pt(mid_rad), pt(end_rad)]
}

/// Converts a 3-point `gml:Circle (p0, p1, p2)` into a 5-point closed `CircularString`
/// `(p0, p1, p2, p3, p0)` where `p3` is the midpoint of the closing arc from `p2` back to `p0`,
/// closing the circle (matching GDAL's `gml:Circle` parser).
pub fn circle_from_three_points(p0: &Coord, p1: &Coord, p2: &Coord) -> Vec<Coord> {
    // If p0 and p2 already coincide in XY, (p0, p1, p2) is already a closed 3-point full circle.
    if (p0.x - p2.x).abs() <= 1e-12 && (p0.y - p2.y).abs() <= 1e-12 {
        return vec![p0.clone(), p1.clone(), p2.clone()];
    }
    let Some(arc) = ArcParams::from_three_points(p0, p1, p2) else {
        return vec![p0.clone(), p1.clone(), p2.clone()];
    };
    // Opposite point on the closing arc from p2 back to p0: midpoint of the complementary arc.
    let mid_back = if arc.a2 > arc.a0 { 0.5 * (arc.a2 + (arc.a0 + TAU)) } else { 0.5 * (arc.a2 + (arc.a0 - TAU)) };
    let p3 = Coord { x: arc.cx + arc.radius * mid_back.cos(), y: arc.cy + arc.radius * mid_back.sin(), z: p1.z.or(p0.z), m: p1.m.or(p0.m) };
    vec![p0.clone(), p1.clone(), p2.clone(), p3, p0.clone()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_arc_bbox_catches_cardinal_extrema() {
        // 3/4 circle from (1,0) through (0,1) to (0,-1) sweeps past (-1,0).
        let cs = vec![Coord::xy(1.0, 0.0), Coord::xy(0.0, 1.0), Coord::xy(0.0, -1.0)];
        let bb = circular_string_bbox(&cs).unwrap();
        assert!((bb.min_x - -1.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.max_x - 1.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.min_y - -1.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.max_y - 1.0).abs() < 1e-12, "{bb:?}");

        // 3-point full circle (0,0)-(2,0)-(0,0): center (1,0), radius 1 -> y in [-1, 1].
        let full = vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)];
        let bb = circular_string_bbox(&full).unwrap();
        assert!((bb.min_x - 0.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.max_x - 2.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.min_y - -1.0).abs() < 1e-12, "{bb:?}");
        assert!((bb.max_y - 1.0).abs() < 1e-12, "{bb:?}");
    }

    #[test]
    fn linearize_semicircle_matches_gdal_count_and_radius() {
        let cs = vec![Coord::xyz(0.0, 0.0, 10.0), Coord::xyz(1.0, 1.0, 20.0), Coord::xyz(2.0, 0.0, 30.0)];
        let pts = linearize_circular_string(&cs, DEFAULT_ARC_STEP_DEG);
        // 180 deg / 4 deg = 45 segments => 46 points (matches GDAL 3.13.3).
        assert_eq!(pts.len(), 46);
        assert_eq!(pts.first().unwrap(), &cs[0]);
        assert_eq!(pts.last().unwrap(), &cs[2]);
        for p in &pts {
            let r = (p.x - 1.0).hypot(p.y);
            assert!((r - 1.0).abs() < 1e-12, "radius {r}");
        }
        assert!((pts[1].z.unwrap() - (10.0 + 20.0 / 45.0)).abs() < 1e-12);
        // 3/4 circle (270 deg) => 70 points (matches GDAL 3.13.3).
        let q3 = vec![Coord::xy(1.0, 0.0), Coord::xy(0.0, 1.0), Coord::xy(0.0, -1.0)];
        assert_eq!(linearize_circular_string(&q3, DEFAULT_ARC_STEP_DEG).len(), 70);
    }

    #[test]
    fn full_circle_sweeps_counter_clockwise() {
        let cs = vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)];
        let pts = linearize_circular_string(&cs, DEFAULT_ARC_STEP_DEG);
        assert_eq!(pts.len(), 92);
        // Starts at (0,0), CCW moves toward negative y first (matches GDAL 3.13.3).
        assert!(pts[1].y < 0.0, "{:?}", pts[1]);
    }

    #[test]
    fn arc_by_center_point_matches_gdal_linear_angle_sweep() {
        let c = Coord::xy(0.0, 0.0);
        // (90 deg -> 0 deg): clockwise 90 deg arc through 45 deg.
        let cw = arc_by_center_point(&c, 10.0, 90.0_f64.to_radians(), 0.0);
        assert!((cw[1].x - 10.0 * std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);
        assert!((cw[1].y - 10.0 * std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);
        // (350 deg -> 10 deg): clockwise 340 deg arc through 180 deg = (-10, 0), matching GDAL 3.13.3.
        let wide_cw = arc_by_center_point(&c, 10.0, 350.0_f64.to_radians(), 10.0_f64.to_radians());
        assert!((wide_cw[1].x - -10.0).abs() < 1e-12);
        assert!(wide_cw[1].y.abs() < 1e-12);
        // (-10 deg -> 10 deg): counter-clockwise 20 deg arc through 0 deg = (10, 0).
        let across_zero = arc_by_center_point(&c, 10.0, (-10.0_f64).to_radians(), 10.0_f64.to_radians());
        assert!((across_zero[1].x - 10.0).abs() < 1e-12);
        assert!(across_zero[1].y.abs() < 1e-12);
    }

    #[test]
    fn circular_string_length_validation() {
        assert!(is_valid_circular_string_len(0));
        assert!(!is_valid_circular_string_len(1));
        assert!(!is_valid_circular_string_len(2));
        assert!(is_valid_circular_string_len(3));
        assert!(!is_valid_circular_string_len(4));
        assert!(is_valid_circular_string_len(5));

        // Circle with p0 == p2 in XY stays a clean 3-point full circle rather than appending a zero-length tail.
        let closed = circle_from_three_points(&Coord::xy(0.0, 0.0), &Coord::xy(2.0, 0.0), &Coord::xy(0.0, 0.0));
        assert_eq!(closed.len(), 3);
    }
}
