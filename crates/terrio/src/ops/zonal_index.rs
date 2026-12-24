//! Zone membership on one raster grid, computed once and shared by every band of every raster on
//! that grid: each zone's pixels as row spans, with their coverage fractions.

use crate::crs::{SpatialRef, Transformer};
use crate::vector::Ring;
use crate::{Error, Feature, Geometry, Layer, LazyRaster, Result};

/// A raster grid: zones computed for one grid apply to any raster with an equal key.
#[derive(Debug, Clone)]
pub(super) struct GridKey {
    pub cols: usize,
    pub rows: usize,
    pub geo_transform: [f64; 6],
    pub crs: SpatialRef,
}

impl GridKey {
    pub fn of(raster: &LazyRaster) -> Self {
        Self { cols: raster.width(), rows: raster.height(), geo_transform: raster.geo_transform(), crs: raster.crs() }
    }

    /// Same dimensions, geotransform and CRS (or both CRSs unknown).
    pub fn same(&self, other: &Self) -> bool {
        self.cols == other.cols
            && self.rows == other.rows
            && self.geo_transform == other.geo_transform
            && ((self.crs.is_unknown() && other.crs.is_unknown()) || self.crs.same_as(&other.crs))
    }
}

/// `len` pixels of one row from column `col`, each covered by the fraction `coverage` (1 in
/// binary modes). Fractional partial cells are spans of one pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Span {
    pub row: u32,
    pub col: u32,
    pub len: u32,
    pub coverage: f64,
}

/// One feature's pixels: spans in row-major order within rows `row_start..row_end`.
#[derive(Debug, Clone)]
pub(super) struct Zone {
    pub feature: usize,
    pub row_start: usize,
    pub row_end: usize,
    pub spans: Vec<Span>,
    /// The share of its area on the grid, for [`Statistic::ValidFraction`](super::Statistic).
    pub on_grid: f64,
}

impl Zone {
    /// The zone's pixel count, in 64 bits: a zone can cover more than 2^32 pixels of a 32-bit
    /// target's grid.
    pub fn pixels(&self) -> u64 {
        self.spans.iter().map(|s| u64::from(s.len)).sum()
    }
}

/// The zones of a layer on one grid, sorted by first row. Features with null or empty geometry,
/// or no pixel in the grid, have no zone.
#[derive(Debug)]
pub(super) struct ZoneIndex {
    pub zones: Vec<Zone>,
}

/// Builds the zones of `layer` on `grid`, transforming boundaries from the layer's CRS.
pub(super) fn build(layer: &Layer, grid: &GridKey, all_touched: bool, fractional: bool) -> Result<ZoneIndex> {
    #[cfg(not(feature = "vector-ops"))]
    if fractional {
        return Err(Error::disabled("vector-ops"));
    }
    let src = SpatialRef::from_layer(layer);
    let needs_transform = match (src.is_unknown(), grid.crs.is_unknown()) {
        (true, true) => false,
        (true, false) | (false, true) => {
            return Err(Error::Crs("zones and raster must both declare a CRS, or both have no CRS".into()));
        }
        _ => !src.same_as(&grid.crs),
    };
    if needs_transform {
        Transformer::new(&src, &grid.crs)?;
    }
    // Spans hold rows and columns as u32.
    if grid.cols > u32::MAX as usize || grid.rows > u32::MAX as usize {
        return Err(Error::InvalidArgument(format!("zonal statistics take grids of at most {} rows and columns", u32::MAX)));
    }
    let inv = super::super::invert_gt(&grid.geo_transform).ok_or_else(|| Error::InvalidArgument("cannot invert the raster grid".into()))?;
    let indices: Vec<usize> = (0..layer.features.len()).collect();
    let zones = crate::par::map_init(
        &indices,
        || needs_transform.then(|| Transformer::new(&src, &grid.crs)).transpose(),
        |transform, &i| -> Result<Option<Zone>> {
            let transform = transform.as_ref().map_err(|e| Error::Crs(e.to_string()))?.as_ref();
            let f = &layer.features[i];
            zone(f, i, grid, &inv, transform, all_touched, fractional).map_err(|e| match e {
                Error::ResourceLimit(m) => Error::ResourceLimit(format!("zone {}: {m}", f.fid)),
                e => Error::InvalidArgument(format!("zone {}: {e}", f.fid)),
            })
        },
    );
    let mut zones: Vec<Zone> = zones.into_iter().filter_map(Result::transpose).collect::<Result<_>>()?;
    zones.sort_by_key(|z| (z.row_start, z.feature));
    Ok(ZoneIndex { zones })
}

fn zone(
    f: &Feature,
    feature: usize,
    grid: &GridKey,
    inv: &[f64; 6],
    transform: Option<&Transformer>,
    all_touched: bool,
    fractional: bool,
) -> Result<Option<Zone>> {
    let Some(geometry) = f.geometry.as_ref().filter(|g| !g.is_empty()) else { return Ok(None) };
    let mut geometry = geometry.clone();
    crate::vector::map_coords(&mut geometry, &mut |c| {
        let (x, y) = match transform {
            Some(t) => t.transform(c.x, c.y)?,
            None => (c.x, c.y),
        };
        let (col, row) = super::super::apply_gt(inv, x, y);
        if !col.is_finite() || !row.is_finite() {
            return Err(Error::Crs("zone boundary could not be projected into the raster grid".into()));
        }
        c.x = col;
        c.y = -row;
        Ok(())
    })?;
    #[cfg(feature = "vector-ops")]
    if fractional {
        super::super::topology::require_valid(&geometry, f.fid)?;
    }
    let Some(bbox) = geometry.bbox() else { return Ok(None) };
    let col = (bbox.min_x.floor() - 1.0).clamp(0.0, grid.cols as f64) as usize;
    let row = ((-bbox.max_y).floor() - 1.0).clamp(0.0, grid.rows as f64) as usize;
    let end_col = (bbox.max_x.ceil() + 1.0).clamp(0.0, grid.cols as f64) as usize;
    let end_row = ((-bbox.min_y).ceil() + 1.0).clamp(0.0, grid.rows as f64) as usize;
    if col >= end_col || row >= end_row {
        return Ok(None);
    }
    let (cols, rows) = (end_col - col, end_row - row);
    let crosses = bbox.min_x < 0.0 || bbox.max_x > grid.cols as f64 || bbox.max_y > 0.0 || -bbox.min_y > grid.rows as f64;
    let on_grid = if crosses { share_on_grid(&geometry, grid) } else { 1.0 };
    let spans = zone_spans(&geometry, (col, row), (cols, rows), all_touched, fractional)?;
    if spans.is_empty() {
        return Ok(None);
    }
    let row_start = spans[0].row as usize;
    let row_end = spans.last().map_or(row_start, |s| s.row as usize + 1);
    Ok(Some(Zone { feature, row_start, row_end, spans, on_grid }))
}

/// The share of the area of a polygon or multipolygon in pixel space (x = column, y = -row) that
/// is on the grid; 1 without an area, or past the edge by no more than rounding.
fn share_on_grid(geometry: &Geometry, grid: &GridKey) -> f64 {
    let (mut whole, mut inside) = (0.0, 0.0);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut add = |ring: &Ring, sign: f64| {
        a.clear();
        a.extend(ring.0.iter().map(|c| [c.x, c.y]));
        // From a vertex of the ring itself: the clipped one can be far from the whole one's first.
        let area = |ring: &[[f64; 2]]| ring.first().map_or(0.0, |&[x, y]| shoelace(ring, x, y).abs());
        whole += sign * area(&a);
        for (axis, v, keep_above) in [(0, 0.0, true), (0, grid.cols as f64, false), (1, -(grid.rows as f64), true), (1, 0.0, false)] {
            clip(&a, &mut b, axis, v, keep_above);
            std::mem::swap(&mut a, &mut b);
        }
        inside += sign * area(&a);
    };
    let mut polygon = |exterior: &Ring, holes: &[Ring]| {
        add(exterior, 1.0);
        holes.iter().for_each(|h| add(h, -1.0));
    };
    match geometry {
        Geometry::Polygon { exterior, interiors } => polygon(exterior, interiors),
        Geometry::MultiPolygon(parts) => parts.iter().for_each(|(exterior, holes)| polygon(exterior, holes)),
        _ => {}
    }
    let share = inside / whole;
    if share < 1.0 - 1e-9 { share.max(0.0) } else { 1.0 }
}

/// Sutherland–Hodgman: `ring` clipped to the half-plane `p[axis] >= v` (`keep_above`) or
/// `p[axis] <= v`. The output may run along the clip line, but its signed area is exactly the
/// part of the ring inside the half-plane, holes and concave rings included.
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

/// Signed area of a ring, relative to (`x0`, `y0`) to keep cell-sized areas precise.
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

/// The spans of `geometry`, in pixel space (`y` minus the row), within the window of `cols` by
/// `rows` pixels at (`col`, `row`).
fn zone_spans(
    geometry: &crate::Geometry,
    (col, row): (usize, usize),
    (cols, rows): (usize, usize),
    all_touched: bool,
    fractional: bool,
) -> Result<Vec<Span>> {
    // Spans come straight from scanlines: memory follows the zone's boundary and spans (and,
    // for fractional coverage, one row of the window), not its bounding box's area.
    let mut spans = Spans::default();
    if fractional {
        #[cfg(feature = "vector-ops")]
        super::fractional::coverage(geometry, col, row, cols, rows, |r, c, len, v| spans.push(r, c, len, v))?;
        #[cfg(not(feature = "vector-ops"))]
        return Err(Error::disabled("vector-ops"));
    } else {
        let gt = [col as f64, 1.0, 0.0, -(row as f64), 0.0, -1.0];
        // Runs come row by row, overlapping and adjacent runs of a row merged, as the pixels
        // of a mask would.
        let runs = super::super::rasterize::burned_runs(geometry, gt, (cols, rows), all_touched)?;
        spans.0.try_reserve_exact(runs.len()).map_err(|_| too_many_spans(runs.len()))?;
        for (r, first, last) in runs {
            spans.push(row + r as usize, col + first as usize, (last + 1 - first) as usize, 1.0);
        }
    }
    Ok(spans.0)
}

fn too_many_spans(n: usize) -> Error {
    Error::ResourceLimit(format!("{n} spans are too many for a zone"))
}

/// Row-major spans, built in order: runs of full coverage merged, each partial cell alone.
#[derive(Default)]
struct Spans(Vec<Span>);

impl Spans {
    /// Appends `len` cells of row `row` from column `col`, after any cell already pushed.
    fn push(&mut self, row: usize, col: usize, len: usize, coverage: f64) {
        let (row, col, len) = (row as u32, col as u32, len as u32);
        match self.0.last_mut() {
            Some(last) if coverage == 1.0 && last.coverage == 1.0 && last.row == row && last.col + last.len == col => last.len += len,
            _ => self.0.push(Span { row, col, len, coverage }),
        }
    }
}

#[cfg(all(test, feature = "vector-ops"))]
#[path = "zonal_index_tests.rs"]
mod index_tests;

#[cfg(test)]
mod tests {
    use super::{Span, Spans};

    /// Row-major spans of a dense coverage window at (`col`, `row`), as zones were built from
    /// a byte (binary) or `f64` (fractional) per pixel of their bounding box.
    pub(super) fn spans<T: Copy + Into<f64>>(coverage: &[T], col: usize, row: usize, cols: usize) -> Vec<Span> {
        let mut spans = Spans::default();
        for (r, line) in coverage.chunks(cols).enumerate() {
            for (c, v) in line.iter().enumerate() {
                let v: f64 = (*v).into();
                if v != 0.0 {
                    spans.push(row + r, col + c, 1, v);
                }
            }
        }
        spans.0
    }

    #[test]
    fn spans_merge_full_runs_and_keep_partial_cells_alone() {
        let coverage = [0., 1., 1., 0.5, 1., 1., 0., 0., 0.25];
        let got = spans(&coverage, 10, 20, 3);
        let s = |row, col, len, coverage| Span { row, col, len, coverage };
        assert_eq!(got, [s(20, 11, 2, 1.), s(21, 10, 1, 0.5), s(21, 11, 2, 1.), s(22, 12, 1, 0.25)]);
    }
}
