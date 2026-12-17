//! Static bulk-loaded 2D bounding-box index (STR-packed R-tree).
//!
//! Used by core raster/catalog, tile validity and point-cloud hexbin paths so builds without the
//! `vector-ops` feature do not depend on `rstar`.

/// Maximum children per tree node. With 8-way branching, a 64-bit address space has depth <= 22.
const BRANCH: usize = 8;

/// An inclusive 2D axis-aligned bounding box: `[min_x, min_y, max_x, max_y]`.
pub(crate) type Rect = [f64; 4];

/// Normalizes two opposite corners into `[min_x, min_y, max_x, max_y]`.
#[inline]
pub(crate) fn from_corners(a: [f64; 2], b: [f64; 2]) -> Rect {
    [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]
}

/// Degenerate bounding box for a single point `[x, y]`.
#[inline]
pub(crate) fn from_point(p: [f64; 2]) -> Rect {
    [p[0], p[1], p[0], p[1]]
}

#[inline]
fn intersects(a: Rect, b: Rect) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
fn union(a: Rect, b: Rect) -> Rect {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn str_sort<E>(slice: &mut [E], bounds: impl Fn(&E) -> Rect) {
    if slice.len() <= BRANCH {
        return;
    }
    let centre = |e: &E, axis: usize| {
        let b = bounds(e);
        if axis == 0 { b[0].midpoint(b[2]) } else { b[1].midpoint(b[3]) }
    };
    slice.sort_by(|a, b| centre(a, 0).total_cmp(&centre(b, 0)));
    let leaf_count = slice.len().div_ceil(BRANCH);
    let slices = (leaf_count as f64).sqrt().ceil() as usize;
    let slice_size = slice.len().div_ceil(slices.max(1));
    for slab in slice.chunks_mut(slice_size) {
        slab.sort_by(|a, b| centre(a, 1).total_cmp(&centre(b, 1)));
    }
}

#[derive(Debug, Clone, Copy)]
struct Node {
    bounds: Rect,
    start: usize,
    end: usize,
    is_leaf: bool,
}

/// A static 2D bounding-box R-tree built once by bulk loading.
#[derive(Debug, Clone)]
pub(crate) struct BoxTree<T> {
    nodes: Vec<Node>,
    items: Vec<(Rect, T)>,
}

impl<T> BoxTree<T> {
    /// Bulk-loads finite `(bounds, value)` entries into a packed STR R-tree.
    /// Entries with non-finite bounds are skipped.
    pub(crate) fn bulk_load(mut items: Vec<(Rect, T)>) -> Self {
        items.retain(|(b, _)| b.iter().all(|v| v.is_finite()));
        if items.is_empty() {
            return Self { nodes: Vec::new(), items };
        }
        str_sort(&mut items, |(b, _)| *b);
        let mut nodes = Vec::with_capacity(items.len().div_ceil(BRANCH) * 2);
        let mut start = 0;
        while start < items.len() {
            let end = (start + BRANCH).min(items.len());
            let mut bounds = items[start].0;
            for (b, _) in &items[start + 1..end] {
                bounds = union(bounds, *b);
            }
            nodes.push(Node { bounds, start, end, is_leaf: true });
            start = end;
        }
        let mut level_start = 0;
        let mut level_end = nodes.len();
        while level_end - level_start > 1 {
            str_sort(&mut nodes[level_start..level_end], |n| n.bounds);
            let mut s = level_start;
            while s < level_end {
                let e = (s + BRANCH).min(level_end);
                let mut bounds = nodes[s].bounds;
                for n in &nodes[s + 1..e] {
                    bounds = union(bounds, n.bounds);
                }
                nodes.push(Node { bounds, start: s, end: e, is_leaf: false });
                s = e;
            }
            level_start = level_end;
            level_end = nodes.len();
        }
        Self { nodes, items }
    }

    /// Iterates every stored entry whose bounding box intersects `bounds` (edges inclusive).
    pub(crate) fn query(&self, bounds: Rect) -> Query<'_, T> {
        let mut stack = [(0, 0); 32];
        let depth = if let Some(root) = self.nodes.last()
            && intersects(root.bounds, bounds)
        {
            stack[0] = (self.nodes.len() - 1, root.start);
            1
        } else {
            0
        };
        Query { tree: self, bounds, stack, depth }
    }

    /// Iterates all stored `(bounds, &value)` entries.
    #[cfg(feature = "tiles")]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (Rect, &T)> {
        self.items.iter().map(|(b, v)| (*b, v))
    }
}

/// Iterator over entries intersecting a query rectangle.
pub(crate) struct Query<'a, T> {
    tree: &'a BoxTree<T>,
    bounds: Rect,
    stack: [(usize, usize); 32],
    depth: usize,
}

impl<'a, T> Iterator for Query<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        while self.depth > 0 {
            let (node_idx, child_idx) = self.stack[self.depth - 1];
            let node = self.tree.nodes[node_idx];
            if child_idx >= node.end {
                self.depth -= 1;
                continue;
            }
            self.stack[self.depth - 1].1 = child_idx + 1;
            if node.is_leaf {
                let (rect, item) = &self.tree.items[child_idx];
                if intersects(*rect, self.bounds) {
                    return Some(item);
                }
            } else {
                let child = self.tree.nodes[child_idx];
                if intersects(child.bounds, self.bounds) {
                    self.stack[self.depth] = (child_idx, child.start);
                    self.depth += 1;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_brute_force_across_multi_level_tree() {
        // 500 boxes gives 3 tree levels (500 -> 63 -> 8 -> 1).
        let mut entries = Vec::new();
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f64) / ((1u64 << 31) as f64) * 100.0
        };
        for i in 0..500usize {
            let x = next();
            let y = next();
            let w = next() * 0.1;
            let h = next() * 0.1;
            entries.push((from_corners([x, y], [x + w, y + h]), i));
        }
        let tree = BoxTree::bulk_load(entries.clone());
        for _ in 0..50 {
            let q = from_corners([next(), next()], [next(), next()]);
            let mut got: Vec<usize> = tree.query(q).copied().collect();
            got.sort_unstable();
            let mut want: Vec<usize> = entries.iter().filter(|(b, _)| intersects(*b, q)).map(|(_, i)| *i).collect();
            want.sort_unstable();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn handles_empty_touching_degenerate_and_non_finite() {
        let empty: BoxTree<usize> = BoxTree::bulk_load(Vec::new());
        assert_eq!(empty.query(from_corners([0., 0.], [1., 1.])).count(), 0);

        let tree = BoxTree::bulk_load(vec![
            (from_corners([0., 0.], [2., 2.]), 0),
            (from_corners([2., 1.], [3., 2.]), 1),
            (from_point([1., 1.]), 2),
            ([f64::NAN, 0., 1., 1.], 3),
        ]);
        let mut hits: Vec<usize> = tree.query(from_point([2., 1.])).copied().collect();
        hits.sort_unstable();
        assert_eq!(hits, vec![0, 1]);
        assert_eq!(tree.query(from_point([1., 1.])).copied().collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(tree.query([f64::NAN, 0., 1., 1.]).count(), 0);
    }
}
