//! Exact polygon/cell intersection areas in the raster's affine pixel space.
//! Each row of cells is a strip `bottom <= y <= top`. By Green's theorem, the area of a polygon
//! inside cell `left <= x <= left + 1` of that strip is `∮ (clamp(x, left, left + 1) - left - 1) dy`
//! around its boundary clipped to the strip. Horizontal parts of the boundary add nothing, so
//! only the edges crossing the strip are visited (an active edge table), each split where it
//! crosses cell columns: a piece inside a column adds its trapezoid to that cell and `-dy` to
//! every cell right of it (a running sum, as scanline font rasterizers accumulate coverage).
//! A row costs its crossing edges plus the cells they touch, never the whole bounding box.
use crate::{Error, Geometry, Result};
use geo::Winding;
use geo::algorithm::winding_order::WindingOrder;

/// A ring edge `a` to `b` (in ring order) that crosses rows `first..end` of the window, with the
/// sign turning its ring's signed area into coverage: + for an exterior ring, - for a hole,
/// either way round.
struct Edge {
    a: [f64; 2],
    b: [f64; 2],
    sign: f64,
    first: usize,
    end: usize,
}

/// Calls `emit(row, col, len, coverage)` for the covered cells of the window of `cols` by `rows`
/// cells at (`col`, `row`), in row-major order: runs of fully covered cells (coverage exactly 1)
/// and each partially covered cell alone (`len` 1). Uncovered cells are skipped.
///
/// `geometry` is a valid (multi)polygon in pixel space, `y` being minus the row: its rings are
/// simple, holes inside their exteriors, parts disjoint. Each cell then has, to rounding, the
/// area of `geometry` inside it, in `0..=1`; cells no edge crosses (including cells an edge only
/// runs along the side of) are exactly 0 or 1, and so are crossed cells within rounding of them.
/// Invalid input (a bowtie, overlapping parts) is refused before this: its coverage here would
/// be the winding-number integral, which can differ from a clip of each ring.
///
/// A window row too wide for its working rows (three values a cell) to be held is an error,
/// not an aborted process.
pub(super) fn coverage(
    geometry: &Geometry,
    col: usize,
    row: usize,
    cols: usize,
    rows: usize,
    mut emit: impl FnMut(usize, usize, usize, f64),
) -> Result<()> {
    let polygons = match super::super::topology::to_geo(geometry) {
        geo::Geometry::Polygon(p) => vec![p],
        geo::Geometry::MultiPolygon(p) => p.0,
        _ => unreachable!("zonal input was checked"),
    };
    let (col_f, row_f, cols_f, rows_f) = (col as f64, row as f64, cols as f64, rows as f64);
    let right = col_f + cols_f;
    let mut edges = Vec::new();
    for p in &polygons {
        for (k, ring) in std::iter::once(p.exterior()).chain(p.interiors()).enumerate() {
            // Orientation from a robust predicate at the ring's least vertex: a floating-point
            // area can cancel to zero for a nonempty ring far from its first point.
            let ccw = match ring.winding_order() {
                Some(order) => order == WindingOrder::CounterClockwise,
                None => match signed_area(&ring.0) {
                    0.0 => continue,
                    area => area > 0.0,
                },
            };
            let sign = if ccw == (k == 0) { 1.0 } else { -1.0 };
            for line in ring.lines() {
                let (a, b) = ([line.start.x, line.start.y], [line.end.x, line.end.y]);
                // Edges right of the window cover none of it.
                if a[0].min(b[0]) >= right {
                    continue;
                }
                let first = ((-a[1].max(b[1])).floor() - row_f).clamp(0.0, rows_f) as usize;
                let end = ((-a[1].min(b[1])).ceil() - row_f).clamp(0.0, rows_f) as usize;
                if first < end {
                    edges.push(Edge { a, b, sign, first, end });
                }
            }
        }
    }
    edges.sort_unstable_by_key(|e| e.first);
    let mut area = zeroed(cols)?;
    let mut cover = zeroed(cols.checked_add(1).ok_or_else(|| row_too_wide(cols))?)?;
    // When each cell was last touched: `2 * (y + 1)` in row `y` if an edge only runs along its
    // left side (a step in the running sum), plus one if an edge crosses it. No reset per row.
    // In 64 bits: a window can have 2^31 rows or more, whose stamps would wrap a 32-bit usize.
    let mut stamp = zeroed::<u64>(cols)?;
    let mut touched = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    let mut next = 0;
    for y in 0..rows {
        active.retain(|&i| edges[i].end > y);
        while next < edges.len() && edges[next].first <= y {
            active.push(next);
            next += 1;
        }
        if active.is_empty() {
            if next == edges.len() {
                break;
            }
            continue;
        }
        // The strip is `0 <= y <= 1` from here: cell areas keep their precision on any row.
        let bottom = -((row + y + 1) as f64);
        let (step, partial) = stamps(y);
        let mut carry = 0.0;
        let mut terms = 0usize;
        touched.clear();
        let mut touch = |c: usize, kind: u64, touched: &mut Vec<usize>| {
            if stamp[c] < step {
                touched.push(c);
            }
            stamp[c] = stamp[c].max(kind);
        };
        for &i in &active {
            let Edge { a, b, sign, .. } = edges[i];
            let (a, b) = ([a[0], a[1] - bottom], [b[0], b[1] - bottom]);
            if a[1] == b[1] {
                // A horizontal edge inside the strip adds no area, but the cells it runs
                // through (not those it ends on the left side of) are partial.
                if 0.0 < a[1] && a[1] < 1.0 && a[0] != b[0] {
                    let lo = (a[0].min(b[0]).floor() - col_f).max(0.0);
                    let hi = (a[0].max(b[0]).ceil() - 1.0 - col_f).min(cols_f - 1.0);
                    if lo <= hi {
                        (lo as usize..=hi as usize).for_each(|c| touch(c, partial, &mut touched));
                    }
                }
                continue;
            }
            // Clipped to the strip as Sutherland–Hodgman clips, from `a` towards `b`; the
            // product first, so an edge through lattice points crosses them exactly.
            let clip = |p: [f64; 2]| {
                if p[1] > 1.0 || p[1] < 0.0 {
                    let v = if p[1] > 1.0 { 1.0 } else { 0.0 };
                    [a[0] + (v - a[1]) * (b[0] - a[0]) / (b[1] - a[1]), v]
                } else {
                    p
                }
            };
            let (s, e) = (clip(a), clip(b));
            if s[1] == e[1] {
                continue;
            }
            // In x order, the pieces' `dy` change sign with the direction they were traversed.
            let (l, r, w) = if s[0] <= e[0] { (s, e, sign) } else { (e, s, -sign) };
            if l[0] >= right {
                continue;
            }
            if r[0] <= col_f {
                carry -= w * (r[1] - l[1]);
                terms += 1;
                continue;
            }
            if l[0] == r[0] && l[0] == l[0].floor() {
                // Along the left side of a column: a step for it and every cell after it.
                let c = (l[0] - col_f) as usize;
                cover[c] -= w * (r[1] - l[1]);
                terms += 1;
                touch(c, step, &mut touched);
                continue;
            }
            let (y_lo, y_hi) = (l[1].min(r[1]), l[1].max(r[1]));
            let y_at = |x: f64| (l[1] + (x - l[0]) * (r[1] - l[1]) / (r[0] - l[0])).clamp(y_lo, y_hi);
            let mut from = l;
            if l[0] < col_f {
                let y = y_at(col_f);
                carry -= w * (y - l[1]);
                terms += 1;
                from = [col_f, y];
            }
            // Column of each piece; a piece ending on a column boundary stays left of it.
            let mut k = from[0].floor();
            loop {
                let c = (k - col_f) as usize;
                if c >= cols {
                    break;
                }
                let to = if r[0] <= k + 1.0 { r } else { [k + 1.0, y_at(k + 1.0)] };
                let dy = to[1] - from[1];
                area[c] += w * (((from[0] - k) + (to[0] - k)) * 0.5 - 1.0) * dy;
                cover[c + 1] -= w * dy;
                terms += 1;
                touch(c, partial, &mut touched);
                if to[0] >= r[0] {
                    break;
                }
                from = to;
                k += 1.0;
            }
        }
        touched.sort_unstable();
        // `acc` is the running sum through the cell before `pos`. Between touched cells it is
        // constant, and no edge crosses those cells: wholly inside or outside, they round, which
        // also discards any rounding error accumulated left of the gap.
        let noise = ((4.0 + 2.0 * terms as f64) * f64::EPSILON).min(1e-9);
        let mut acc = carry;
        let mut pos = 0;
        let full = |from: usize, to: usize, acc: f64| (from < to && acc.round().clamp(0.0, 1.0) == 1.0).then(|| (col + from, to - from));
        for &c in &touched {
            acc += cover[pos];
            cover[pos] = 0.0;
            if pos < c {
                acc = acc.round();
                if let Some((c, len)) = full(pos, c, acc) {
                    emit(row + y, c, len, 1.0);
                }
                acc += cover[c];
                cover[c] = 0.0;
            }
            if stamp[c] == partial {
                let v = snap(area[c] + acc, noise);
                if v != 0.0 {
                    emit(row + y, col + c, 1, v);
                }
                area[c] = 0.0;
                pos = c + 1;
            } else {
                pos = c;
            }
        }
        acc += cover[pos];
        cover[pos] = 0.0;
        if let Some((c, len)) = full(pos, cols, acc) {
            emit(row + y, c, len, 1.0);
        }
        cover[cols] = 0.0;
    }
    Ok(())
}

/// The stamps of window row `y`: a step along a cell's left side, and a partial cell. Both
/// exceed every stamp of the rows before, for any `y` below `u32::MAX` (the grid's limit).
fn stamps(y: usize) -> (u64, u64) {
    let step = 2 * (y as u64 + 1);
    (step, step + 1)
}

/// `n` zeros, or an error when they cannot be held.
fn zeroed<T: Clone + Default>(n: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| row_too_wide(n))?;
    v.resize(n, T::default());
    Ok(v)
}

fn row_too_wide(cols: usize) -> Error {
    Error::ResourceLimit(format!("a zone row of {cols} cells is too wide to hold"))
}

/// A crossed cell's coverage in `0..=1`, dropping rounding error near 0 or 1.
///
/// Each edge piece in the row can add up to ~2 ulps of rounding error to the running sum `acc`
/// (plus the cell's own `area`), so `noise` scales with the row's edge-piece count rather than
/// assuming only a few terms.
fn snap(v: f64, noise: f64) -> f64 {
    if v <= noise {
        0.0
    } else if v >= 1.0 - noise {
        1.0
    } else {
        v
    }
}

/// Signed area of a closed ring, relative to its first point to keep it precise.
fn signed_area(ring: &[geo::Coord<f64>]) -> f64 {
    let Some(o) = ring.first() else { return 0.0 };
    ring.windows(2).map(|w| (w[0].x - o.x) * (w[1].y - o.y) - (w[1].x - o.x) * (w[0].y - o.y)).sum::<f64>() / 2.0
}
#[cfg(test)]
#[path = "zonal_fractional_tests.rs"]
pub(super) mod tests;
