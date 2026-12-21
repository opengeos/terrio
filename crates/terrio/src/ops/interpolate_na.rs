// SPDX-FileCopyrightText: Copyright (C)  Pauli Virtanen, 2010.
// SPDX-FileCopyrightText: Copyright (c) 2001-2002 Enthought, Inc. 2003, SciPy Developers.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// The gradient estimation and the Clough-Tocher interpolant are derived from (translated to Rust
// and modified):
//   SciPy 1.18.1: scipy/interpolate/_interpnd.pyx

//! Fills the missing pixels of a raster by interpolating all the others: the nearest one, a linear
//! interpolation over their Delaunay triangulation, or a cubic (C¹) one, as
//! `scipy.interpolate.griddata` does for rioxarray's `interpolate_na`.
//!
//! Pixels are placed at the coordinates of their column and row, which may be unevenly spaced.
//! Unlike [`fill_nodata`](super::fill_nodata), there is no search distance.
//!
//! Points of a grid are often cocircular or equidistant, where the Delaunay triangulation and the
//! nearest point are not unique: SciPy's choice depends on rounding (and on qhull), so results can
//! differ from its there. Here, [`nearest_valid`] takes the leftmost, then the uppermost of
//! equidistant pixels; [`interpolate`] makes no promise on the triangles it chooses. Evenly spaced
//! coordinates are replaced by exact multiples of the pixel size, so that a raster's origin does
//! not change the result.

use crate::{Error, Result};
use spade::handles::{FixedVertexHandle, InnerTag};
use spade::{HasPosition, Point2, PositionInTriangulation, Triangulation as _};

/// The interpolation of [`interpolate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScatteredMethod {
    /// Linear in each triangle of the Delaunay triangulation.
    Linear,
    /// A Clough-Tocher interpolant, continuously differentiable, with gradients at the points that
    /// approximately minimize its curvature.
    Cubic,
}

/// How far from the cells to fill points are kept to estimate gradients, in cells. A point's
/// influence on the gradients falls about fourfold per cell, below the iteration's tolerance here.
const GRADIENT_MARGIN: usize = 16;
/// SciPy's stop tolerance and maximum number of iterations for the gradients.
const GRADIENT_TOLERANCE: f64 = 1e-6;
const GRADIENT_ITERATIONS: usize = 400;

/// Checks the sizes, and returns the pixels' positions along x and y, increasing from 0.
///
/// Reversing an axis, moving the origin and scaling both axes alike change neither the
/// triangulation nor the nearest points: evenly spaced axes are counted in pixel heights, which
/// makes the positions of square pixels exact integers.
fn positions(x: &[f64], y: &[f64], len: usize) -> Result<(Vec<f64>, Vec<f64>)> {
    if x.len().checked_mul(y.len()) != Some(len) {
        return Err(Error::InvalidArgument("the array's size differs from its coordinates'".into()));
    }
    if x.len().max(y.len()) > u32::MAX as usize {
        return Err(Error::InvalidArgument("the array has too many rows or columns".into()));
    }
    for axis in [x, y] {
        let increasing = axis.windows(2).all(|p| p[0] < p[1]);
        if axis.iter().any(|v| !v.is_finite()) || !(increasing || axis.windows(2).all(|p| p[0] > p[1])) {
            return Err(Error::InvalidArgument("interpolation needs finite, strictly increasing or decreasing coordinates".into()));
        }
    }
    // The spacing of an evenly spaced axis; `Some(None)` for a single coordinate.
    let step = |axis: &[f64]| -> Option<Option<f64>> {
        let n = axis.len();
        if n < 2 {
            return Some(None);
        }
        let step = (axis[n - 1] - axis[0]) / (n - 1) as f64;
        axis.iter().enumerate().all(|(i, v)| (v - (axis[0] + i as f64 * step)).abs() <= 1e-6 * step.abs()).then_some(Some(step.abs()))
    };
    if let (Some(dx), Some(dy)) = (step(x), step(y)) {
        let ratio = dx.unwrap_or(1.0) / dy.or(dx).unwrap_or(1.0);
        let ratio = if (ratio - 1.0).abs() < 1e-9 || dx.is_none() { 1.0 } else { ratio };
        return Ok(((0..x.len()).map(|i| i as f64 * ratio).collect(), (0..y.len()).map(|i| i as f64).collect()));
    }
    let raw = |axis: &[f64]| axis.iter().map(|v| (v - axis[0]).abs()).collect();
    Ok((raw(x), raw(y)))
}

/// The index of the nearest valid pixel of each pixel (row by row): its own when it is valid, or
/// when none is.
///
/// `valid` has a row per `y` and a column per `x`.
///
/// # Errors
///
/// When the sizes differ, or the coordinates are not finite and strictly monotonic.
pub fn nearest_valid(valid: &[bool], x: &[f64], y: &[f64]) -> Result<Vec<usize>> {
    let (px, py) = positions(x, y, valid.len())?;
    let (w, h) = (px.len(), py.len());
    let mut out: Vec<usize> = (0..valid.len()).collect();
    if !valid.contains(&true) || !valid.contains(&false) {
        return Ok(out);
    }
    // The nearest valid row of each pixel's column, above it and then on both sides.
    const NONE: u32 = u32::MAX;
    let mut rows = vec![NONE; valid.len()];
    for i in 0..h {
        let (before, row) = rows.split_at_mut(i * w);
        for j in 0..w {
            row[j] = if valid[i * w + j] {
                i as u32
            } else if i > 0 {
                before[(i - 1) * w + j]
            } else {
                NONE
            };
        }
    }
    let mut below = vec![NONE; w];
    for i in (0..h).rev() {
        for j in 0..w {
            let k = i * w + j;
            if valid[k] {
                below[j] = i as u32;
            } else if below[j] != NONE && (rows[k] == NONE || py[below[j] as usize] - py[i] < py[i] - py[rows[k] as usize]) {
                rows[k] = below[j];
            }
        }
    }
    // Then the nearest of the columns' candidates. The leftmost nearest column never moves left
    // from a pixel to the next, so the one of the middle pixel bounds the search of the others.
    crate::par::chunks_mut_coarse(&mut out, w, |i, out| {
        let valid = &valid[i * w..][..w];
        let missing: Vec<usize> = (0..w).filter(|&j| !valid[j]).collect();
        if missing.is_empty() {
            return;
        }
        let candidates: Vec<(f64, f64, usize)> = (0..w)
            .filter(|&j| rows[i * w + j] != NONE)
            .map(|j| {
                let row = rows[i * w + j] as usize;
                let dy = py[row] - py[i];
                (px[j], dy * dy, row * w + j)
            })
            .collect();
        let mut stack = vec![(0, missing.len(), 0, candidates.len() - 1)];
        while let Some((from, to, first, last)) = stack.pop() {
            if from == to {
                continue;
            }
            let middle = from.midpoint(to);
            let at = px[missing[middle]];
            let (mut best, mut distance) = (first, f64::INFINITY);
            for (c, &(x, dy2, _)) in candidates[first..=last].iter().enumerate() {
                let d = (x - at) * (x - at) + dy2;
                if d < distance {
                    (best, distance) = (first + c, d);
                }
            }
            out[missing[middle]] = candidates[best].2;
            stack.push((from, middle, first, best));
            stack.push((middle + 1, to, best, last));
        }
    });
    Ok(out)
}

/// Replaces the pixels of `values` that are not `valid` with the interpolation of the valid ones,
/// or with `fill` outside their convex hull (everywhere, when the valid pixels are all on a line).
///
/// `values` and `valid` have a row per `y` and a column per `x`.
///
/// # Errors
///
/// When the sizes differ, or the coordinates are not finite and strictly monotonic.
pub fn interpolate(values: &mut [f64], valid: &[bool], x: &[f64], y: &[f64], method: ScatteredMethod, fill: f64) -> Result<()> {
    let margin = match method {
        ScatteredMethod::Linear => 0,
        ScatteredMethod::Cubic => GRADIENT_MARGIN,
    };
    interpolate_with_margin(values, valid, x, y, method, fill, margin)
}

/// [`interpolate`], keeping the points at most `margin` cells away from those to fill.
fn interpolate_with_margin(
    values: &mut [f64],
    valid: &[bool],
    x: &[f64],
    y: &[f64],
    method: ScatteredMethod,
    fill: f64,
    margin: usize,
) -> Result<()> {
    let (px, py) = positions(x, y, valid.len())?;
    if values.len() != valid.len() {
        return Err(Error::InvalidArgument("the values' size differs from the mask's".into()));
    }
    if !valid.contains(&false) {
        return Ok(());
    }
    let w = px.len();
    let keep = kept_points(valid, w, py.len(), margin);
    let points = (0..valid.len()).filter(|&k| keep[k]).map(|k| (px[k % w], py[k / w], values[k])).collect();
    drop(keep);
    let surface = Surface::new(points, method)?;
    crate::par::chunks_mut_coarse(values, w, |i, row| {
        let mut hint = None;
        for (j, v) in row.iter_mut().enumerate() {
            if !valid[i * w + j] {
                *v = surface.at(px[j], py[i], &mut hint).unwrap_or(fill);
            }
        }
    });
    Ok(())
}

/// The valid pixels the interpolation needs.
///
/// Take the cells whose corners are four neighbouring pixels. No pixel lies inside the circle
/// around a cell, so a cell with four valid corners is always two triangles of the Delaunay
/// triangulation (or can be, when more points are on the circle). The triangles that cover missing
/// pixels are thus made of corners of the other cells only, and triangulating those corners alone
/// gives the same triangles. Gradients depend on more points: those up to `margin` cells further.
fn kept_points(valid: &[bool], w: usize, h: usize, margin: usize) -> Vec<bool> {
    if w < 2 || h < 2 {
        return valid.to_vec();
    }
    // Pixels within one cell of a missing one, in both directions, then `margin` further.
    let reach = margin + 1;
    let mut across = vec![false; valid.len()];
    crate::par::chunks_mut(&mut across, w, |i, row| {
        // The first pixel of the row not marked yet.
        let mut next = 0;
        for j in (0..w).filter(|&j| !valid[i * w + j]) {
            let end = (j + reach + 1).min(w);
            row[next.max(j.saturating_sub(reach)).min(end)..end].fill(true);
            next = end;
        }
    });
    // `left` is the number of rows still to mark in each column, after the last one seen.
    let mut keep = vec![false; valid.len()];
    for down in [true, false] {
        let mut left = vec![0usize; w];
        for i in 0..h {
            let i = if down { i } else { h - 1 - i };
            for (j, left) in left.iter_mut().enumerate() {
                let k = i * w + j;
                *left = if across[k] { reach + 1 } else { *left };
                if *left > 0 {
                    *left -= 1;
                    keep[k] = valid[k];
                }
            }
        }
    }
    keep
}

/// A point to interpolate, with its value and (for the cubic method) gradient.
struct Vertex {
    at: Point2<f64>,
    value: f64,
    gradient: [f64; 2],
}

impl HasPosition for Vertex {
    type Scalar = f64;
    fn position(&self) -> Point2<f64> {
        self.at
    }
}

type Delaunay = spade::DelaunayTriangulation<Vertex>;
type Face<'a> = spade::handles::FaceHandle<'a, InnerTag, Vertex, (), (), ()>;

/// An interpolant of scattered points.
struct Surface {
    triangulation: Delaunay,
    method: ScatteredMethod,
}

impl Surface {
    /// From `(x, y, value)` points.
    fn new(points: Vec<(f64, f64, f64)>, method: ScatteredMethod) -> Result<Self> {
        let vertices = points.into_iter().map(|(x, y, value)| Vertex { at: Point2::new(x, y), value, gradient: [0.0; 2] }).collect();
        let mut triangulation =
            Delaunay::bulk_load(vertices).map_err(|e| Error::InvalidArgument(format!("the coordinates cannot be triangulated: {e}")))?;
        if method == ScatteredMethod::Cubic {
            estimate_gradients(&mut triangulation);
        }
        Ok(Self { triangulation, method })
    }

    /// The value at a point, or `None` outside the points' convex hull. `hint` is a vertex near
    /// the last point asked for, where the search starts.
    fn at(&self, x: f64, y: f64, hint: &mut Option<FixedVertexHandle>) -> Option<f64> {
        let t = &self.triangulation;
        if t.num_inner_faces() == 0 {
            return None;
        }
        let at = Point2::new(x, y);
        let start = hint.unwrap_or_else(|| FixedVertexHandle::from_index(0));
        let face = match t.locate_with_hint(at, start) {
            PositionInTriangulation::OnVertex(v) => {
                *hint = Some(v);
                return Some(t.vertex(v).data().value);
            }
            PositionInTriangulation::OnFace(f) => t.face(f),
            PositionInTriangulation::OnEdge(e) => {
                let e = t.directed_edge(e);
                e.face().as_inner().or_else(|| e.rev().face().as_inner())?
            }
            PositionInTriangulation::OutsideOfConvexHull(e) => {
                *hint = Some(t.directed_edge(e).from().fix());
                return None;
            }
            PositionInTriangulation::NoTriangulation => return None,
        };
        *hint = Some(face.vertices()[0].fix());
        let b = face.barycentric_interpolation(at);
        Some(match self.method {
            ScatteredMethod::Linear => face.vertices().iter().zip(b).map(|(v, b)| b * v.data().value).sum(),
            ScatteredMethod::Cubic => clough_tocher(face, b),
        })
    }
}

/// Sets the gradients at the vertices with SciPy's `_estimate_gradients_2d_global`: the
/// approximate curvature minimization of Nielson (1983) and Renka and Cline (1984).
///
/// For each vertex V in turn, the gradient minimizes the sum over V's edges E of `∫_E |W''|²`,
/// where W is the interpolant along the edge, from the current gradients at the other vertices.
fn estimate_gradients(t: &mut Delaunay) {
    if t.num_inner_faces() == 0 {
        return;
    }
    let points: Vec<(f64, f64, f64)> = t.vertices().map(|v| (v.data().at.x, v.data().at.y, v.data().value)).collect();
    let mut starts = Vec::with_capacity(points.len() + 1);
    let mut neighbours: Vec<u32> = Vec::with_capacity(t.num_directed_edges());
    starts.push(0);
    for v in t.vertices() {
        neighbours.extend(v.out_edges().map(|e| e.to().index() as u32));
        starts.push(neighbours.len());
    }
    let mut gradients = vec![[0.0f64; 2]; points.len()];
    let mut converged = false;
    for _ in 0..GRADIENT_ITERATIONS {
        let mut error = 0.0f64;
        for (i, &(x, y, f1)) in points.iter().enumerate() {
            let (mut q, mut s) = ([0.0; 3], [0.0; 2]);
            for &n in &neighbours[starts[i]..starts[i + 1]] {
                let (x2, y2, f2) = points[n as usize];
                let (ex, ey) = (x2 - x, y2 - y);
                let length = (ex * ex + ey * ey).sqrt();
                let l3 = length * length * length;
                let g = gradients[n as usize];
                let df2 = -ex * g[0] - ey * g[1];
                q[0] += 4.0 * ex * ex / l3;
                q[1] += 4.0 * ex * ey / l3;
                q[2] += 4.0 * ey * ey / l3;
                let b = (6.0 * (f1 - f2) - 2.0 * df2) / l3;
                s[0] += b * ex;
                s[1] += b * ey;
            }
            let det = q[0] * q[2] - q[1] * q[1];
            let new = [-(q[2] * s[0] - q[1] * s[1]) / det, -(q[0] * s[1] - q[1] * s[0]) / det];
            let old = std::mem::replace(&mut gradients[i], new);
            let change = (old[0] - new[0]).abs().max((old[1] - new[1]).abs());
            error = error.max(change / new[0].abs().max(new[1].abs()).max(1.0));
        }
        if error < GRADIENT_TOLERANCE {
            converged = true;
            break;
        }
    }
    if !converged {
        crate::warnings::warn("cubic interpolation: the gradient estimation did not converge, the results may be inaccurate".into());
    }
    for (i, gradient) in gradients.into_iter().enumerate() {
        t.vertex_data_mut(FixedVertexHandle::from_index(i)).gradient = gradient;
    }
}

/// The Clough-Tocher interpolant of a triangle at barycentric coordinates `b`, as SciPy's
/// `_clough_tocher_2d_single` (Alfeld 1984, Farin 1986), with its affine invariant choice of the
/// direction in which the gradient is linear along an edge: between the centroids of the
/// triangles on both sides.
fn clough_tocher(face: Face<'_>, b: [f64; 3]) -> f64 {
    // edges[i] goes from vertex i to the next.
    let edges = face.adjacent_edges();
    let v = edges.map(|e| e.from());
    let p = v.map(|v| v.data().at);
    let [f1, f2, f3] = v.map(|v| v.data().value);
    let df = v.map(|v| v.data().gradient);
    // The derivative at vertex `i` towards vertex `j`.
    let along = |i: usize, j: usize| df[i][0] * (p[j].x - p[i].x) + df[i][1] * (p[j].y - p[i].y);

    let c3000 = f1;
    let c2100 = along(0, 1) / 3.0 + f1;
    let c2010 = along(0, 2) / 3.0 + f1;
    let c0300 = f2;
    let c1200 = along(1, 0) / 3.0 + f2;
    let c0210 = along(1, 2) / 3.0 + f2;
    let c0030 = f3;
    let c1020 = along(2, 0) / 3.0 + f3;
    let c0120 = along(2, 1) / 3.0 + f3;
    let c2001 = (c2100 + c2010 + c3000) / 3.0;
    let c0201 = (c1200 + c0300 + c0210) / 3.0;
    let c0021 = (c1020 + c0120 + c0030) / 3.0;

    // Per vertex, for the edge opposite to it.
    let g: [f64; 3] = std::array::from_fn(|k| {
        let Some(neighbour) = edges[(k + 1) % 3].rev().face().as_inner() else {
            return -0.5;
        };
        let corners = neighbour.vertices().map(|v| v.data().at);
        let (x, y) = ((corners[0].x + corners[1].x + corners[2].x) / 3.0, (corners[0].y + corners[1].y + corners[2].y) / 3.0);
        let c = face.barycentric_interpolation(Point2::new(x, y));
        let (c1, c2) = (c[(k + 1) % 3], c[(k + 2) % 3]);
        (2.0 * c2 + c1 - 1.0) / (2.0 - 3.0 * c2 - 3.0 * c1)
    });

    let c0111 = (g[0] * (-c0300 + 3.0 * c0210 - 3.0 * c0120 + c0030) + (-c0300 + 2.0 * c0210 - c0120 + c0021 + c0201)) / 2.0;
    let c1011 = (g[1] * (-c0030 + 3.0 * c1020 - 3.0 * c2010 + c3000) + (-c0030 + 2.0 * c1020 - c2010 + c2001 + c0021)) / 2.0;
    let c1101 = (g[2] * (-c3000 + 3.0 * c2100 - 3.0 * c1200 + c0300) + (-c3000 + 2.0 * c2100 - c1200 + c2001 + c0201)) / 2.0;
    let c1002 = (c1101 + c1011 + c2001) / 3.0;
    let c0102 = (c1101 + c0111 + c0201) / 3.0;
    let c0012 = (c1011 + c0111 + c0021) / 3.0;
    let c0003 = (c1002 + c0102 + c0012) / 3.0;

    // Coordinates in one of the three triangles around the centroid: one of b1, b2 and b3 is 0.
    let min = b[0].min(b[1]).min(b[2]);
    let (b1, b2, b3, b4) = (b[0] - min, b[1] - min, b[2] - min, 3.0 * min);
    b1 * b1 * b1 * c3000
        + 3.0 * b1 * b1 * (b2 * c2100 + b3 * c2010 + b4 * c2001)
        + 3.0 * b1 * (b2 * b2 * c1200 + b3 * b3 * c1020 + b4 * b4 * c1002)
        + 6.0 * b4 * (b1 * b2 * c1101 + b1 * b3 * c1011 + b2 * b3 * c0111)
        + b2 * b2 * b2 * c0300
        + 3.0 * b2 * b2 * (b3 * c0210 + b4 * c0201)
        + 3.0 * b2 * (b3 * b3 * c0120 + b4 * b4 * c0102)
        + b3 * b3 * b3 * c0030
        + 3.0 * b3 * b4 * (b3 * c0021 + b4 * c0012)
        + b4 * b4 * b4 * c0003
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic pseudo-random sequence in `[0, 1)`.
    fn random(n: usize, mut seed: u64) -> Vec<f64> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) as f64 / (1u64 << 31) as f64
            })
            .collect()
    }

    fn axis(n: usize, start: f64, step: f64) -> Vec<f64> {
        (0..n).map(|i| start + i as f64 * step).collect()
    }

    /// A mask with scattered missing pixels, two blocks of them and a missing corner.
    fn holes(w: usize, h: usize) -> Vec<bool> {
        let r = random(w * h, 7);
        (0..w * h)
            .map(|k| {
                let (i, j) = (k / w, k % w);
                let block = (8..20).contains(&i) && (5..25).contains(&j) || (30..33).contains(&i) && j > 30 || i + j < 4;
                r[k] > 0.05 && !block
            })
            .collect()
    }

    /// Scattered points, whose triangulation is unique, against SciPy 1.18.1: `griddata(...,
    /// "linear")` and `CloughTocher2DInterpolator(..., tol=1e-13, maxiter=10000)`.
    #[test]
    #[allow(clippy::excessive_precision)]
    fn scattered_points_match_scipy() {
        let points = vec![
            (8.05, 8.08, 10.197),
            (5.15, 2.86, -1.808),
            (0.54, 3.83, 3.172),
            (4.08, 0.45, -2.397),
            (0.49, 9.99, 12.501),
            (6.52, 2.35, 1.317),
            (4.35, 9.74, 7.736),
            (8.98, 8.44, 9.206),
            (3.92, 4.93, 0.594),
            (6.77, 0.61, 1.445),
            (5.56, 2.71, -1.169),
            (8.8, 0.64, 1.8),
            (6.79, 8.7, 9.866),
            (2.27, 8.95, 11.196),
        ];
        let at =
            [(8.72, 0.19), (7.07, 0.01), (5.03, 4.37), (2.03, 3.25), (8.06, 3.16), (1.49, 6.99), (4.49, 7.99), (2.36, 3.2), (30.0, 30.0)];
        let linear: [Option<f64>; 9] = [
            None,
            None,
            Some(0.9150777768476281),
            Some(1.38595649489628),
            Some(4.087774436090225),
            Some(8.106367091855436),
            Some(5.567568846646313),
            Some(1.0423402946987168),
            None,
        ];
        let cubic: [Option<f64>; 9] = [
            None,
            None,
            Some(-0.03695574346987819),
            Some(-0.24352491553378486),
            Some(4.88725002613814),
            Some(8.912067110623678),
            Some(7.175934082779301),
            Some(-0.7665495353722853),
            None,
        ];
        for (method, expected, tolerance) in [(ScatteredMethod::Linear, linear, 1e-12), (ScatteredMethod::Cubic, cubic, 1e-5)] {
            let surface = Surface::new(points.clone(), method).unwrap();
            let mut hint = None;
            for (&(x, y), e) in at.iter().zip(expected) {
                match (surface.at(x, y, &mut hint), e) {
                    (Some(v), Some(e)) => assert!((v - e).abs() < tolerance, "{method:?} at {x}, {y}: {v}, not {e}"),
                    (v, e) => assert_eq!(v, e, "{method:?} at {x}, {y}"),
                }
            }
        }
    }

    #[test]
    fn nearest_is_at_the_smallest_distance() {
        let (w, h) = (41, 37);
        let uneven: Vec<f64> = random(w, 3)
            .iter()
            .scan(0.0, |x, r| {
                Some({
                    *x += 0.1 + r;
                    *x
                })
            })
            .collect();
        for (x, y) in [
            (axis(w, 500_000.1, 30.0), axis(h, 4_000_000.7, -30.0)),
            (axis(w, -100.0, 0.25), axis(h, 40.0, -0.1)),
            (uneven, axis(h, 0.0, 0.7)),
        ] {
            let valid: Vec<bool> = holes(w, h).iter().zip(random(w * h, 11)).map(|(v, r)| *v && r > 0.8).collect();
            let nearest = nearest_valid(&valid, &x, &y).unwrap();
            for k in 0..w * h {
                let distance = |n: usize| (x[n % w] - x[k % w]).hypot(y[n / w] - y[k / w]);
                let smallest = (0..w * h).filter(|&n| valid[n]).map(distance).fold(f64::INFINITY, f64::min);
                assert!(valid[nearest[k]] && distance(nearest[k]) <= smallest * (1.0 + 1e-9), "pixel {k}");
            }
        }
    }

    #[test]
    fn nearest_ties_are_left_then_up() {
        let mut valid = [false, true, false, true, false, true, false, true, false];
        let (x, y) = (axis(3, 0.1, 0.1), axis(3, 1e6, -0.1));
        assert_eq!(nearest_valid(&valid, &x, &y).unwrap(), [3, 1, 1, 3, 3, 5, 3, 7, 7]);
        valid[3] = false;
        assert_eq!(nearest_valid(&valid, &x, &y).unwrap()[4], 1);
        assert_eq!(nearest_valid(&[false; 9], &x, &y).unwrap(), (0..9).collect::<Vec<_>>());
    }

    #[test]
    fn planes_are_kept_inside_the_hull() {
        let (w, h) = (41, 37);
        let (x, y) = (axis(w, 500_000.0, 30.0), axis(h, 4_000_000.0, -20.0));
        let valid = holes(w, h);
        let plane = |k: usize| 0.01 * (x[k % w] - 500_000.0) - 0.02 * (y[k / w] - 4_000_000.0) + 5.0;
        for method in [ScatteredMethod::Linear, ScatteredMethod::Cubic] {
            let mut v: Vec<f64> = (0..w * h).map(|k| if valid[k] { plane(k) } else { f64::NAN }).collect();
            interpolate(&mut v, &valid, &x, &y, method, -9999.0).unwrap();
            // The missing corner is outside the hull, but for its diagonal.
            assert_eq!((v[0], v[1], v[w]), (-9999.0, -9999.0, -9999.0));
            for k in (0..w * h).filter(|k| k / w + k % w >= 4) {
                assert!((v[k] - plane(k)).abs() < 1e-4, "{method:?}, pixel {k}: {} for {}", v[k], plane(k));
            }
        }
    }

    /// The points left out, away from the pixels to fill, do not change what these get.
    #[test]
    fn distant_points_do_not_matter() {
        let (w, h) = (90, 80);
        // Uneven, so that the triangles around the hole are unique.
        let [x, y] = [(w, 21), (h, 22)].map(|(n, seed)| {
            random(n, seed)
                .iter()
                .scan(0.0, |x, r| {
                    *x += 0.5 + r;
                    Some(*x)
                })
                .collect::<Vec<f64>>()
        });
        let valid: Vec<bool> = (0..w * h).map(|k| !((30..42).contains(&(k / w)) && (40..50).contains(&(k % w)))).collect();
        let values: Vec<f64> = random(w * h, 23).iter().map(|r| r * 100.0).collect();
        let fill = |values: &[f64], method, margin| {
            let mut v = values.to_vec();
            interpolate_with_margin(&mut v, &valid, &x, &y, method, f64::NAN, margin).unwrap();
            (0..w * h).filter(|&k| !valid[k]).map(|k| v[k]).collect::<Vec<_>>()
        };
        let worst = |a: Vec<f64>, b: Vec<f64>| a.iter().zip(&b).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
        let linear = worst(fill(&values, ScatteredMethod::Linear, 0), fill(&values, ScatteredMethod::Linear, w));
        assert!(linear < 1e-9, "{linear}");
        // The diagonals of the full cells, which gradients depend on, are not unique: rather than
        // leaving points out, change their values in the same triangulation.
        let kept = kept_points(&valid, w, h, GRADIENT_MARGIN);
        assert!(kept.iter().filter(|k| !**k).count() > w * h / 3);
        let changed: Vec<f64> = (0..w * h).map(|k| if valid[k] && !kept[k] { 100.0 - values[k] } else { values[k] }).collect();
        let cubic = worst(fill(&values, ScatteredMethod::Cubic, w), fill(&changed, ScatteredMethod::Cubic, w));
        assert!(cubic < 1e-4, "{cubic}");
    }

    #[test]
    fn too_few_points_and_bad_input() {
        for (w, h) in [(5, 1), (1, 5)] {
            let mut v = [1.0, 2.0, 0.0, 4.0, 5.0];
            let valid = [true, true, false, true, true];
            interpolate(&mut v, &valid, &axis(w, 0.0, 1.0), &axis(h, 0.0, 1.0), ScatteredMethod::Cubic, -1.0).unwrap();
            assert_eq!(v, [1.0, 2.0, -1.0, 4.0, 5.0]);
            assert_eq!(nearest_valid(&valid, &axis(w, 0.0, 1.0), &axis(h, 0.0, 1.0)).unwrap(), [0, 1, 1, 3, 4]);
        }
        for x in [vec![0.0, 1.0], vec![0.0, 1.0, 1.0], vec![0.0, f64::NAN, 2.0]] {
            assert!(nearest_valid(&[true, false, true], &x, &[0.0]).is_err());
        }
        assert_eq!(nearest_valid(&[], &[], &[]).unwrap(), Vec::<usize>::new());
    }
}
