// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The pixel window of a bounding-box clip, as `gdal raster clip --bbox` computes it
//! (reference: GDAL 3.13.3).

use crate::{Error, Result, Window};

/// The window of a north-up `width` x `height` grid with geotransform `gt` that covers `bbox`
/// (`[xmin, ymin, xmax, ymax]`), rounded to whole pixels: an edge within GDAL's 0.001-pixel
/// tolerance of a pixel boundary snaps to that boundary (inward or outward), and other edges
/// round outward.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the geotransform is not finite, when the grid is rotated or not north-up, when the bbox is
/// inverted, when it does not lie within the grid, or when it snaps to an empty window.
pub fn bbox_window(gt: &[f64; 6], width: usize, height: usize, bbox: [f64; 4]) -> Result<Window> {
    let invalid = |s: &str| Error::InvalidArgument(s.to_string());
    if !gt.iter().all(|v| v.is_finite()) {
        return Err(invalid("raster bbox clip requires a finite geotransform"));
    }
    if gt[2] != 0. || gt[4] != 0. || gt[1] <= 0. || gt[5] >= 0. {
        return Err(invalid("raster bbox clip requires a north-up grid; reproject first"));
    }
    if !bbox.iter().all(|v| v.is_finite()) || bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
        return Err(invalid("raster clip bbox must be finite with xmin < xmax and ymin < ymax"));
    }
    let x0 = ((bbox[0] - gt[0]) / gt[1] + 0.001).floor();
    let y0 = ((bbox[3] - gt[3]) / gt[5] + 0.001).floor();
    let x1 = ((bbox[2] - gt[0]) / gt[1] - 0.001).ceil();
    let y1 = ((bbox[1] - gt[3]) / gt[5] - 0.001).ceil();
    if x0 < 0. || y0 < 0. || x1 > width as f64 || y1 > height as f64 {
        return Err(invalid("raster clip bbox must lie within the source"));
    }
    // A bbox narrower than the snapping tolerance on a pixel edge snaps to no pixels.
    if x1 <= x0 || y1 <= y0 {
        return Err(invalid("raster clip bbox covers no whole pixel"));
    }
    Ok(Window::new(x0 as usize, y0 as usize, (x1 - x0) as usize, (y1 - y0) as usize))
}

#[cfg(test)]
mod tests {
    use super::bbox_window;

    const GT: [f64; 6] = [100.0, 10.0, 0.0, 200.0, 0.0, -10.0];

    #[test]
    fn bbox_snaps_outward_to_whole_pixels() {
        let w = bbox_window(&GT, 10, 10, [115.0, 145.0, 135.0, 175.0]).unwrap();
        assert_eq!((w.x, w.y, w.width, w.height), (1, 2, 3, 4));
    }

    #[test]
    fn aligned_bbox_keeps_exact_pixels() {
        let w = bbox_window(&GT, 10, 10, [110.0, 150.0, 130.0, 180.0]).unwrap();
        assert_eq!((w.x, w.y, w.width, w.height), (1, 2, 2, 3));
    }

    #[test]
    fn bbox_outside_or_inverted_is_an_error() {
        assert!(bbox_window(&GT, 10, 10, [90.0, 150.0, 130.0, 180.0]).is_err());
        assert!(bbox_window(&GT, 10, 10, [130.0, 150.0, 110.0, 180.0]).is_err());
    }

    #[test]
    fn bbox_thinner_than_tolerance_on_pixel_edge_is_an_error() {
        // 0.0005 px wide, straddling the x = 110 pixel edge.
        assert!(bbox_window(&GT, 10, 10, [110.0, 150.0, 110.005, 180.0]).is_err());
        assert!(bbox_window(&GT, 10, 10, [110.0, 179.995, 130.0, 180.0]).is_err());
    }

    #[test]
    fn non_finite_geotransform_is_an_error() {
        for i in [0, 1, 3, 5] {
            let mut gt = GT;
            gt[i] = f64::NAN;
            assert!(bbox_window(&gt, 10, 10, [110.0, 150.0, 130.0, 180.0]).is_err(), "NaN at gt[{i}]");
        }
    }
}
