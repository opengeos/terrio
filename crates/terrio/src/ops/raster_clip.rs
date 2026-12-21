// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The pixel window of a bounding-box clip, as `gdal raster clip --bbox` computes it
//! (reference: GDAL 3.13.3).

use crate::crs::{SpatialRef, Transformer};
use crate::vector::{Layer, layer_extent};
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

/// The window of a north-up grid that covers a vector layer's extent, as
/// `gdal raster clip --like/--geometry --only-bbox` computes it (reference: GDAL 3.13.3).
///
/// The extent is taken in the layer's own CRS and, when both CRSs are known and differ, its
/// bounds are transformed into `raster_srs` with 21 densification points per edge
/// (`gdalalg_raster_clip.cpp:187-213`, `gdal_translate_lib.cpp:927-947`), so the window covers the
/// curved outline rather than only the reprojected vertices. As in GDAL's `TransformBounds`, sample
/// points that fail to transform (outside the target CRS's domain) are ignored, so the window covers
/// only the transformable part of the extent; the transform fails only when no sample transforms.
/// [`bbox_window`] then snaps it. When only one of the two CRSs is known, the layer's coordinates
/// are used as they are, as gdal_translate ignores `-projwin_srs` for a raster without a CRS; and
/// an extent that reaches past the grid, even partly, is refused, as `gdal raster clip` passes
/// `-epo` unless `--allow-bbox-outside-source` is given.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the layer has no geometry or the window is rejected by
/// [`bbox_window`]; a CRS transformation error otherwise.
pub fn vector_bbox_window(gt: &[f64; 6], width: usize, height: usize, raster_srs: &SpatialRef, layer: &Layer) -> Result<Window> {
    let ext = layer_extent(layer).ok_or_else(|| Error::InvalidArgument("the vector layer has no geometry".to_string()))?;
    let layer_srs = SpatialRef::from_layer(layer);
    let ext = if !raster_srs.is_unknown() && !layer_srs.is_unknown() && !raster_srs.same_as(&layer_srs) {
        Transformer::new(&layer_srs, raster_srs)?.transform_bounds(ext)?
    } else {
        ext
    };
    bbox_window(gt, width, height, [ext.0, ext.1, ext.2, ext.3])
}

#[cfg(test)]
mod tests {
    use super::{bbox_window, vector_bbox_window};
    use crate::Error;
    use crate::crs::SpatialRef;
    use crate::vector::{Coord, Geometry, Layer};

    fn poly_layer(epsg: Option<u32>, pts: &[(f64, f64)]) -> Layer {
        let mut l = Layer::new("p");
        if let Some(e) = epsg {
            l = l.with_crs_epsg(e);
        }
        let ring = pts.iter().map(|&(x, y)| Coord::xy(x, y)).collect();
        l.add_feature(Some(Geometry::polygon(ring, vec![])), &[]).unwrap();
        l
    }

    const WGS_POLY: [(f64, f64); 5] = [(-105.0, 40.0), (-104.7, 40.1), (-104.6, 40.3), (-104.9, 40.35), (-105.0, 40.0)];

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

    // 1200x600 grid of 100 m pixels over EPSG:32613 [440000, 4420000, 560000, 4480000].
    const UTM_GT: [f64; 6] = [440000.0, 100.0, 0.0, 4480000.0, 0.0, -100.0];

    #[test]
    fn cross_crs_extent_uses_densified_bounds() {
        let layer = poly_layer(Some(4326), &WGS_POLY);
        let utm = SpatialRef::from_epsg(32613).unwrap();
        let w = vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer).unwrap();
        // GDAL 3.13.3 `gdal raster clip --like poly.geojson --only-bbox`: 342x390 at
        // origin (500000, 4466700), i.e. pixel offset (600, 133). Transforming only the vertices
        // gives 340x390 at the same offset.
        assert_eq!((w.x, w.y, w.width, w.height), (600, 133, 342, 390));
    }

    #[test]
    fn same_crs_extent_equals_bbox_window() {
        let layer = poly_layer(Some(32613), &[(500000.0, 4430000.0), (510000.0, 4430000.0), (510000.0, 4440000.0), (500000.0, 4430000.0)]);
        let utm = SpatialRef::from_epsg(32613).unwrap();
        let w = vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer).unwrap();
        let e = bbox_window(&UTM_GT, 1200, 600, [500000.0, 4430000.0, 510000.0, 4440000.0]).unwrap();
        assert_eq!(w, e);
    }

    #[test]
    fn unknown_layer_crs_skips_transform() {
        let layer = poly_layer(None, &[(500000.0, 4430000.0), (510000.0, 4430000.0), (510000.0, 4440000.0), (500000.0, 4430000.0)]);
        let utm = SpatialRef::from_epsg(32613).unwrap();
        let w = vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer).unwrap();
        assert_eq!((w.width, w.height), (100, 100));
    }

    #[test]
    fn empty_layer_is_invalid_argument() {
        let utm = SpatialRef::from_epsg(32613).unwrap();
        assert!(matches!(vector_bbox_window(&UTM_GT, 1200, 600, &utm, &Layer::new("e")), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn unknown_raster_crs_skips_transform() {
        let layer = poly_layer(Some(4326), &[(500000.0, 4430000.0), (510000.0, 4430000.0), (510000.0, 4440000.0), (500000.0, 4430000.0)]);
        let unknown = SpatialRef::default();
        assert!(unknown.is_unknown());
        // GDAL 3.13.3 ignores -projwin_srs here and gives 100x100 at origin (500000, 4440000).
        let w = vector_bbox_window(&UTM_GT, 1200, 600, &unknown, &layer).unwrap();
        assert_eq!((w.x, w.y, w.width, w.height), (600, 400, 100, 100));
    }

    #[test]
    fn partly_outside_extent_is_invalid_argument() {
        // GDAL 3.13.3: "Computed source window 1100 400 300 100 falls partially outside source raster extent."
        let layer = poly_layer(Some(32613), &[(550000.0, 4430000.0), (580000.0, 4430000.0), (580000.0, 4440000.0), (550000.0, 4430000.0)]);
        let utm = SpatialRef::from_epsg(32613).unwrap();
        assert!(matches!(vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer), Err(Error::InvalidArgument(_))));
    }

    // Orthographic grid seen from (0, 0): 130x130 pixels of 50 km over [0, 6500000] squared.
    const ORTHO_GT: [f64; 6] = [0.0, 50000.0, 0.0, 6500000.0, 0.0, -50000.0];
    const ORTHO: &str = "+proj=ortho +lat_0=0 +lon_0=0 +R=6371000 +units=m +no_defs";

    #[test]
    fn partly_untransformable_extent_covers_the_transformable_part() {
        // The east half (lon > 90) is beyond the horizon. GDAL 3.13.3 `gdal raster clip --like
        // --only-bbox`: 32x53 at origin (4750000, 3200000), i.e. pixel offset (95, 66).
        let layer = poly_layer(Some(4326), &[(60.0, 5.0), (120.0, 5.0), (120.0, 30.0), (60.0, 30.0), (60.0, 5.0)]);
        let ortho = SpatialRef::parse(ORTHO).unwrap();
        let w = vector_bbox_window(&ORTHO_GT, 130, 130, &ortho, &layer).unwrap();
        assert_eq!((w.x, w.y, w.width, w.height), (95, 66, 32, 53));
    }

    #[test]
    fn wholly_untransformable_extent_is_a_crs_error() {
        // GDAL 3.13.3 fails too ("-projwin_srs ignored since coordinate transformation failed").
        let layer = poly_layer(Some(4326), &[(100.0, 5.0), (120.0, 5.0), (120.0, 30.0), (100.0, 30.0), (100.0, 5.0)]);
        let ortho = SpatialRef::parse(ORTHO).unwrap();
        assert!(matches!(vector_bbox_window(&ORTHO_GT, 130, 130, &ortho, &layer), Err(Error::Crs(_))));
    }
}
