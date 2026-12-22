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
//! nearest point are not unique. SciPy's choice depends on rounding (and on qhull), so its results
//! can differ from these. Here, [`nearest_valid`] takes the leftmost, then the uppermost of
//! equidistant pixels; [`interpolate`] makes no promise on the triangles it chooses.
//!
//! Coordinates carry rounding errors, which would break ties at random and make the result depend
//! on the raster's origin. Coordinates within a millionth of a pixel of an even spacing are
//! therefore taken as evenly spaced, and pixels whose width and height differ by less than a
//! billionth as square.

use super::fill_nodata::{single_band, valid_pixels};
use crate::raster::RasterData;
use crate::{BandMetadata, Error, RasterDataset, Result};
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

/// The interpolation of [`interpolate_na`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterpolateNaMethod {
    /// The value of the nearest valid pixel ([`nearest_valid`]).
    #[default]
    Nearest,
    /// [`interpolate`] with [`ScatteredMethod::Linear`].
    Linear,
    /// [`interpolate`] with [`ScatteredMethod::Cubic`].
    Cubic,
}

impl InterpolateNaMethod {
    /// Parses `nearest`, `linear` or `cubic`, case-insensitively.
    pub fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "nearest" => Ok(Self::Nearest),
            "linear" => Ok(Self::Linear),
            "cubic" => Ok(Self::Cubic),
            _ => Err(Error::InvalidArgument(format!("unknown interpolation method '{name}' (nearest, linear, cubic)"))),
        }
    }
}

/// Options for [`interpolate_na`].
#[derive(Debug, Clone)]
pub struct InterpolateNaOptions<'a> {
    /// The band to fill, from 1. The output contains only this band.
    pub band: usize,
    /// Validity mask, row by row: zero marks the pixels to fill. Overrides nodata.
    pub mask: Option<&'a [u8]>,
    /// The interpolation.
    pub method: InterpolateNaMethod,
    /// Also fill the NaN pixels, whatever the mask and the nodata value say. Otherwise they are valid
    /// unless the mask excludes them or, without a mask, the nodata value is NaN, and spread to the
    /// pixels filled from them, as in rioxarray.
    pub nan_missing: bool,
}

impl Default for InterpolateNaOptions<'_> {
    fn default() -> Self {
        Self { band: 1, mask: None, method: InterpolateNaMethod::default(), nan_missing: false }
    }
}

/// Fills the missing pixels of a band from all its valid ones, without a search distance.
///
/// Returns a single-band raster with the source's nodata and georeferencing, and the band's
/// description, unit, scale and offset. `Nearest` keeps the band's type, and the other methods
/// return Float64. These leave the pixels outside the convex
/// hull of the valid ones at the band's nodata value, or unchanged when it has no nodata value.
/// Distances are in the raster's coordinates, so they account for pixels that are not square.
///
/// ```no_run
/// use terrio::ops::interpolate_na::{InterpolateNaMethod, InterpolateNaOptions, interpolate_na};
/// let src = terrio::open_raster("dem.tif")?;
/// let filled = interpolate_na(&src, &InterpolateNaOptions { method: InterpolateNaMethod::Linear, ..Default::default() })?;
/// terrio::write_raster_dataset(&filled, "filled.tif", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
///
/// # Errors
///
/// When the band does not exist, the mask has another size, the band is complex, or the
/// geotransform is sheared (a rotated one is not).
pub fn interpolate_na(ds: &RasterDataset, o: &InterpolateNaOptions<'_>) -> Result<RasterDataset> {
    let r = &ds.raster;
    let n = r.cols * r.rows;
    if ds.complex {
        return Err(Error::Unsupported("interpolate_na requires real-valued bands".into()));
    }
    if o.band == 0 || o.band > r.bands || n == 0 {
        return Err(Error::InvalidArgument("interpolate_na needs a nonempty raster and an existing band (from 1)".into()));
    }
    if o.mask.is_some_and(|m| m.len() != n) {
        return Err(Error::InvalidArgument("the mask's size differs from the raster's".into()));
    }
    let [_, a, b, _, d, e] = ds.geo_transform();
    let (dx, dy) = (a.hypot(d), b.hypot(e));
    if (a * b + d * e).abs() > 1e-6 * dx * dy {
        return Err(Error::Unsupported("interpolate_na needs a raster whose rows and columns are perpendicular".into()));
    }
    let axis = |n: usize, step: f64| -> Vec<f64> { (0..n).map(|i| i as f64 * step).collect() };
    let (x, y) = (axis(r.cols, dx), axis(r.rows, dy));
    let mut valid = valid_pixels(ds, o.band, o.mask);
    let band = super::BandView::of(r, o.band - 1);
    if o.nan_missing && !super::is_integer(r.data_type) {
        crate::par::chunks_mut_coarse(&mut valid, r.cols, |i, row| {
            for (j, valid) in row.iter_mut().enumerate() {
                *valid &= !band.get(i * r.cols + j).is_nan();
            }
        });
    }
    let start = (o.band - 1) * n;
    let method = match o.method {
        InterpolateNaMethod::Nearest => {
            let nearest = nearest_valid(&valid, &x, &y)?;
            let data = crate::pixel::map_data!(&r.data, v => nearest.iter().map(|k| v[start + k]).collect());
            return Ok(described_band(ds, o.band, data));
        }
        InterpolateNaMethod::Linear => ScatteredMethod::Linear,
        InterpolateNaMethod::Cubic => ScatteredMethod::Cubic,
    };
    let mut values: Vec<f64> = (0..n).map(|k| band.get(k)).collect();
    interpolate(&mut values, &valid, &x, &y, method, ds.band_nodata(o.band))?;
    Ok(described_band(ds, o.band, RasterData::F64(values)))
}

/// [`single_band`], with the description, unit, scale and offset of the band (from 1).
fn described_band(ds: &RasterDataset, band: usize, data: RasterData) -> RasterDataset {
    let mut out = single_band(ds, band, data);
    if let Some(m) = ds.band_metadata.get(band - 1) {
        out.band_metadata = vec![BandMetadata {
            description: m.description.clone(),
            scale: m.scale,
            offset: m.offset,
            unit: m.unit.clone(),
            ..Default::default()
        }];
    }
    out
}

/// How far from the cells to fill points are kept to estimate gradients, in cells. SciPy uses all
/// the points, but their influence falls about threefold per cell: on 90 × 90 random values from 0
/// to 100, changing all those further than this from a hole of 9 × 9 pixels changes the values that
/// SciPy 1.18.1 fills it with by 1e-7, less than the tolerance below.
const GRADIENT_MARGIN: usize = 16;
/// SciPy's stop tolerance and maximum number of iterations for the gradients.
const GRADIENT_TOLERANCE: f64 = 1e-6;
const GRADIENT_ITERATIONS: usize = 400;

/// Whether an axis is strictly increasing or decreasing.
fn is_monotonic(axis: &[f64]) -> bool {
    axis.windows(2).all(|p| p[0] < p[1]) || axis.windows(2).all(|p| p[0] > p[1])
}

/// The distinct coordinates of an axis, and the index in them of each coordinate. They are sorted,
/// but for an axis that is already in order, which stays as it is so that ties break alike.
fn distinct(axis: &[f64]) -> (Vec<f64>, Vec<usize>) {
    if is_monotonic(axis) {
        return (axis.to_vec(), (0..axis.len()).collect());
    }
    let mut order: Vec<usize> = (0..axis.len()).collect();
    order.sort_by(|&a, &b| axis[a].total_cmp(&axis[b]));
    let (mut values, mut index) = (Vec::with_capacity(axis.len()), vec![0; axis.len()]);
    for i in order {
        if values.last() != Some(&axis[i]) {
            values.push(axis[i]);
        }
        index[i] = values.len() - 1;
    }
    (values, index)
}

/// A grid with strictly monotonic coordinates, for one whose coordinates are unsorted or repeated.
struct Rearranged {
    x: Vec<f64>,
    y: Vec<f64>,
    /// The cell of this grid each pixel of the original one is at.
    cell: Vec<usize>,
    /// The pixel of the original grid that stands for each cell: the first valid one, if any.
    pixel: Vec<usize>,
    /// Whether that pixel is valid.
    valid: Vec<bool>,
}

/// Checks the sizes and coordinates, and rearranges the grid when it is needed.
fn rearrange(valid: &[bool], x: &[f64], y: &[f64]) -> Result<Option<Rearranged>> {
    if x.len().checked_mul(y.len()) != Some(valid.len()) {
        return Err(Error::InvalidArgument("the array's size differs from its coordinates'".into()));
    }
    if x.len().max(y.len()) > u32::MAX as usize {
        return Err(Error::InvalidArgument("the array has too many rows or columns".into()));
    }
    if x.iter().chain(y).any(|v| !v.is_finite()) {
        return Err(Error::InvalidArgument("interpolation needs finite coordinates".into()));
    }
    if is_monotonic(x) && is_monotonic(y) {
        return Ok(None);
    }
    let ((x, column), (y, row)) = (distinct(x), distinct(y));
    let width = x.len();
    let cell: Vec<usize> = row.iter().flat_map(|i| column.iter().map(move |j| i * width + j)).collect();
    let mut pixel = vec![0; x.len() * y.len()];
    let mut valid_cells = vec![false; pixel.len()];
    // Backwards, so that the first pixel of a cell comes last.
    for (k, &cell) in cell.iter().enumerate().rev() {
        if valid[k] || !valid_cells[cell] {
            pixel[cell] = k;
            valid_cells[cell] = valid[k];
        }
    }
    Ok(Some(Rearranged { x, y, cell, pixel, valid: valid_cells }))
}

/// The pixels' positions along x and y, increasing from 0, from strictly monotonic coordinates.
///
/// Reversing an axis, moving the origin and scaling both axes alike change neither the
/// triangulation nor the nearest points: evenly spaced axes are counted in pixel heights, which
/// makes the positions of square pixels exact integers.
fn positions(x: &[f64], y: &[f64]) -> (Vec<f64>, Vec<f64>) {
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
        return ((0..x.len()).map(|i| i as f64 * ratio).collect(), (0..y.len()).map(|i| i as f64).collect());
    }
    let raw = |axis: &[f64]| axis.iter().map(|v| (v - axis[0]).abs()).collect();
    (raw(x), raw(y))
}

/// The index of the nearest valid pixel of each pixel (row by row): its own when it is valid, or
/// when none is.
///
/// `valid` has a row per `y` and a column per `x`. Coordinates may be in any order, and repeated.
///
/// # Errors
///
/// When the sizes differ, or the coordinates are not finite.
pub fn nearest_valid(valid: &[bool], x: &[f64], y: &[f64]) -> Result<Vec<usize>> {
    let grid = rearrange(valid, x, y)?;
    let mut out: Vec<usize> = (0..valid.len()).collect();
    if !valid.contains(&true) || !valid.contains(&false) {
        return Ok(out);
    }
    if let Some(grid) = grid {
        let nearest = nearest_valid(&grid.valid, &grid.x, &grid.y)?;
        for k in (0..valid.len()).filter(|&k| !valid[k]) {
            out[k] = grid.pixel[nearest[grid.cell[k]]];
        }
        return Ok(out);
    }
    let (px, py) = positions(x, y);
    let (w, h) = (px.len(), py.len());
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
/// or with `fill` outside their convex hull (`None` leaves these unchanged).
///
/// When the valid pixels are all on a line, those between them on that line are interpolated along
/// it, linearly or with a natural cubic spline (which SciPy does not do).
///
/// `values` and `valid` have a row per `y` and a column per `x`. Coordinates may be in any order,
/// and repeated; of valid pixels at the same place, the first is used.
///
/// # Errors
///
/// When the sizes differ, or the coordinates are not finite.
pub fn interpolate(values: &mut [f64], valid: &[bool], x: &[f64], y: &[f64], method: ScatteredMethod, fill: Option<f64>) -> Result<()> {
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
    fill: Option<f64>,
    margin: usize,
) -> Result<()> {
    let grid = rearrange(valid, x, y)?;
    if values.len() != valid.len() {
        return Err(Error::InvalidArgument("the values' size differs from the mask's".into()));
    }
    if !valid.contains(&false) {
        return Ok(());
    }
    if let Some(grid) = grid {
        let cells: Vec<f64> = grid.pixel.iter().map(|&k| values[k]).collect();
        let (px, py) = positions(&grid.x, &grid.y);
        let interpolant = Interpolant::new(&cells, &grid.valid, &px, &py, method, margin)?;
        crate::par::chunks_mut_coarse(values, x.len(), |i, row| {
            let mut hint = None;
            for (j, v) in row.iter_mut().enumerate() {
                let k = i * x.len() + j;
                if !valid[k] {
                    let cell = grid.cell[k];
                    let at = if grid.valid[cell] {
                        Some(cells[cell])
                    } else {
                        interpolant.at(px[cell % px.len()], py[cell / px.len()], &mut hint)
                    };
                    *v = at.or(fill).unwrap_or(*v);
                }
            }
        });
        return Ok(());
    }
    let (px, py) = positions(x, y);
    let interpolant = Interpolant::new(values, valid, &px, &py, method, margin)?;
    let w = px.len();
    crate::par::chunks_mut_coarse(values, w, |i, row| {
        let mut hint = None;
        for (j, v) in row.iter_mut().enumerate() {
            if !valid[i * w + j] {
                *v = interpolant.at(px[j], py[i], &mut hint).or(fill).unwrap_or(*v);
            }
        }
    });
    Ok(())
}

/// The interpolant of the valid pixels of a grid.
enum Interpolant {
    Line(Line),
    Surface(Surface),
}

impl Interpolant {
    /// From the pixels at most `margin` cells away from those to fill, at the positions `px` and `py`.
    fn new(values: &[f64], valid: &[bool], px: &[f64], py: &[f64], method: ScatteredMethod, margin: usize) -> Result<Self> {
        let w = px.len();
        let keep = kept_points(valid, w, py.len(), margin);
        let points: Vec<_> = (0..valid.len()).filter(|&k| keep[k]).map(|k| (px[k % w], py[k / w], values[k])).collect();
        drop(keep);
        Ok(match Line::new(&points, method) {
            Some(line) => Self::Line(line),
            None => Self::Surface(Surface::new(points, method)?),
        })
    }

    /// The value at a point, or `None` outside the points' convex hull. `hint` is as in [`Surface::at`].
    fn at(&self, x: f64, y: f64, hint: &mut Option<FixedVertexHandle>) -> Option<f64> {
        match self {
            Self::Line(line) => line.at(x, y),
            Self::Surface(surface) => surface.at(x, y, hint),
        }
    }
}

/// The valid pixels the interpolation needs.
///
/// Take the cells whose corners are four neighbouring pixels. No pixel lies inside the circle
/// around a cell, so a cell with four valid corners is always two triangles of the Delaunay
/// triangulation (or can be, when more points are on the circle). The other triangles, which cover
/// the missing pixels, are then outside these cells, and their corners are next to a missing pixel.
/// These corners are kept, and the circles around these triangles stay empty when other points are
/// left out: they are also triangles of the kept points' triangulation. Where it is not unique, it
/// may have others instead. Gradients depend on more points: those up to `margin` cells further.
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

/// An interpolant of points on a line.
struct Line {
    start: (f64, f64),
    /// From the first point to the last.
    along: (f64, f64),
    /// The position along the line, from 0 to 1, the value and the derivative of each point.
    points: Vec<(f64, f64, f64)>,
    method: ScatteredMethod,
}

/// How far from the line a point on it can be, relative to its length: rounding errors.
const LINE_TOLERANCE: f64 = 1e-9;

impl Line {
    /// From `(x, y, value)` points in the order of a raster's pixels, or `None` when they are not
    /// on a line.
    fn new(points: &[(f64, f64, f64)], method: ScatteredMethod) -> Option<Self> {
        // The order of the pixels is also that of the points on a line.
        let (&(x0, y0, _), &(x1, y1, _)) = points.first().zip(points.last()).unwrap_or((&(0.0, 0.0, 0.0), &(0.0, 0.0, 0.0)));
        let mut line = Self { start: (x0, y0), along: (x1 - x0, y1 - y0), points: Vec::new(), method };
        if !points.iter().all(|&(x, y, _)| line.position(x, y).is_some()) {
            return None;
        }
        line.points = points.iter().filter_map(|&(x, y, v)| Some((line.position(x, y)?, v, 0.0))).collect();
        if method == ScatteredMethod::Cubic {
            line.estimate_derivatives();
        }
        Some(line)
    }

    /// The position along the line of a point on it, 0 at the first point and 1 at the last.
    fn position(&self, x: f64, y: f64) -> Option<f64> {
        let (dx, dy) = (x - self.start.0, y - self.start.1);
        let squared = self.along.0 * self.along.0 + self.along.1 * self.along.1;
        if squared == 0.0 {
            return (dx == 0.0 && dy == 0.0).then_some(0.0);
        }
        ((dx * self.along.1 - dy * self.along.0).abs() <= LINE_TOLERANCE * squared)
            .then_some((dx * self.along.0 + dy * self.along.1) / squared)
    }

    /// Sets the derivatives to those of the natural cubic spline, whose curvature is minimal, as
    /// [`estimate_gradients`] approximates it on a surface. They solve a tridiagonal system.
    fn estimate_derivatives(&mut self) {
        let p = &mut self.points;
        // The inverse of the length of the segment after a point (0 after the last), and its slope.
        let segment = |a: (f64, f64, f64), b: (f64, f64, f64)| (1.0 / (b.0 - a.0), (b.1 - a.1) / (b.0 - a.0));
        let mut upper = vec![0.0; p.len()];
        let mut before = (0.0, 0.0);
        for i in 0..p.len() {
            let after = if i + 1 < p.len() { segment(p[i], p[i + 1]) } else { (0.0, 0.0) };
            let (eliminated, derivative) = if i > 0 { (upper[i - 1], p[i - 1].2) } else { (0.0, 0.0) };
            let pivot = 2.0 * (before.0 + after.0) - before.0 * eliminated;
            if pivot > 0.0 {
                upper[i] = after.0 / pivot;
                p[i].2 = (3.0 * (before.0 * before.1 + after.0 * after.1) - before.0 * derivative) / pivot;
            }
            before = after;
        }
        for i in (1..p.len()).rev() {
            p[i - 1].2 -= upper[i - 1] * p[i].2;
        }
    }

    /// The value at a point, or `None` outside the line.
    fn at(&self, x: f64, y: f64) -> Option<f64> {
        let t = self.position(x, y)?;
        let next = self.points.partition_point(|p| p.0 < t);
        let &(t1, v1, d1) = self.points.get(next)?;
        if t1 == t {
            return Some(v1);
        }
        let &(t0, v0, d0) = self.points.get(next.checked_sub(1)?)?;
        let (length, s) = (t1 - t0, (t - t0) / (t1 - t0));
        Some(match self.method {
            ScatteredMethod::Linear => v0 * (1.0 - s) + v1 * s,
            ScatteredMethod::Cubic => {
                let r = 1.0 - s;
                r * r * ((1.0 + 2.0 * s) * v0 + s * length * d0) + s * s * ((1.0 + 2.0 * r) * v1 - r * length * d1)
            }
        })
    }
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
            interpolate(&mut v, &valid, &x, &y, method, Some(-9999.0)).unwrap();
            // The missing corner is outside the hull, but for its diagonal.
            assert_eq!((v[0], v[1], v[w]), (-9999.0, -9999.0, -9999.0));
            for k in (0..w * h).filter(|k| k / w + k % w >= 4) {
                assert!((v[k] - plane(k)).abs() < 1e-4, "{method:?}, pixel {k}: {} for {}", v[k], plane(k));
            }
        }
    }

    /// Holes of any shape get the same triangles with and without the points left out.
    #[test]
    fn points_left_out_do_not_change_triangles() {
        let (w, h) = (60, 50);
        for seed in 0..40 {
            // Uneven, so that the triangles around the holes are unique.
            let [x, y] = [(w, 100 + seed), (h, 200 + seed)].map(|(n, seed)| {
                random(n, seed)
                    .iter()
                    .scan(0.0, |x, r| {
                        *x += 0.05 + r;
                        Some(*x)
                    })
                    .collect::<Vec<f64>>()
            });
            // From a few scattered pixels to most of them, and an irregular blob.
            let missing = [0.01, 0.05, 0.3, 0.8][seed as usize % 4];
            let (scattered, edge) = (random(w * h, 300 + seed), random(w * h, 400 + seed));
            let valid: Vec<bool> = (0..w * h)
                .map(|k| scattered[k] >= missing && ((k % w) as f64 - 30.0).hypot((k / w) as f64 - 25.0) > 6.0 + 8.0 * edge[k])
                .collect();
            let values: Vec<f64> = random(w * h, 500 + seed).iter().map(|r| r * 100.0).collect();
            let [kept, all] = [0, w].map(|margin| {
                let mut v = values.clone();
                interpolate_with_margin(&mut v, &valid, &x, &y, ScatteredMethod::Linear, Some(-1.0), margin).unwrap();
                v
            });
            assert!(kept.iter().zip(&all).all(|(a, b)| (a - b).abs() < 1e-7), "seed {seed}");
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
            interpolate_with_margin(&mut v, &valid, &x, &y, method, None, margin).unwrap();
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

    /// Points on a row, a column and a diagonal, against SciPy 1.18.1's
    /// `CubicSpline(..., bc_type="natural")`.
    #[test]
    fn points_on_a_line_are_interpolated_along_it() {
        let at = [0, 1, 3, 4, 7];
        let known = [1.0, 2.0, 0.0, 5.0, 3.0];
        let cubic = [(2, 0.084), (5, 7.284444444444444), (6, 6.027555555555556)];
        let linear = [(2, 1.0), (5, 13.0 / 3.0), (6, 11.0 / 3.0)];
        let n = 9;
        for (w, h, pixel) in [
            (n, 1, Box::new(|i| i) as Box<dyn Fn(usize) -> usize>),
            (1, n, Box::new(|i| i)),
            (n, 3, Box::new(|i| n + i)),
            (n, n, Box::new(|i| i * n + i)),
            (n, n, Box::new(|i| i * n + n - 1 - i)),
        ] {
            let mut valid = vec![false; w * h];
            let mut values = vec![0.0; w * h];
            for (i, v) in at.into_iter().zip(known) {
                (valid[pixel(i)], values[pixel(i)]) = (true, v);
            }
            for (method, expected) in [(ScatteredMethod::Linear, linear), (ScatteredMethod::Cubic, cubic)] {
                let mut v = values.clone();
                interpolate(&mut v, &valid, &axis(w, 7.0, 0.1), &axis(h, 1e6, -0.3), method, Some(-1.0)).unwrap();
                for (i, e) in expected {
                    assert!((v[pixel(i)] - e).abs() < 1e-12, "{method:?} at {i}: {}, not {e}", v[pixel(i)]);
                    v[pixel(i)] = -1.0;
                }
                // Off the line and after its end, nothing.
                assert_eq!(v.iter().filter(|v| **v == -1.0).count(), w * h - at.len());
            }
        }
    }

    #[test]
    fn unsorted_and_repeated_coordinates() {
        let (w, h) = (12, 10);
        let (x, y) = (axis(w, 3.0, 2.0), axis(h, 50.0, -1.5));
        let valid: Vec<bool> = holes(w, h).iter().zip(random(w * h, 5)).map(|(v, r)| *v && r > 0.3).collect();
        let values: Vec<f64> = random(w * h, 6);
        // Columns in another order, with some of them twice.
        let columns = [4, 0, 11, 7, 7, 2, 9, 1, 10, 3, 8, 5, 6, 0];
        let shuffled_x: Vec<f64> = columns.iter().map(|&j| x[j]).collect();
        let pixels: Vec<usize> = (0..h).flat_map(|i| columns.map(|j| i * w + j)).collect();
        let shuffled_valid: Vec<bool> = pixels.iter().map(|&k| valid[k]).collect();
        let nearest = nearest_valid(&valid, &x, &y).unwrap();
        let shuffled = nearest_valid(&shuffled_valid, &shuffled_x, &y).unwrap();
        let distance = |k: usize, n: usize| (x[n % w] - x[k % w]).hypot(y[n / w] - y[k / w]);
        for (&k, &n) in pixels.iter().zip(&shuffled) {
            assert!(shuffled_valid[n] && (distance(k, pixels[n]) - distance(k, nearest[k])).abs() < 1e-12);
        }
        for method in [ScatteredMethod::Linear, ScatteredMethod::Cubic] {
            let mut expected = values.clone();
            interpolate(&mut expected, &valid, &x, &y, method, Some(-1.0)).unwrap();
            let mut v: Vec<f64> = pixels.iter().map(|&k| values[k]).collect();
            interpolate(&mut v, &shuffled_valid, &shuffled_x, &y, method, Some(-1.0)).unwrap();
            assert!(v.iter().zip(&pixels).all(|(v, &k)| *v == expected[k]), "{method:?}");
        }
        // A missing pixel at the place of a valid one takes its value.
        let mut v = [0.0, 5.0, 6.0];
        interpolate(&mut v, &[false, true, true], &[1.0, 1.0, 2.0], &[0.0], ScatteredMethod::Linear, None).unwrap();
        assert_eq!(v, [5.0, 5.0, 6.0]);
        // Without a fill value, missing pixels at the same place each keep their own.
        for method in [ScatteredMethod::Linear, ScatteredMethod::Cubic] {
            let mut v = [10.0, 20.0, 30.0, 40.0];
            interpolate(&mut v, &[true, false, false, false], &[0.0, 2.0, 1.0, 2.0], &[0.0], method, None).unwrap();
            assert_eq!(v, [10.0, 20.0, 30.0, 40.0]);
        }
    }

    #[test]
    fn rasters_keep_their_georeferencing_and_units() {
        let config =
            crate::RasterConfig { cols: 3, rows: 3, bands: 2, data_type: crate::DataType::I16, nodata: -9.0, ..Default::default() };
        let mut data = vec![7.0; 9];
        data.extend([1.0, 2.0, 3.0, 4.0, -9.0, 6.0, -9.0, 8.0, 9.0]);
        let mut ds = RasterDataset::new(crate::Raster::from_data(config, data).unwrap(), true);
        // Rotated, with pixels twice as high as wide.
        ds.set_geo_transform([10.0, 0.6, 1.6, 20.0, 0.8, -1.2]);
        let described = BandMetadata {
            description: Some("t2m".into()),
            scale: Some(0.1),
            offset: Some(5.0),
            unit: Some("K".into()),
            ..Default::default()
        };
        // The band's statistics do not describe the filled one.
        let source = BandMetadata { items: vec![("STATISTICS_MEAN".into(), "4.7".into())], ..described.clone() };
        ds.band_metadata = vec![BandMetadata::default(), source];
        let options = |method, mask| InterpolateNaOptions { band: 2, method, mask, ..Default::default() };
        let values = |out: &RasterDataset| (0..9).map(|k| out.raster.get(0, k / 3, k % 3)).collect::<Vec<_>>();
        let nearest = interpolate_na(&ds, &options(InterpolateNaMethod::Nearest, None)).unwrap();
        assert_eq!((nearest.raster.bands, nearest.raster.data_type), (1, crate::DataType::I16));
        assert_eq!((nearest.geo_transform(), nearest.nodata()), (ds.geo_transform(), Some(-9.0)));
        // The left neighbour of the centre is nearer than the upper one.
        assert_eq!(values(&nearest), [1.0, 2.0, 3.0, 4.0, 4.0, 6.0, 8.0, 8.0, 9.0]);
        let linear = interpolate_na(&ds, &options(InterpolateNaMethod::Linear, None)).unwrap();
        assert_eq!(linear.raster.data_type, crate::DataType::F64);
        assert_eq!(values(&linear), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, -9.0, 8.0, 9.0]);
        assert_eq!((&nearest.band_metadata, &linear.band_metadata), (&vec![described.clone()], &vec![described]));
        let mask = [1, 1, 1, 1, 1, 1, 1, 0, 1];
        let masked = interpolate_na(&ds, &options(InterpolateNaMethod::Linear, Some(&mask))).unwrap();
        assert_eq!(values(&masked)[7], 0.0);
        let bad = |ds: &RasterDataset, o| interpolate_na(ds, &o).is_err();
        assert!(bad(&ds, InterpolateNaOptions { band: 3, ..Default::default() }));
        assert!(bad(&ds, InterpolateNaOptions { mask: Some(&mask[1..]), ..Default::default() }));
        ds.set_geo_transform([0.0, 1.0, 0.5, 0.0, 0.0, -1.0]);
        assert!(bad(&ds, InterpolateNaOptions::default()));
        assert!(InterpolateNaMethod::parse("quintic").is_err());
    }

    #[test]
    fn nan_pixels_are_missing_on_request() {
        const NAN: f64 = f64::NAN;
        let config = |nodata| crate::RasterConfig { cols: 4, rows: 2, data_type: crate::DataType::F32, nodata, ..Default::default() };
        // The last NaN pixel is outside the convex hull of the valid ones.
        let data = vec![1.0, NAN, 3.0, NAN, 1.0, -9.0, 3.0, 4.0];
        let ds = RasterDataset::new(crate::Raster::from_data(config(-9.0), data.clone()).unwrap(), true);
        let run = |ds: &RasterDataset, method, mask, nan_missing| {
            let out = interpolate_na(ds, &InterpolateNaOptions { method, mask, nan_missing, ..Default::default() }).unwrap();
            (0..8).map(|k| out.raster.get(0, k / 4, k % 4)).collect::<Vec<_>>()
        };
        let (nearest, linear) = (InterpolateNaMethod::Nearest, InterpolateNaMethod::Linear);
        assert_eq!(run(&ds, nearest, None, true), [1.0, 1.0, 3.0, 3.0, 1.0, 1.0, 3.0, 4.0]);
        assert_eq!(run(&ds, linear, None, true), [1.0, 2.0, 3.0, -9.0, 1.0, 2.0, 3.0, 4.0]);
        let kept = run(&ds, linear, None, false);
        assert!(kept[1].is_nan() && kept[3].is_nan());
        // A mask that calls every pixel valid, and a raster without nodata.
        let masked = run(&ds, linear, Some(&[1; 8]), true);
        assert_eq!((masked[1], masked[5]), (2.0, -9.0));
        let plain = RasterDataset::new(crate::Raster::from_data(config(-9.0), data).unwrap(), false);
        let plain = run(&plain, linear, None, true);
        assert!(plain[1] == 2.0 && plain[3].is_nan() && plain[5] == -9.0);
    }

    #[test]
    fn too_few_points_and_bad_input() {
        for (w, h) in [(5, 1), (1, 5)] {
            let mut v = [0.0, 2.0, 0.0, 0.0, 0.0];
            let valid = [false, true, false, false, false];
            interpolate(&mut v, &valid, &axis(w, 0.0, 1.0), &axis(h, 0.0, 1.0), ScatteredMethod::Cubic, Some(-1.0)).unwrap();
            assert_eq!(v, [-1.0, 2.0, -1.0, -1.0, -1.0]);
            assert_eq!(nearest_valid(&valid, &axis(w, 0.0, 1.0), &axis(h, 0.0, 1.0)).unwrap(), [1; 5]);
        }
        for x in [vec![0.0, 1.0], vec![0.0, f64::NAN, 2.0]] {
            assert!(nearest_valid(&[true, false, true], &x, &[0.0]).is_err());
        }
        assert_eq!(nearest_valid(&[], &[], &[]).unwrap(), Vec::<usize>::new());
    }
}
