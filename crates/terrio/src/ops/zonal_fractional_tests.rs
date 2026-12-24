// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The Sutherland–Hodgman coverage this module replaced, kept as a differential oracle.
use super::*;
use crate::vector::Coord;
use geo::BoundingRect;
use rstar::{AABB, RTree, RTreeObject};

/// Per-cell weights may differ from the oracle's by this much (they round differently).
pub(crate) const TOLERANCE: f64 = 1e-10;

#[derive(Clone)]
struct OracleEdge(geo::Line<f64>);
impl RTreeObject for OracleEdge {
    type Envelope = AABB<[f64; 2]>;
    fn envelope(&self) -> Self::Envelope {
        let (a, b) = (self.0.start, self.0.end);
        AABB::from_corners([a.x.min(b.x), a.y.min(b.y)], [a.x.max(b.x), a.y.max(b.y)])
    }
}

/// The former `coverage`: every ring clipped to each row, then to each boundary candidate cell
/// (Sutherland–Hodgman), and scanline parity elsewhere. A dense window of `cols * rows` weights.
pub(crate) fn reference(geometry: &Geometry, col: usize, row: usize, cols: usize, rows: usize) -> Vec<f64> {
    let polygons = match super::super::super::topology::to_geo(geometry) {
        geo::Geometry::Polygon(p) => geo::MultiPolygon(vec![p]),
        geo::Geometry::MultiPolygon(p) => p,
        _ => unreachable!("zonal input was checked"),
    };
    let Some(bounds) = polygons.bounding_rect() else { return vec![0.; cols * rows] };
    let edges = RTree::bulk_load(
        polygons
            .0
            .iter()
            .flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors()))
            .flat_map(|ring| ring.lines().map(OracleEdge))
            .collect(),
    );
    let rings: Vec<Vec<Vec<[f64; 2]>>> = polygons
        .0
        .iter()
        .map(|p| std::iter::once(p.exterior()).chain(p.interiors()).map(|r| r.0.iter().map(|c| [c.x, c.y]).collect()).collect())
        .collect();
    let mut values = vec![0.0; cols * rows];
    let mut boundary = vec![false; cols];
    let mut crossings = Vec::new();
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for y in 0..rows {
        let bottom = -((row + y + 1) as f64);
        let top = bottom + 1.;
        let middle = bottom + 0.5;
        boundary.fill(false);
        crossings.clear();
        let query = AABB::from_corners([bounds.min().x, bottom], [bounds.max().x, top]);
        for edge in edges.locate_in_envelope_intersecting(query) {
            let (a, b) = (edge.0.start, edge.0.end);
            if (a.y > middle) != (b.y > middle) {
                crossings.push(a.x + (middle - a.y) / (b.y - a.y) * (b.x - a.x));
            }
            let (x0, x1) = if a.y == b.y {
                (a.x, b.x)
            } else {
                let t0 = ((bottom - a.y) / (b.y - a.y)).clamp(0., 1.);
                let t1 = ((top - a.y) / (b.y - a.y)).clamp(0., 1.);
                (a.x + t0 * (b.x - a.x), a.x + t1 * (b.x - a.x))
            };
            let start = (x0.min(x1).floor() - col as f64 - 1.).clamp(0., cols as f64) as usize;
            let end = (x0.max(x1).ceil() - col as f64 + 1.).clamp(0., cols as f64) as usize;
            boundary[start..end].fill(true);
        }
        crossings.sort_by(f64::total_cmp);
        let strip: Vec<Vec<Vec<[f64; 2]>>> = if boundary.iter().any(|b| *b) {
            rings
                .iter()
                .map(|polygon| {
                    polygon
                        .iter()
                        .map(|ring| {
                            clip(ring, &mut a, 1, bottom, true);
                            let mut out = Vec::new();
                            clip(&a, &mut out, 1, top, false);
                            out
                        })
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut crossing = 0;
        for x in 0..cols {
            let left = (col + x) as f64;
            while crossing < crossings.len() && crossings[crossing] <= left + 0.5 {
                crossing += 1;
            }
            values[y * cols + x] = if boundary[x] {
                let mut area = 0.;
                for polygon in &strip {
                    for (k, ring) in polygon.iter().enumerate() {
                        clip(ring, &mut a, 0, left, true);
                        clip(&a, &mut b, 0, left + 1., false);
                        let part = shoelace(&b, left, bottom).abs();
                        area += if k == 0 { part } else { -part };
                    }
                }
                area.clamp(0., 1.)
            } else if crossing % 2 == 1 {
                1.
            } else {
                0.
            };
        }
    }
    values
}

/// Sutherland–Hodgman: `ring` clipped to the half-plane `p[axis] >= v` (`keep_above`) or
/// `p[axis] <= v`.
fn clip(ring: &[[f64; 2]], out: &mut Vec<[f64; 2]>, axis: usize, v: f64, keep_above: bool) {
    out.clear();
    let inside = |p: &[f64; 2]| if keep_above { p[axis] >= v } else { p[axis] <= v };
    let Some(mut prev) = ring.last().copied() else { return };
    for &cur in ring {
        if inside(&prev) != inside(&cur) {
            let t = (v - prev[axis]) / (cur[axis] - prev[axis]);
            let mut p = [prev[0] + t * (cur[0] - prev[0]), prev[1] + t * (cur[1] - prev[1])];
            p[axis] = v;
            out.push(p);
        }
        if inside(&cur) {
            out.push(cur);
        }
        prev = cur;
    }
}

/// Signed area of a ring, relative to (`x0`, `y0`).
fn shoelace(ring: &[[f64; 2]], x0: f64, y0: f64) -> f64 {
    let Some(&last) = ring.last() else { return 0. };
    let (mut px, mut py) = (last[0] - x0, last[1] - y0);
    let mut twice = 0.;
    for p in ring {
        let (x, y) = (p[0] - x0, p[1] - y0);
        twice += px * y - x * py;
        (px, py) = (x, y);
    }
    twice / 2.
}

/// The area of `geometry` inside the window, by clipping each ring to it whole.
fn window_area(geometry: &Geometry, col: usize, row: usize, cols: usize, rows: usize) -> f64 {
    let polygons = match super::super::super::topology::to_geo(geometry) {
        geo::Geometry::Polygon(p) => vec![p],
        geo::Geometry::MultiPolygon(p) => p.0,
        _ => unreachable!(),
    };
    let (left, top) = (col as f64, -(row as f64));
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut total = 0.0;
    for p in &polygons {
        for (k, ring) in std::iter::once(p.exterior()).chain(p.interiors()).enumerate() {
            let pts: Vec<[f64; 2]> = ring.0.iter().map(|c| [c.x, c.y]).collect();
            clip(&pts, &mut a, 0, left, true);
            clip(&a, &mut b, 0, left + cols as f64, false);
            clip(&b, &mut a, 1, top - rows as f64, true);
            clip(&a, &mut b, 1, top, false);
            let part = shoelace(&b, left, top).abs();
            total += if k == 0 { part } else { -part };
        }
    }
    total
}

/// The new coverage as a dense window.
pub(crate) fn dense(geometry: &Geometry, col: usize, row: usize, cols: usize, rows: usize) -> Vec<f64> {
    let mut out = vec![0.0; cols * rows];
    let mut last = None;
    coverage(geometry, col, row, cols, rows, |r, c, len, v| {
        assert!(r >= row && r < row + rows && c >= col && c + len <= col + cols, "cell {r}/{c}+{len} outside the window");
        assert!(len == 1 || v == 1.0, "a run of {len} partial cells");
        assert!(v > 0.0 && v <= 1.0, "weight {v} out of range");
        let at = (r - row) * cols + (c - col);
        assert!(last.is_none_or(|l| l <= at), "cells out of order");
        last = Some(at + len);
        out[at..at + len].fill(v);
    })
    .unwrap();
    out
}

/// Checks the new coverage against the oracle cell by cell, and its total against the window
/// area. Returns the largest per-cell and total differences.
pub(crate) fn check(g: &Geometry, (col, row, cols, rows): (usize, usize, usize, usize)) -> (f64, f64) {
    let fast = dense(g, col, row, cols, rows);
    let oracle = reference(g, col, row, cols, rows);
    let mut worst = 0.0f64;
    for (i, (f, o)) in fast.iter().zip(&oracle).enumerate() {
        assert!((0.0..=1.0).contains(f), "cell {i}: weight {f}");
        let d = (f - o).abs();
        assert!(d <= TOLERANCE, "cell {}/{}: {f} != oracle {o} ({d:e})", i % cols, i / cols);
        worst = worst.max(d);
    }
    let area = window_area(g, col, row, cols, rows);
    let sum: f64 = fast.iter().sum();
    let total = (sum - area).abs();
    assert!(total <= TOLERANCE * area.max(1.0), "total {sum} != area {area} ({total:e})");
    (worst, total)
}

fn ring(points: &[(f64, f64)]) -> Vec<Coord> {
    points.iter().map(|&(x, y)| Coord::xy(x, y)).collect()
}

fn rev(points: &[(f64, f64)]) -> Vec<(f64, f64)> {
    points.iter().rev().copied().collect()
}

/// A tiny deterministic generator (xorshift64*).
pub(crate) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next()
    }
}

/// A closed star-shaped ring around (`cx`, `cy`), radii in `r0..r1`, counter-clockwise; with
/// `snap`, vertices land on the cell grid or its half-cells.
pub(crate) fn star(rng: &mut Rng, (cx, cy): (f64, f64), (r0, r1): (f64, f64), n: usize, snap: bool) -> Vec<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = (0..n)
        .map(|i| {
            let t = (i as f64 + rng.range(0.05, 0.95)) / n as f64 * std::f64::consts::TAU;
            let r = rng.range(r0, r1);
            let (x, y) = (cx + r * t.cos(), cy + r * t.sin());
            if snap { ((x * 2.0).round() / 2.0, (y * 2.0).round() / 2.0) } else { (x, y) }
        })
        .collect();
    pts.dedup();
    pts.push(pts[0]);
    pts
}

fn is_valid(g: &Geometry) -> bool {
    super::super::super::topology::require_valid(g, 0).is_ok()
}

/// Whether a polygon of these closed rings is valid: each ring has area, no two of its edges
/// meet but neighbours at their shared vertex, no edge of one ring meets another ring, and the
/// holes lie inside the exterior. Exact orientation tests on the segments alone: the random
/// test filters with this rather than with [`is_valid`], because geo 0.34's validation of some
/// invalid random rings trips a `debug_assert` of its sweep in debug builds.
fn simple_polygon(exterior: &[(f64, f64)], holes: &[Vec<(f64, f64)>]) -> bool {
    use geo::algorithm::kernels::{Kernel, Orientation, RobustKernel};
    type Pt = (f64, f64);
    type Segment = (Pt, Pt);
    let orient = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
        RobustKernel::orient2d(geo::coord! {x: a.0, y: a.1}, geo::coord! {x: b.0, y: b.1}, geo::coord! {x: c.0, y: c.1})
    };
    // `c` on the closed segment `a`-`b`, given that the three are collinear.
    let within = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
        a.0.min(b.0) <= c.0 && c.0 <= a.0.max(b.0) && a.1.min(b.1) <= c.1 && c.1 <= a.1.max(b.1)
    };
    let meet = |(a, b): Segment, (c, d): Segment| {
        let (o1, o2, o3, o4) = (orient(a, b, c), orient(a, b, d), orient(c, d, a), orient(c, d, b));
        let col = Orientation::Collinear;
        (o1 != o2 && o3 != o4 && o1 != col && o2 != col && o3 != col && o4 != col)
            || (o1 == col && within(a, b, c))
            || (o2 == col && within(a, b, d))
            || (o3 == col && within(c, d, a))
            || (o4 == col && within(c, d, b))
    };
    let rings: Vec<&[(f64, f64)]> = std::iter::once(exterior).chain(holes.iter().map(|h| &h[..])).collect();
    let edges: Vec<(usize, usize, Segment)> =
        rings.iter().enumerate().flat_map(|(k, r)| r.windows(2).enumerate().map(move |(i, w)| (k, i, (w[0], w[1])))).collect();
    for r in &rings {
        let n = r.len() - 1;
        if n < 3 || r[0] != r[n] || r.windows(2).any(|w| w[0] == w[1]) || (1..n).all(|i| orient(r[0], r[1], r[i]) == Orientation::Collinear)
        {
            return false;
        }
    }
    for (x, &(k, i, e)) in edges.iter().enumerate() {
        for &(l, j, f) in &edges[x + 1..] {
            let n = rings[k].len() - 1;
            let neighbours = k == l && (j == i + 1 || (i == 0 && j == n - 1));
            if neighbours {
                // They share one vertex: the other end of either must not lie on the other.
                let (shared, e_far, f_far) = if j == i + 1 { (e.1, e.0, f.1) } else { (e.0, e.1, f.0) };
                debug_assert!(shared == f.0 || shared == f.1);
                if (orient(e.0, e.1, f_far) == Orientation::Collinear && within(e.0, e.1, f_far))
                    || (orient(f.0, f.1, e_far) == Orientation::Collinear && within(f.0, f.1, e_far))
                {
                    return false;
                }
            } else if meet(e, f) {
                return false;
            }
        }
    }
    // No ring meets another, so one vertex tells whether a hole is inside the exterior.
    let inside = |p: (f64, f64)| {
        let mut odd = false;
        for w in exterior.windows(2) {
            let (a, b) = (w[0], w[1]);
            if (a.1 > p.1) != (b.1 > p.1) && p.0 < a.0 + (p.1 - a.1) / (b.1 - a.1) * (b.0 - a.0) {
                odd = !odd;
            }
        }
        odd
    };
    holes.iter().all(|h| inside(h[0]))
}

#[test]
fn matches_oracle_and_overlay_on_hand_made_shapes() {
    use geo::{Area, BooleanOps};
    type Shape = (&'static [(f64, f64)], &'static [&'static [(f64, f64)]]);
    let shapes: [Shape; 6] = [
        (&[(-10., -10.), (20., -10.), (20., 20.), (-10., 20.), (-10., -10.)], &[]),
        (&[(0.2, -0.1), (9.7, -9.2), (0.3, -9.4), (0.2, -0.1)], &[]),
        (&[(3.2, -2.1), (3.8, -2.1), (3.8, -2.9), (3.2, -2.9), (3.2, -2.1)], &[]),
        (&[(-1., -3.), (11., -3.), (11., -7.), (-1., -7.), (-1., -3.)], &[]),
        // Concave: a U whose arms and notch share rows and cells.
        (&[(0.3, -0.4), (9.6, -0.2), (9.4, -9.7), (6.2, -9.5), (6.6, -3.3), (3.1, -3.6), (3.4, -9.1), (0.5, -9.8), (0.3, -0.4)], &[]),
        // Clockwise exterior with a hole inside one cell, and one crossing several cells.
        (
            &[(0.5, -0.5), (0.5, -9.5), (9.5, -9.5), (9.5, -0.5), (0.5, -0.5)],
            &[&[(2.2, -2.2), (2.8, -2.2), (2.8, -2.8), (2.2, -2.8), (2.2, -2.2)], &[(4.3, -4.1), (7.7, -5.2), (5.1, -7.9), (4.3, -4.1)]],
        ),
    ];
    for (exterior, holes) in shapes {
        let g = Geometry::polygon(ring(exterior), holes.iter().map(|h| ring(h)).collect());
        check(&g, (0, 0, 10, 10));
        let fast = dense(&g, 0, 0, 10, 10);
        let geo::Geometry::Polygon(p) = super::super::super::topology::to_geo(&g) else { unreachable!() };
        for y in 0..10 {
            for x in 0..10 {
                let cell = geo::Rect::new(geo::Coord { x: x as f64, y: -(y as f64) - 1. }, geo::Coord { x: x as f64 + 1., y: -(y as f64) })
                    .to_polygon();
                let expected = p.intersection(&cell).unsigned_area();
                assert!((fast[y * 10 + x] - expected).abs() < 1e-6, "cell {x}/{y}: {} != {expected}", fast[y * 10 + x]);
            }
        }
    }
}

#[test]
fn ring_orientation_does_not_matter() {
    let ext = [(0.3, -0.2), (7.7, -0.6), (8.2, -7.9), (0.1, -8.4), (0.3, -0.2)];
    let hole = [(2.5, -2.5), (5.5, -2.1), (5.2, -5.6), (2.4, -5.3), (2.5, -2.5)];
    let base = dense(&Geometry::polygon(ring(&ext), vec![ring(&hole)]), 0, 0, 10, 10);
    for (e, h) in [(rev(&ext), hole.to_vec()), (ext.to_vec(), rev(&hole)), (rev(&ext), rev(&hole))] {
        let g = Geometry::polygon(ring(&e), vec![ring(&h)]);
        check(&g, (0, 0, 10, 10));
        let d = dense(&g, 0, 0, 10, 10);
        for (a, b) in base.iter().zip(&d) {
            assert!((a - b).abs() <= 1e-15, "{a} != {b}");
        }
    }
}

#[test]
fn a_ring_whose_area_cancels_to_zero_still_covers() {
    // Measured from its first point, far away, this triangle's area rounds to 0, which made the
    // ring look empty; its orientation comes from a robust predicate instead.
    let far = [(-1e8, 1e8), (0.0, -1.0), (1.0, -2.0), (-1e8, 1e8)];
    let near = [(0.0, -1.0), (1.0, -2.0), (-1e8, 1e8), (0.0, -1.0)];
    let to_geo = |p: &[(f64, f64)]| p.iter().map(|&(x, y)| geo::Coord { x, y }).collect::<Vec<_>>();
    assert_eq!(super::signed_area(&to_geo(&far)), 0.0);
    assert!(super::signed_area(&to_geo(&near)) != 0.0);
    let a = dense(&Geometry::polygon(ring(&far), vec![]), 0, 0, 2, 3);
    let b = dense(&Geometry::polygon(ring(&near), vec![]), 0, 0, 2, 3);
    assert!(a.iter().sum::<f64>() > 0.0);
    assert_eq!(a, b);
}

#[test]
fn grid_aligned_edges_and_vertices() {
    let shapes: Vec<Vec<(f64, f64)>> = vec![
        // On cell boundaries: every weight is exactly 0 or 1.
        vec![(2., -2.), (7., -2.), (7., -6.), (2., -6.), (2., -2.)],
        // An L of grid lines, clockwise.
        vec![(1., -1.), (1., -8.), (8., -8.), (8., -6.), (3., -6.), (3., -1.), (1., -1.)],
        // Half-cell edges: horizontal and vertical edges inside rows and columns.
        vec![(1.5, -1.5), (6.5, -1.5), (6.5, -4.), (4., -4.), (4., -6.5), (1.5, -6.5), (1.5, -1.5)],
        // A staircase, every vertex on a grid corner.
        vec![(0., 0.), (2., 0.), (2., -2.), (4., -2.), (4., -4.), (6., -4.), (6., -6.), (0., -6.), (0., 0.)],
        // Diagonals through cell corners.
        vec![(5., 0.), (10., -5.), (5., -10.), (0., -5.), (5., 0.)],
    ];
    for (i, s) in shapes.iter().enumerate() {
        let g = Geometry::polygon(ring(s), vec![]);
        check(&g, (0, 0, 11, 11));
        if i < 2 {
            assert!(dense(&g, 0, 0, 11, 11).iter().all(|v| *v == 0.0 || *v == 1.0), "shape {i} has a partial cell");
        }
    }
}

#[test]
fn multipolygons_with_holes_and_clipped_windows() {
    let g = Geometry::multi_polygon(vec![
        (
            ring(&[(0.5, -0.5), (6.5, -0.7), (6.2, -6.4), (0.4, -6.1), (0.5, -0.5)]),
            vec![ring(&[(2., -2.), (4.5, -2.2), (3.1, -4.7), (2., -2.)])],
        ),
        (
            ring(&rev(&[(8.1, -1.3), (14.8, -1.1), (14.6, -9.9), (8.2, -9.7), (8.1, -1.3)])),
            vec![ring(&[(10., -3.), (12., -3.), (12., -5.), (10., -5.), (10., -3.)])],
        ),
        (ring(&[(1.2, -8.3), (5.9, -8.1), (3.3, -13.7), (1.2, -8.3)]), vec![]),
    ]);
    assert!(is_valid(&g));
    // The whole, and windows clipping it on every side (a raster smaller than the zone).
    for window in [(0, 0, 16, 15), (3, 0, 8, 15), (0, 4, 16, 5), (9, 2, 3, 3), (14, 9, 2, 6), (0, 0, 1, 1)] {
        check(&g, window);
    }
}

#[test]
fn polygons_surrounding_or_outside_the_window() {
    let big = Geometry::polygon(ring(&[(-100.2, 100.7), (300.1, 99.9), (299.6, -400.3), (-99.8, -401.1), (-100.2, 100.7)]), vec![]);
    check(&big, (10, 10, 7, 5));
    assert!(dense(&big, 10, 10, 7, 5).iter().all(|v| *v == 1.0));
    // Inside a hole that surrounds the window.
    let holed = Geometry::polygon(
        ring(&[(-100., 100.), (300., 100.), (300., -400.), (-100., -400.), (-100., 100.)]),
        vec![ring(&[(0.5, -0.5), (40.5, -0.5), (40.5, -40.5), (0.5, -40.5), (0.5, -0.5)])],
    );
    check(&holed, (10, 10, 7, 5));
    assert!(dense(&holed, 10, 10, 7, 5).iter().all(|v| *v == 0.0));
    let outside = Geometry::polygon(ring(&[(50.2, -1.), (60., -1.), (60., -9.), (50.2, -1.)]), vec![]);
    check(&outside, (0, 0, 10, 10));
    assert!(dense(&outside, 0, 0, 10, 10).iter().all(|v| *v == 0.0));
    let left = Geometry::polygon(ring(&[(-20.2, -1.), (-10., -1.), (-10., -9.), (-20.2, -1.)]), vec![]);
    check(&left, (0, 0, 10, 10));
}

#[test]
fn slivers_corridors_and_degenerate_rings() {
    let shapes = [
        // A sub-pixel sliver triangle and one 1e-9 wide.
        vec![(3.1, -3.1), (3.2, -3.1), (3.15, -3.12), (3.1, -3.1)],
        vec![(0.5, -0.5), (9.5, -9.5), (9.5 + 1e-9, -9.5), (0.5, -0.5)],
        // A long diagonal corridor, 0.3 cells wide: huge aspect ratio.
        vec![(0.2, -0.1), (0.5, -0.1), (199.8, -199.7), (199.5, -199.7), (0.2, -0.1)],
        // A thin horizontal strip inside one row, and a thin vertical one inside one column.
        vec![(0.3, -4.4), (19.7, -4.4), (19.7, -4.45), (0.3, -4.45), (0.3, -4.4)],
        vec![(7.4, -0.3), (7.45, -0.3), (7.45, -19.7), (7.4, -19.7), (7.4, -0.3)],
    ];
    for s in &shapes {
        let g = Geometry::polygon(ring(s), vec![]);
        check(&g, (0, 0, 201, 201));
    }
    // C1: rings with no area (refused by validation) cover nothing, as they did.
    for s in [
        vec![(1., -1.), (5., -5.), (1., -1.)],
        vec![(1., -1.), (5., -5.), (3., -3.), (1., -1.)],
        vec![(2., -2.), (2., -2.), (2., -2.), (2., -2.)],
    ] {
        let g = Geometry::polygon(ring(&s), vec![]);
        assert!(!is_valid(&g));
        assert!(dense(&g, 0, 0, 8, 8).iter().all(|v| *v == 0.0));
        assert!(reference(&g, 0, 0, 8, 8).iter().all(|v| *v == 0.0));
    }
    // Empty windows emit nothing.
    let g = Geometry::polygon(ring(&shapes[2]), vec![]);
    coverage(&g, 0, 0, 0, 5, |_, _, _, _| panic!("no cells")).unwrap();
    coverage(&g, 0, 0, 5, 0, |_, _, _, _| panic!("no cells")).unwrap();
}

#[test]
fn negative_zero_coordinates_cover_as_zero() {
    let pos = Geometry::polygon(ring(&[(0., 0.), (3.5, 0.), (3.5, -2.5), (0., -2.5), (0., 0.)]), vec![]);
    let neg = Geometry::polygon(ring(&[(-0., -0.), (3.5, -0.), (3.5, -2.5), (-0., -2.5), (-0., -0.)]), vec![]);
    check(&neg, (0, 0, 5, 5));
    assert_eq!(dense(&pos, 0, 0, 5, 5), dense(&neg, 0, 0, 5, 5));
}

#[test]
fn self_intersecting_rings_and_overlapping_parts_are_refused_before_coverage() {
    // A bowtie (its lobes wind opposite ways) and overlapping MultiPolygon parts (whose winding
    // integral would exceed 1) are invalid: fractional zones are validated first, so coverage
    // never sees them.
    let bowtie = Geometry::polygon(ring(&[(1., -1.), (5., -5.), (5., -1.), (1., -5.), (1., -1.)]), vec![]);
    assert!(!is_valid(&bowtie));
    let overlapping = Geometry::multi_polygon(vec![
        (ring(&[(0., 0.), (3., 0.), (3., -3.), (0., -3.), (0., 0.)]), vec![]),
        (ring(&[(1., -1.), (4., -1.), (4., -4.), (1., -4.), (1., -1.)]), vec![]),
    ]);
    assert!(!is_valid(&overlapping));
}

#[test]
fn random_valid_polygons_match_the_oracle() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut worst, mut worst_total, mut tested) = (0.0f64, 0.0f64, 0);
    for case in 0..400 {
        let snap = case % 4 == 0;
        let c = (rng.range(5.0, 35.0), -rng.range(5.0, 35.0));
        let r1 = rng.range(1.0, 25.0);
        let r0 = r1 * rng.range(0.3, 0.9);
        let n = 3 + (rng.next() * 60.0) as usize;
        let mut ext = star(&mut rng, c, (r0, r1), n, snap);
        if case % 2 == 1 {
            ext.reverse();
        }
        let mut holes = Vec::new();
        if case % 3 == 0 && r0 > 2.0 {
            let mut h = star(&mut rng, c, (r0 * 0.2, r0 * 0.7), 3 + case % 9, false);
            if case % 5 == 0 {
                h.reverse();
            }
            holes.push(h);
        }
        if !simple_polygon(&ext, &holes) {
            continue;
        }
        let g = Geometry::polygon(ring(&ext), holes.iter().map(|h| ring(h)).collect());
        // In release builds, where geo's sweep has no debug assertions, the validation zonal
        // applies agrees.
        #[cfg(not(debug_assertions))]
        assert!(is_valid(&g), "case {case}");
        // Whole windows and ones cropping the polygon.
        let window = if case % 3 == 1 { (10, 8, 25, 20) } else { (0, 0, 70, 70) };
        let (w, t) = check(&g, window);
        worst = worst.max(w);
        worst_total = worst_total.max(t);
        tested += 1;
    }
    assert!(tested > 300, "only {tested} valid polygons");
    println!("{tested} random polygons: worst cell difference {worst:e}, worst total {worst_total:e}");
}

/// The cells `coverage` emits, as given.
fn emitted(g: &Geometry, (col, row, cols, rows): (usize, usize, usize, usize)) -> Vec<(usize, usize, usize, f64)> {
    let mut out = Vec::new();
    coverage(g, col, row, cols, rows, |r, c, len, v| out.push((r, c, len, v))).unwrap();
    out
}

#[test]
fn edges_ending_on_a_column_boundary_leave_the_next_cell_alone() {
    // Strictly left of x = 5: cell 5 is outside, exactly, not a ulp of carried rounding.
    let vertical = [(0.13, -0.1034), (4.87, -0.8974), (5.0, -0.8974), (5.0, -0.1034), (0.13, -0.1034)];
    let horizontal = [(0.13, -0.0203), (2.71, -0.1542), (5.0, -0.1542), (4.31, -0.0203), (0.13, -0.0203)];
    for points in [&vertical[..], &horizontal[..]] {
        for p in [points.to_vec(), rev(points)] {
            let g = Geometry::polygon(ring(&p), vec![]);
            assert!(is_valid(&g));
            check(&g, (0, 0, 8, 1));
            let cells = emitted(&g, (0, 0, 8, 1));
            assert!(cells.iter().all(|&(_, c, _, _)| c < 5), "{cells:?}");
        }
    }
    // The same polygon as a hole: cells 5 to 9 are one run of exactly 1.
    let g = Geometry::polygon(ring(&[(0., 0.), (10., 0.), (10., -1.), (0., -1.), (0., 0.)]), vec![ring(&vertical)]);
    assert!(is_valid(&g));
    check(&g, (0, 0, 10, 1));
    let cells = emitted(&g, (0, 0, 10, 1));
    assert_eq!(cells.last(), Some(&(0, 5, 5, 1.0)), "{cells:?}");
    assert!(cells[..cells.len() - 1].iter().all(|&(_, c, len, v)| c < 5 && len == 1 && v < 1.0), "{cells:?}");
}

#[test]
fn diagonals_through_lattice_points_leave_no_dust() {
    for n in [49usize, 51, 97] {
        let nf = n as f64;
        for p in [vec![(0., 0.), (nf, -nf), (nf, 0.), (0., 0.)], rev(&[(0., 0.), (nf, -nf), (nf, 0.), (0., 0.)])] {
            let g = Geometry::polygon(ring(&p), vec![]);
            check(&g, (0, 0, n, n));
            let d = dense(&g, 0, 0, n, n);
            for r in 0..n {
                for c in 0..n {
                    let v = d[r * n + c];
                    match c.cmp(&r) {
                        std::cmp::Ordering::Less => assert_eq!(v, 0.0, "n {n}: cell {r}/{c}"),
                        std::cmp::Ordering::Equal => assert_eq!(v, 0.5, "n {n}: cell {r}/{c}"),
                        std::cmp::Ordering::Greater => assert_eq!(v, 1.0, "n {n}: cell {r}/{c}"),
                    }
                }
            }
        }
    }
}

#[test]
fn rows_far_from_the_origin_keep_their_precision() {
    // Dyadic coordinates, exact on either row: the shifted polygon is the same polygon.
    let points = [(0.375, -0.25), (13.625, -3.125), (9.0625, -17.5), (1.75, -11.875), (0.375, -0.25)];
    let near = Geometry::polygon(ring(&points), vec![]);
    let row = 10_000_000usize;
    let shifted: Vec<(f64, f64)> = points.iter().map(|&(x, y)| (x, y - row as f64)).collect();
    let far = Geometry::polygon(ring(&shifted), vec![]);
    let (a, b) = (dense(&near, 0, 0, 16, 20), dense(&far, 0, row, 16, 20));
    for (i, (a, b)) in a.iter().zip(&b).enumerate() {
        assert!((a - b).abs() <= 1e-13, "cell {i}: {a} != {b}");
    }
    let total: f64 = b.iter().sum();
    let area = window_area(&near, 0, 0, 16, 20);
    assert!((total - area).abs() <= 1e-12, "{total} != {area}");
}

#[test]
fn stamps_of_tall_windows_and_rows_too_wide_to_hold() {
    // A 32-bit usize would wrap `2 * (y + 1) + 1` from row 2^31 - 1 on: in 64 bits each row's
    // stamps stay above every earlier row's, up to the grid's u32::MAX rows.
    let last = u32::MAX as usize - 1;
    for y in [0, (1usize << 31) - 2, (1 << 31) - 1, 1 << 31, last - 1, last] {
        let (step, partial) = stamps(y);
        assert_eq!((step, partial), (2 * (y as u64 + 1), 2 * (y as u64 + 1) + 1));
        if y > 0 {
            assert!(step > stamps(y - 1).1, "row {y}");
        }
    }
    // A row whose working cells cannot be held is an error, not an aborted process.
    let g = Geometry::polygon(ring(&[(0.5, -0.5), (3.5, -0.5), (3.5, -2.5), (0.5, -0.5)]), vec![]);
    for cols in [usize::MAX, usize::MAX / 8 + 1] {
        let e = coverage(&g, 0, 0, cols, 3, |_, _, _, _| panic!("no cells")).unwrap_err();
        assert!(matches!(e, Error::ResourceLimit(_)), "{e}");
    }
}

#[test]
fn dense_ring_corner_touch_leaves_no_dust() {
    // A dense jagged boundary across 2,000 consecutive touched cells on row 1000 accumulates more
    // than 4 * EPSILON of rounding error in the running sum before reaching a diagonal edge
    // through the lattice corner (2000, -1001). Clipping that diagonal overshoots x = 2000 by
    // 2 ulps into cell 2000 (marking it partial with true coverage 0): the row-scaled snap
    // threshold must drop the residue so cell 2000 is not emitted.
    let row = 1000usize;
    let bottom = -((row + 1) as f64);
    let a = (1999.7318031181533, -1000.9691578243445);
    let b = (2001.5715636262494, -1001.1807270878048);
    // Confirm the diagonal's strip clip genuinely steps into column 2000.
    let (ay, by) = (a.1 - bottom, b.1 - bottom);
    assert!(b.0 + (0.0 - by) * (a.0 - b.0) / (ay - by) > 2000.0);
    let mut rng = Rng(14);
    let mut pts = vec![(0.05, bottom - 1.5), b, a];
    for i in (1..=1995).rev() {
        for sub in [0.85, 0.55, 0.25] {
            pts.push((i as f64 + sub, bottom + rng.range(0.001, 0.999)));
        }
    }
    pts.push((0.05, bottom + 0.5));
    pts.push(pts[0]);
    let g = Geometry::polygon(ring(&pts), vec![]);
    assert!(is_valid(&g));
    let cells = emitted(&g, (0, row, 2006, 1));
    assert!(cells.iter().all(|&(_, c, len, _)| c + len <= 2000), "outside cell emitted: {:?}", cells.last());
}
