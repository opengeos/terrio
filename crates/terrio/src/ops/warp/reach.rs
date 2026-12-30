//! The part of the output a source of a warp reaches, and the part of the source it reads there.
//!
//! A mosaic of many sheets warps each of them where it lies, not over the whole output, and reads
//! of each only the pixels the output takes. Both parts are found from a lattice of output points,
//! transformed to the source's CRS once for all the sources that share it.

use super::{GenImgProj, WarpContext, apply_gt};

/// The least number of cells along each side of a [`Lattice`]: enough for the bends of the
/// transformation to show between its nodes, also in an output of few pixels.
const MIN_CELLS: usize = 8;
/// The most, in an output of any size.
const MAX_CELLS: usize = 256;
/// The output pixels along a side of a cell, between those bounds.
const CELL_PIXELS: usize = 64;
/// The parts of a cell's side that are told apart in finding the output's part.
const CELL_PARTS: usize = 8;
/// Where in a cell its [`Lattice::probes`] point is: at no simple fraction of its sides, so that
/// steps of a few turns of longitude along them, which look like none, show there.
const PROBE: (f64, f64) = (std::f64::consts::SQRT_2 - 1.0, 0.267_949_192_431_122_7);

/// Nodes regularly spaced over the output, in the coordinates of a source's CRS.
pub(super) struct Lattice {
    /// The cells along the output's rows and columns.
    cells: (usize, usize),
    /// The output pixels along a cell's sides.
    step: (f64, f64),
    /// Each node's coordinates, row after row; NaN where the output point has none.
    points: Vec<(f64, f64)>,
    /// The coordinates of a point in each cell ([`PROBE`]), row after row: none where no
    /// transformation gives longitudes.
    probes: Vec<(f64, f64)>,
}

impl Lattice {
    pub(super) fn new(t: &GenImgProj, width: usize, height: usize) -> Self {
        let cells = |size: usize| size.div_ceil(CELL_PIXELS).clamp(MIN_CELLS, MAX_CELLS);
        let cells = (cells(width), cells(height));
        let step = (width as f64 / cells.0 as f64, height as f64 / cells.1 as f64);
        let points = |(columns, rows): (usize, usize), (u, v): (f64, f64)| -> Vec<(f64, f64)> {
            (0..rows)
                .flat_map(|j| (0..columns).map(move |i| (i as f64 + u, j as f64 + v)))
                .map(|(i, j)| {
                    let (x, y) = apply_gt(&t.dst_gt, i * step.0, j * step.1);
                    t.reproject(true, x, y).unwrap_or((f64::NAN, f64::NAN))
                })
                .collect()
        };
        // Without a transformation, longitudes are continuous (see `WarpContext::reach`).
        let turns = t.src_longitude_period.is_some() && t.ct.is_some();
        Self {
            cells,
            step,
            points: points((cells.0 + 1, cells.1 + 1), (0.0, 0.0)),
            probes: if turns { points(cells, PROBE) } else { Vec::new() },
        }
    }
}

/// What a source and the output share: `(x, y, width, height)` windows of each. The source's holds
/// every pixel that the kernels read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Reach {
    pub(super) output: (usize, usize, usize, usize),
    pub(super) source: (usize, usize, usize, usize),
}

/// Bounds that grow: `(x0, y0, x1, y1)`.
#[derive(Clone, Copy)]
struct Bounds(f64, f64, f64, f64);

impl Bounds {
    const EMPTY: Self = Self(f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);

    fn add(&mut self, b: Self) {
        *self = Self(self.0.min(b.0), self.1.min(b.1), self.2.max(b.2), self.3.max(b.3));
    }

    fn holds(&self, b: Self) -> bool {
        self.0 <= b.0 && self.1 <= b.1 && self.2 >= b.2 && self.3 >= b.3
    }
}

impl WarpContext<'_> {
    /// What the source and the output share, from the output's `lattice` in the source's CRS:
    /// `Some(None)` when no output pixel takes a source pixel, `None` when it is not known, for a
    /// source georeferenced by points and where samples depend on the chunk they are warped in.
    ///
    /// Between the nodes, the source points follow the bilinear interpolation of the nodes within
    /// an eighth of the second differences of a smooth transformation: they are given all of them
    /// and two pixels. A cell where the differences are not small beside the cell, as around a
    /// pole, at a longitude cut that is not a whole turn, or beside a point without coordinates,
    /// counts as reaching the whole source, and so does one whose sides go over half a turn of
    /// transformed longitude or more, which its nodes do not tell from the short way around.
    pub(super) fn reach(&self, lattice: &Lattice) -> Option<Option<Reach>> {
        if !self.grid_invariant || self.t.src_gcp.is_some() {
            return None;
        }
        let (w, h) = (self.src_w as f64, self.src_h as f64);
        let whole = Bounds(0.0, 0.0, w, h);
        let turn = self.source_longitude_turn().filter(|turn| turn.is_finite() && *turn > 0.0);
        // Affine transforms preserve a continuous longitude even across whole turns.
        // Other transforms can wrap at a projection cut: take the short way around there.
        let phase = turn.filter(|_| self.t.ct.is_some());
        let along = |a: f64, b: f64| phase.map_or(b - a, |turn| b - a - ((b - a) / turn).round() * turn);
        let nodes: Vec<(f64, f64)> = lattice.points.iter().map(|&(x, y)| apply_gt(&self.t.src_inv, x, y)).collect();
        let (nx, ny) = lattice.cells;
        let node = |i: usize, j: usize| nodes[j * (nx + 1) + i];
        let step = |a: (f64, f64), b: (f64, f64)| (along(a.0, b.0), b.1 - a.1);
        // The second differences at a node, along the row and down the column: at the lattice's
        // edge, those of the node beside it.
        let bend = |i: usize, j: usize| {
            let (ci, cj) = (i.clamp(1, nx - 1), j.clamp(1, ny - 1));
            let second = |a, b, c| {
                let (p, q) = (step(a, b), step(b, c));
                (along(p.0, q.0).abs(), (q.1 - p.1).abs())
            };
            let (r, d) = (second(node(ci - 1, j), node(ci, j), node(ci + 1, j)), second(node(i, cj - 1), node(i, cj), node(i, cj + 1)));
            (r.0 + d.0, r.1 + d.1)
        };
        // Not `f64::max`, which drops the NaN of a node without coordinates: here, that of either
        // one stays.
        let most = |a: f64, b: f64| if a >= b { a } else { b + 0.0 * a };
        let margin = 2.0 + 2.0 * self.approx.max_error;
        // The part of a source window that lies on the source, over the turns of longitude that
        // bring it there.
        let on_source = |b: Bounds| -> Option<Bounds> {
            let (top, bottom) = (b.1.max(0.0), b.3.min(h));
            if top > bottom {
                return None;
            }
            let Some(turn) = turn else {
                let (left, right) = (b.0.max(0.0), b.2.min(w));
                return (left <= right).then_some(Bounds(left, top, right, bottom));
            };
            let (first, last) = ((-b.2 / turn).ceil(), ((w - b.0) / turn).floor());
            if first > last {
                return None;
            }
            // The first image meets the source from its left, the last one from its right.
            let (left, right) = (b.0 + first * turn, b.2 + last * turn);
            Some(if first == last { Bounds(left.max(0.0), top, right.min(w), bottom) } else { Bounds(0.0, top, w, bottom) })
        };

        let (mut output, mut source) = (Bounds::EMPTY, Bounds::EMPTY);
        // The longest steps `(x, y, length)` from an output pixel to the next, along a row and down
        // a column, for the footprint's size.
        let mut pixel = [(0.0f64, 0.0f64, 0.0f64); 2];
        for j in 0..ny {
            for i in 0..nx {
                let cell = Bounds(i as f64, j as f64, i as f64 + 1.0, j as f64 + 1.0);
                let corners = [node(i, j), node(i + 1, j), node(i, j + 1), node(i + 1, j + 1)];
                let (top, left) = (step(corners[0], corners[1]), step(corners[0], corners[2]));
                let (bottom, right) = (step(corners[2], corners[3]), step(corners[1], corners[3]));
                let bends = [bend(i, j), bend(i + 1, j), bend(i, j + 1), bend(i + 1, j + 1)];
                let (bx, by) = bends.iter().fold((0.0, 0.0), |m, b| (most(m.0, b.0), most(m.1, b.1)));
                let size = [top, left, bottom, right].iter().fold(0.0, |m, s| most(m, most(s.0.abs(), s.1.abs())));
                // Around a pole, the steps along the sides do not come back to where they started.
                let closes = (top.0 + right.0 - left.0 - bottom.0).abs() <= 1.0 + 1e-6 * size;
                let at = |u: f64, v: f64| {
                    let x = top.0 * u + left.0 * v + (right.0 - left.0) * u * v;
                    let y = top.1 * u + left.1 * v + (right.1 - left.1) * u * v;
                    (corners[0].0 + x, corners[0].1 + y)
                };
                let probed = phase.is_none_or(|turn| {
                    lattice.probes.get(j * nx + i).is_some_and(|&(x, y)| {
                        let off = along(at(PROBE.0, PROBE.1).0, apply_gt(&self.t.src_inv, x, y).0).abs();
                        off <= bx + (turn / 64.0).min(2.0)
                    })
                });
                let smooth = closes && probed && most(bx, by) <= (0.5 * size).max(1.0) && corners[0].0.is_finite();
                if !smooth {
                    output.add(cell);
                    source = whole;
                    continue;
                }
                // The longest steps from an output pixel to the next, along a row and down a column.
                let pixels = [(top, bottom, lattice.step.0), (left, right, lattice.step.1)]
                    .map(|(a, b, n)| ((a.0.abs().max(b.0.abs()) + 2.0 * bx) / n, (a.1.abs().max(b.1.abs()) + 2.0 * by) / n));
                let [row, column] = pixels;
                // An area is taken from the box around two corners of the pixel: a slanted pixel's box
                // holds points beside it, up to a pixel away.
                let beside = if self.resampling.is_area_based() { (row.0 + column.0, row.1 + column.1) } else { (0.0, 0.0) };
                let (mx, my) = (bx + margin + beside.0, by + margin + beside.1);
                let part = |b: Bounds| {
                    let mut bounds = Bounds::EMPTY;
                    for (u, v) in [(b.0, b.1), (b.2, b.1), (b.0, b.3), (b.2, b.3)] {
                        let (x, y) = at(u, v);
                        bounds.add(Bounds(x - mx, y - my, x + mx, y + my));
                    }
                    on_source(bounds)
                };
                let Some(read) = part(Bounds(0.0, 0.0, 1.0, 1.0)) else { continue };
                source.add(read);
                for (l, (x, y)) in pixel.iter_mut().zip(pixels) {
                    *l = (l.0.max(x), l.1.max(y), l.2.max(x.hypot(y)));
                }
                if output.holds(cell) {
                    continue;
                }
                // Inside the source, every part of the cell reaches it: no part is looked at alone.
                let inside = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].into_iter().all(|(u, v)| {
                    let (x, y) = at(u, v);
                    x >= 0.0 && x <= w && y >= 0.0 && y <= h
                });
                if inside {
                    output.add(cell);
                    continue;
                }
                let n = CELL_PARTS as f64;
                for q in 0..CELL_PARTS {
                    for p in 0..CELL_PARTS {
                        let b = Bounds(p as f64 / n, q as f64 / n, (p + 1) as f64 / n, (q + 1) as f64 / n);
                        let placed = Bounds(cell.0 + b.0, cell.1 + b.1, cell.0 + b.2, cell.1 + b.3);
                        if !output.holds(placed) && part(b).is_some() {
                            output.add(placed);
                        }
                    }
                }
            }
        }
        if !(output.0 < output.2 && source.0 <= source.2) {
            return Some(None);
        }
        let window = |lo: f64, hi: f64, size: usize| {
            let (lo, hi) = (lo.floor().clamp(0.0, size as f64) as usize, hi.ceil().clamp(0.0, size as f64) as usize);
            (lo, hi - lo)
        };
        let (grid_w, grid_h) = (lattice.step.0 * nx as f64, lattice.step.1 * ny as f64);
        let (dx, dw) = window(output.0 * lattice.step.0, output.2 * lattice.step.0, grid_w.round() as usize);
        let (dy, dh) = window(output.1 * lattice.step.1, output.3 * lattice.step.1, grid_h.round() as usize);
        // No pixel's footprint is wider, as in `WarpContext::sampled_source_window`.
        let [row, column] = pixel;
        let side = (row.0 + column.0).max(row.1 + column.1).max(row.2).max(column.2) + 0.2;
        let taps = (self.resampling.radius().max(1) as f64 * side.max(1.0)).ceil() + 2.0 + self.source_extra.unwrap_or(0) as f64;
        let (left, right) = self.wrap_source_bounds(source.0 - taps, source.2 + taps);
        let ((sx, sw), (sy, sh)) = (window(left, right, self.src_w), window(source.1 - taps, source.3 + taps, self.src_h));
        Some((dw > 0 && dh > 0 && sw > 0 && sh > 0).then_some(Reach { output: (dx, dy, dw, dh), source: (sx, sy, sw, sh) }))
    }
}
