//! Envelope candidate pairs for the existing clipping-failure predictor.
//!
//! Uses Terrio's internal static [`crate::box_tree::BoxTree`] index. It contains no repair code.

use crate::box_tree::{self, BoxTree};

pub(super) fn intersecting_pairs(boxes: &[(f64, f64, f64, f64)]) -> Vec<(usize, usize)> {
    let entries: Vec<_> = boxes
        .iter()
        .enumerate()
        .filter(|(_, b)| [b.0, b.1, b.2, b.3].iter().all(|v| v.is_finite()))
        .map(|(index, &(x0, y0, x1, y1))| (box_tree::from_corners([x0, y0], [x1, y1]), index))
        .collect();
    let tree = BoxTree::bulk_load(entries);
    let mut pairs = Vec::new();
    for (env, &index) in tree.iter() {
        for &other in tree.query(env) {
            if index < other {
                pairs.push((index, other));
            }
        }
    }
    pairs.sort_unstable();
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_touching_and_degenerate_boxes_once() {
        let boxes = [(0., 0., 2., 2.), (2., 1., 3., 2.), (1., 1., 1., 1.), (9., 9., 10., 10.)];
        assert_eq!(intersecting_pairs(&boxes), [(0, 1), (0, 2)]);
        assert!(intersecting_pairs(&[]).is_empty());
        assert!(intersecting_pairs(&[(f64::NAN, 0., 1., 1.)]).is_empty());
    }
}
