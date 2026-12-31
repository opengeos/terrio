//! The part of the output a source of a warp reaches, and the part of the source it reads there.
//!
//! A mosaic of many sheets warps each of them where it lies, not over the whole output, and reads
//! of each only the pixels the output takes. Both parts are found from a lattice of output points,
//! transformed to the source's CRS once for all the sources that share it.

use super::{Chunk, CornerBatch, CornerRow, GenImgProj, Resampling, WarpContext, apply_gt};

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

/// The output pixels along a side of a block of [`Checked`].
const BLOCK: usize = 32;

/// The source pixels left unread that pay for transforming a [`row_spans`] of output pixels: about
/// the cost of decoding them from a local file against that of a few dozen datum shifts.
const READ_PER_SPAN: usize = 2000;

/// What transforming the pixels `columns` of `rows` output rows costs: the rows times the spans of
/// [`WarpContext::transform_row`] they meet, as a part of a span costs about as much as all of it.
fn row_spans(columns: &std::ops::Range<usize>, rows: usize) -> usize {
    const SPAN: usize = 512;
    if columns.is_empty() { 0 } else { rows * (columns.end.div_ceil(SPAN) - columns.start / SPAN) }
}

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
    /// What [`WarpContext::checked_reach`] found, for the sources of each pixel size.
    checked: Vec<Checked>,
}

/// Where the output's pixels lie in a source, block by block, from the points the warp samples.
struct Checked {
    /// The transformation from the CRS to the pixels of the source it was found with. Sources that
    /// differ by its origin alone share it.
    src_inv: [f64; 6],
    /// The bounds of each block's points in that source's pixels, row after row: `None` where they
    /// have not been needed.
    blocks: Vec<Option<Bounds>>,
    /// The [`row_spans`] that finding every block would have spared the sources seen so far.
    spared: usize,
    /// The edges of all the sources that share the blocks.
    edges: Edges,
}

/// Where the warp of a source can take a point's exact position instead of its approximation: within
/// a pixel beyond one of its edges, prolonged ([`WarpContext::source_point`]). The least of each
/// such pixel's columns and rows, in order.
struct Edges {
    x: Vec<f64>,
    y: Vec<f64>,
}

impl Edges {
    /// Those of `sheets`, `(src_inv, (width, height))`, that differ from `src_inv` by their origin
    /// alone, in the pixels of `src_inv`.
    fn new(src_inv: &[f64; 6], sheets: &[Sheet]) -> Self {
        let (mut x, mut y) = (Vec::new(), Vec::new());
        for (inv, (w, h)) in sheets.iter().filter(|(inv, _)| linear(inv) == linear(src_inv)) {
            let (left, top) = (src_inv[0] - inv[0], src_inv[3] - inv[3]);
            x.extend([left - 1.0, left + *w as f64]);
            y.extend([top - 1.0, top + *h as f64]);
        }
        for v in [&mut x, &mut y] {
            v.sort_unstable_by(f64::total_cmp);
            v.dedup_by(|a, b| (*a - *b).abs() < Self::ROUNDING);
        }
        Self { x, y }
    }

    /// More than the rounding of an origin's shift.
    const ROUNDING: f64 = 1e-3;

    /// Whether a value of `low..=high` is in one of the pixels that `edges` start.
    fn meet(edges: &[f64], low: f64, high: f64) -> bool {
        let first = edges.partition_point(|e| e + 1.0 + 2.0 * Self::ROUNDING < low);
        edges.get(first).is_some_and(|e| *e <= high + 2.0 * Self::ROUNDING)
    }

    fn meet_bounds(&self, b: Bounds) -> bool {
        Self::meet(&self.x, b.0, b.2) || Self::meet(&self.y, b.1, b.3)
    }
}

/// A source's transformation from its CRS to its pixels, and its size.
pub(super) type Sheet = ([f64; 6], (usize, usize));

/// The part of a transformation that sources differing by their origin share.
fn linear(g: &[f64; 6]) -> [f64; 4] {
    [g[1], g[2], g[4], g[5]]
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
            checked: Vec::new(),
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
    /// The part of the window `b` of a source that lies on the source, over the turns of longitude
    /// of `turn` columns that bring it there.
    fn on_source(&self, b: Bounds, turn: Option<f64>) -> Option<Bounds> {
        let (w, h) = (self.src_w as f64, self.src_h as f64);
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
    }

    /// [`Self::reach`] for a transformation that can change between the lattice's nodes, as at the
    /// edge of a datum grid: where the lattice finds nothing of the source, the points that the
    /// warp samples are looked at, in an output of `size` pixels. They are found once for all the
    /// sources of the same CRS and pixel size, and only when that costs no more than it spares
    /// these sources, half of the `later` ones being taken to be like this one: `None` until then.
    /// A source that is still to be `read` is always looked at: its pixels can cost far more than
    /// the points. `sheets` gives all the sources of the CRS. The window of the source is the
    /// lattice's, which can miss pixels: empty when it finds nothing.
    pub(super) fn checked_reach(
        &self,
        lattice: &mut Lattice,
        size: (usize, usize),
        later: usize,
        read: bool,
        sheets: impl Fn() -> Vec<Sheet>,
    ) -> Option<Option<Reach>> {
        let found = self.reach(lattice)?;
        let (nx, ny) = (size.0.div_ceil(BLOCK), size.1.div_ceil(BLOCK));
        // The blocks that the lattice finds the source in: they are warped whole, whatever they hold.
        let (columns, rows) = found.map_or((0..0, 0..0), |r| {
            let (x, y, w, h) = r.output;
            (x / BLOCK..(x + w).div_ceil(BLOCK), y / BLOCK..(y + h).div_ceil(BLOCK))
        });
        let placed = |columns: std::ops::Range<usize>, rows: std::ops::Range<usize>| {
            let (right, bottom) = ((columns.end * BLOCK).min(size.0), (rows.end * BLOCK).min(size.1));
            Bounds((columns.start * BLOCK) as f64, (rows.start * BLOCK) as f64, right as f64, bottom as f64)
        };
        let inv = self.t.src_inv;
        let at = lattice.checked.iter().position(|c| linear(&c.src_inv) == linear(&inv)).unwrap_or_else(|| {
            let edges = Edges::new(&inv, &sheets());
            lattice.checked.push(Checked { src_inv: inv, blocks: vec![None; nx * ny], spared: 0, edges });
            lattice.checked.len() - 1
        });
        let checked = &mut lattice.checked[at];
        let (left, top) = (checked.src_inv[0] - inv[0], checked.src_inv[3] - inv[3]);
        let blocks = &checked.blocks;
        let outside = |i: usize, j: usize| !(rows.contains(&j) && columns.contains(&i));
        // The runs of blocks to look at in each row of them.
        let runs: Vec<Vec<std::ops::Range<usize>>> = (0..ny)
            .map(|j| {
                let needed = |i: &usize| outside(*i, j) && blocks[j * nx + i].is_none();
                let (mut runs, mut i) = (Vec::new(), 0);
                while let Some(first) = (i..nx).find(needed) {
                    i = (first..nx).find(|i| !needed(i)).unwrap_or(nx);
                    runs.push(first..i);
                }
                runs
            })
            .collect();
        let cost: usize = runs.iter().flatten().map(|r| row_spans(&(r.start * BLOCK..(r.end * BLOCK).min(size.0)), BLOCK)).sum();
        let (warped, held) =
            found.map_or((0, 0), |r| (row_spans(&(r.output.0..r.output.0 + r.output.2), r.output.3), r.source.2 * r.source.3));
        let spares = row_spans(&(0..size.0), size.1) - warped + (self.src_w * self.src_h).saturating_sub(held) / READ_PER_SPAN;
        checked.spared += spares;
        if !read && cost > checked.spared + spares * later / 2 {
            return None;
        }
        let edges = &checked.edges;
        let new = crate::par::map_range(ny, |j| {
            let found =
                runs[j].iter().map(|r| r.clone().map(|i| j * nx + i).zip(self.block_bounds(r.clone(), j, size, edges, (left, top))));
            found.flatten().collect::<Vec<_>>()
        });
        for (at, b) in new.into_iter().flatten() {
            checked.blocks[at] = Some(b);
        }
        let turn = self.source_longitude_turn().filter(|turn| turn.is_finite() && *turn > 0.0);
        let margin = 2.0 + 2.0 * self.approx.max_error;
        let mut output = found.map_or(Bounds::EMPTY, |_| placed(columns.clone(), rows.clone()));
        let poles = self.pole_vertices();
        for (at, b) in checked.blocks.iter().enumerate() {
            let (i, j) = (at % nx, at / nx);
            let Some(mut b) = b.filter(|b| b.0 <= b.2 && outside(i, j)) else { continue };
            let block = Bounds((i * BLOCK) as f64, (j * BLOCK) as f64, ((i + 1) * BLOCK) as f64, ((j + 1) * BLOCK) as f64);
            for &(.., vertices) in poles.iter().filter(|p| block.holds(Bounds(p.0, p.1, p.0, p.1))) {
                b.add(Bounds(vertices.0 + left, vertices.1 + top, vertices.2 + left, vertices.3 + top));
            }
            let b = Bounds(b.0 - left - margin, b.1 - top - margin, b.2 - left + margin, b.3 - top + margin);
            // Points on both sides of a longitude cut do not bound the pixels across it.
            let cut = turn.is_some_and(|turn| b.2 - b.0 > turn / 2.0) || self.world_turn(b.2 - b.0).is_some();
            if cut || self.on_source(b, turn).is_some() {
                output.add(placed(i..i + 1, j..j + 1));
            }
        }
        if output.0 >= output.2 {
            return Some(None);
        }
        let source = found.map_or((0, 0, 0, 0), |r| r.source);
        let (x, y) = (output.0 as usize, output.1 as usize);
        Some(Some(Reach { output: (x, y, output.2 as usize - x, output.3 as usize - y), source }))
    }

    /// Gives every chunk the same window of the source, to be read once for all of them.
    pub(super) fn share_window(&mut self, chunks: &mut [Chunk], window: (usize, usize, usize, usize)) {
        let (sx, sy, sw, sh) = window;
        chunks.iter_mut().for_each(|c| (c.sx, c.sy, c.sw, c.sh) = (sx, sy, sw, sh));
        self.shared_window = Some(window);
    }

    /// [`Self::share_window`] with the window that holds every source pixel the chunks take, found
    /// from the output pixels ([`Self::source_window`]): from its first and last rows, then from all
    /// the others unless those take the whole source already, as those of a dense output do. Chunks
    /// found to take nothing are left out.
    pub(super) fn share_exact_window(&mut self, chunks: &mut Vec<Chunk>) {
        /// The strips of output rows looked at first, at each end.
        const FIRST: usize = 2;
        // The strips of rows of each chunk, `(chunk, y, rows)`, from the top of the output down.
        let mut strips: Vec<(usize, usize, usize)> = (chunks.iter().enumerate())
            .flat_map(|(k, c)| (0..c.dh).step_by(BLOCK).map(move |top| (k, c.dy + top, BLOCK.min(c.dh - top))))
            .collect();
        strips.sort_by_key(|s| s.1);
        let mut tops: Vec<usize> = strips.iter().map(|s| s.1).collect();
        tops.dedup();
        let (first, last) = (tops.get(FIRST).copied(), tops.len().checked_sub(FIRST).map(|i| tops[i]));
        let ends = |y: usize| first.is_none_or(|first| y < first) || last.is_none_or(|last| y >= last);
        let (ends, middle): (Vec<_>, Vec<_>) = strips.into_iter().partition(|s| ends(s.1));

        let mut all = Bounds::EMPTY;
        let mut taken = vec![false; chunks.len()];
        for strips in [ends, middle] {
            let parts = crate::par::map_range(strips.len(), |i| {
                let (k, y, rows) = strips[i];
                self.source_window(chunks[k].dx, y, chunks[k].dw, rows).filter(|p| p.2 > 0 && p.3 > 0)
            });
            for ((k, ..), part) in strips.iter().zip(parts) {
                let Some((x, y, w, h, ..)) = part else { continue };
                all.add(Bounds(x as f64, y as f64, (x + w) as f64, (y + h) as f64));
                taken[*k] = true;
            }
            if all.holds(Bounds(0.0, 0.0, self.src_w as f64, self.src_h as f64)) {
                return self.share_window(chunks, (0, 0, self.src_w, self.src_h));
            }
        }
        let mut taken = taken.into_iter();
        chunks.retain(|_| taken.next() == Some(true));
        if !chunks.is_empty() {
            let (x, y) = (all.0 as usize, all.1 as usize);
            self.share_window(chunks, (x, y, all.2 as usize - x, all.3 as usize - y));
        }
    }

    /// The output corners that are a pole of an angular source, `(x, y, bounds)`, with the bounds in
    /// the source's pixels of the vertices that the footprints around it have on the pole's
    /// parallel, on the meridians of their sides' middles ([`Self::angular_area_footprint`]).
    fn pole_vertices(&self) -> Vec<(f64, f64, Bounds)> {
        if !self.uses_angular_area() {
            return Vec::new();
        }
        let corners = self.poles().iter().filter_map(|pole| pole.first()).map(|p| (p[2].round(), p[3].round()));
        corners
            .filter_map(|(x, y)| {
                let pole = self.point_pole_corner((x, y))?;
                let latitude = self.t.src_to_geo(pole[0], pole[1])?.1;
                let mut bounds = Bounds::EMPTY;
                for (dx, dy) in [(-0.5, 0.0), (0.5, 0.0), (0.0, -0.5), (0.0, 0.5)] {
                    let middle = self.t.point(true, x + dx, y + dy).and_then(|(sx, sy)| self.t.src_to_geo(sx, sy));
                    let vertex = middle.and_then(|(longitude, _)| self.t.geo_to_src(longitude, latitude));
                    if let Some((sx, sy)) = vertex.filter(|v| v.0.is_finite() && v.1.is_finite()) {
                        bounds.add(Bounds(sx, sy, sx, sy));
                    }
                }
                (bounds.0 <= bounds.2).then_some((x, y, bounds))
            })
            .collect()
    }

    /// The bounds, in the source's pixels, of the points that the warp samples in each of the blocks
    /// `columns` of the row `j` of blocks: the pixels' centres, or their corners for an area. They
    /// are moved by `origin`, to the pixels of `edges`, beside which the warp of a source can take
    /// the exact position of a centre: they hold both.
    fn block_bounds(
        &self,
        columns: std::ops::Range<usize>,
        j: usize,
        size: (usize, usize),
        edges: &Edges,
        origin: (f64, f64),
    ) -> Vec<Bounds> {
        let area = self.resampling.is_area_based();
        let beyond = usize::from(area);
        let (x0, x1) = (columns.start * BLOCK, (columns.end * BLOCK).min(size.0) + beyond);
        let mut bounds = vec![Bounds::EMPTY; columns.len()];
        // `sum` and the areas on longitudes take each corner exactly, the others as the row's
        // interpolation places it.
        let exact = self.resampling == Resampling::Sum || self.uses_angular_area();
        let approximate = !area && self.approx.max_error > 0.0;
        let mut batch = CornerBatch::default();
        for row in j * BLOCK..((j + 1) * BLOCK).min(size.1) + beyond {
            let CornerRow { x: xs, y: ys, ok } = match (area, exact) {
                (false, _) => self.centre_row(x0, row, x1 - x0),
                (true, false) => self.corner_row(x0, row, x1 - x0 - 1),
                (true, true) => self.sum_corner_row(x0, row, x1 - x0 - 1, &mut batch),
            };
            for (k, b) in bounds.iter_mut().enumerate() {
                // The corners between two blocks belong to both.
                let part = k * BLOCK..((k + 1) * BLOCK + beyond).min(xs.len());
                let point = |(x, y): (f64, f64)| {
                    let (x, y) = (x + origin.0, y + origin.1);
                    Bounds(x, y, x, y)
                };
                let sampled = part.filter(|&i| ok[i] && xs[i].is_finite() && ys[i].is_finite());
                let mut row_bounds = Bounds::EMPTY;
                sampled.clone().for_each(|i| row_bounds.add(point((xs[i], ys[i]))));
                b.add(row_bounds);
                if approximate && row_bounds.0 <= row_bounds.2 && edges.meet_bounds(row_bounds) {
                    for i in sampled.filter(|&i| edges.meet_bounds(point((xs[i], ys[i])))) {
                        let exact = self.t.point(true, (x0 + i) as f64 + 0.5, row as f64 + 0.5);
                        if let Some(p) = exact.filter(|p| p.0.is_finite() && p.1.is_finite()) {
                            b.add(point(p));
                        }
                    }
                }
            }
        }
        bounds
    }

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
                    // The pixels themselves are looked at then: see `checked_reach`.
                    if !self.t.position_dependent() {
                        output.add(cell);
                        source = whole;
                    }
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
                    self.on_source(bounds, turn)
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
