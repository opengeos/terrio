// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalalg_raster_clip.cpp
//     apps/gdalalg_clip_common.cpp
// No code is translated from these sources.

//! `gdal raster clip` (reference: GDAL 3.13.3): [`clip`], and the pixel window of a bounding-box
//! clip, as `gdal raster clip --bbox` computes it.

use super::overview::OverviewSelection;
use super::translate::{TranslateOptions, translated_items};
use crate::crs::{SpatialRef, Transformer};
use crate::vector::{Geometry, Layer};
use crate::{Error, LazyRaster, Result, Window, WindowOptions};

/// How a bounding-box clip rounds its edges to the source pixel grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BboxSnap {
    /// Round outward so every pixel overlapping the bbox (beyond GDAL's 0.001-pixel boundary
    /// tolerance) is included, as `gdal raster clip --bbox` does (reference: GDAL 3.13.3).
    #[default]
    Out,
    /// Round inward so only whole pixels lying inside the bbox (within a symmetric 0.001-pixel
    /// boundary tolerance) are included.
    In,
    /// Snap each in-bounds edge to the nearest pixel boundary, breaking half-pixel ties
    /// outward (within a scale-aware floating-point tolerance of at least `1e-7` pixels for
    /// coordinate inversion; keeping every pixel whose center lies within or on the bbox).
    Near,
}

impl BboxSnap {
    /// Parses `"out"`, `"in"` or `"near"` (case-insensitive).
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "out" => Ok(Self::Out),
            "in" => Ok(Self::In),
            "near" => Ok(Self::Near),
            other => Err(Error::InvalidArgument(format!("unknown snap mode '{other}': expected 'out', 'in' or 'near'"))),
        }
    }
}

/// The window of a north-up `width` x `height` grid with geotransform `gt` that covers `bbox`
/// (`[xmin, ymin, xmax, ymax]`), rounded to whole pixels: an edge within GDAL's 0.001-pixel
/// tolerance of a pixel boundary snaps to that boundary (inward or outward), and other edges
/// round outward (reference: GDAL 3.13.3).
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the geotransform is not finite, when the grid is rotated or
/// not north-up, when the bbox is inverted, when it does not lie within the grid, or when it
/// snaps to an empty window.
pub fn bbox_window(gt: &[f64; 6], width: usize, height: usize, bbox: [f64; 4]) -> Result<Window> {
    bbox_window_snapped(gt, width, height, bbox, BboxSnap::Out)
}

/// [`bbox_window`] with an explicit [`BboxSnap`] rule (`Out`, `In` or `Near`).
///
/// The bbox must lie within the source grid (overhangs beyond GDAL's 0.001-pixel boundary
/// tolerance are rejected in every mode, even when `In` or `Near` would otherwise snap inside)
/// and cover at least one whole pixel after snapping.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the geotransform is not finite, when the grid is rotated or
/// not north-up, when the bbox is inverted, when it does not lie within the grid, or when it
/// snaps to an empty window.
pub fn bbox_window_snapped(gt: &[f64; 6], width: usize, height: usize, bbox: [f64; 4], snap: BboxSnap) -> Result<Window> {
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
    let u0 = (bbox[0] - gt[0]) / gt[1];
    let v0 = (bbox[3] - gt[3]) / gt[5];
    let u1 = (bbox[2] - gt[0]) / gt[1];
    let v1 = (bbox[1] - gt[3]) / gt[5];
    let out_x0 = (u0 + 0.001).floor();
    let out_y0 = (v0 + 0.001).floor();
    let out_x1 = (u1 - 0.001).ceil();
    let out_y1 = (v1 - 0.001).ceil();
    if out_x0 < 0. || out_y0 < 0. || out_x1 > width as f64 || out_y1 > height as f64 {
        return Err(invalid("raster clip bbox must lie within the source"));
    }
    // Scale the half-pixel tie tolerance per axis with coordinate magnitude and pixel size
    // (retaining 1e-7 px as a floor) so binary64 coordinate-inversion round-trip error does
    // not drop boundary pixels at large coordinate-to-resolution ratios.
    let near_eps = |origin: f64, lo: f64, hi: f64, step: f64| {
        let scale = origin.abs().max(lo.abs()).max(hi.abs()) / step.abs();
        (8.0 * f64::EPSILON * scale).clamp(1e-7, 0.25)
    };
    let (x0, y0, x1, y1) = match snap {
        BboxSnap::Out => (out_x0, out_y0, out_x1, out_y1),
        BboxSnap::In => ((u0 - 0.001).ceil(), (v0 - 0.001).ceil(), (u1 + 0.001).floor(), (v1 + 0.001).floor()),
        BboxSnap::Near => {
            let ex = near_eps(gt[0], bbox[0], bbox[2], gt[1]);
            let ey = near_eps(gt[3], bbox[1], bbox[3], gt[5]);
            ((u0 - 0.5 - ex).ceil(), (v0 - 0.5 - ey).ceil(), (u1 + 0.5 + ex).floor(), (v1 + 0.5 + ey).floor())
        }
    };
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
/// Only the layer's areal features count, as in GDAL's clip template: points and lines are
/// skipped with a warning, and a collection with an areal member counts whole.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the layer has no areal feature, an areal feature is invalid,
/// or the window is rejected by [`bbox_window`]; a CRS transformation error otherwise.
pub fn vector_bbox_window(gt: &[f64; 6], width: usize, height: usize, raster_srs: &SpatialRef, layer: &Layer) -> Result<Window> {
    vector_bbox_window_snapped(gt, width, height, raster_srs, layer, BboxSnap::Out)
}

/// [`vector_bbox_window`] with an explicit [`BboxSnap`] rule (`Out`, `In` or `Near`).
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the layer has no areal feature, an areal feature is invalid,
/// or the window is rejected by [`bbox_window_snapped`]; a CRS transformation error otherwise.
pub fn vector_bbox_window_snapped(
    gt: &[f64; 6],
    width: usize,
    height: usize,
    raster_srs: &SpatialRef,
    layer: &Layer,
    snap: BboxSnap,
) -> Result<Window> {
    // The template rules of GDAL's clip: areal features only, valid, at least one.
    // Validity needs the vector-ops geometry engine; without it only the areal filter applies.
    #[cfg(feature = "vector-ops")]
    super::vector_clip::ClipRegion::from_layer(layer)?;
    let areal = layer.features.iter().filter_map(|f| f.geometry.as_ref()).filter(|g| is_areal(g));
    let ext = crate::vector::extent_of(areal.filter_map(|g| g.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)))
        .ok_or_else(|| Error::InvalidArgument("no clipping geometry found: the layer has no polygons".to_string()))?;
    let layer_srs = SpatialRef::from_layer(layer);
    warn_if_raster_has_no_crs(&layer_srs, raster_srs);
    let ext = bounds_in(ext, &layer_srs, raster_srs)?;
    bbox_window_snapped(gt, width, height, [ext.0, ext.1, ext.2, ext.3], snap)
}

/// Whether `g` is areal, as GDAL's clip template tests `getDimension() == 2`: a collection is
/// areal when one of its members is.
pub(crate) fn is_areal(g: &Geometry) -> bool {
    match g {
        Geometry::Polygon { .. } | Geometry::MultiPolygon(_) | Geometry::CurvePolygon { .. } | Geometry::MultiSurface(_) => true,
        Geometry::GeometryCollection(gs) => gs.iter().any(is_areal),
        _ => false,
    }
}

/// Warns, as GDAL 3.13.3 does, when an extent with a CRS clips a raster without one: the extent's
/// coordinates are then used as the raster's.
fn warn_if_raster_has_no_crs(extent: &SpatialRef, raster: &SpatialRef) {
    if !extent.is_unknown() && raster.is_unknown() {
        crate::warnings::warn("the clip extent has a CRS but the raster has none; the extent is taken in the raster's coordinates".into());
    }
}

/// `ext` in `to`, densified as GDAL does, when both CRSs are known and differ.
fn bounds_in(ext: (f64, f64, f64, f64), from: &SpatialRef, to: &SpatialRef) -> Result<(f64, f64, f64, f64)> {
    if !to.is_unknown() && !from.is_unknown() && !to.same_as(from) { Transformer::new(from, to)?.transform_bounds(ext) } else { Ok(ext) }
}

#[cfg(feature = "vector-ops")]
mod clipping;
#[cfg(feature = "vector-ops")]
pub use clipping::{ClipExtent, RasterClipOptions, clip, clip_lazy};

/// Reads `window` of a raster as the result of a clip: with its dataset mask, and the dataset
/// metadata items that [`LazyRaster::read_window`] leaves out, as `gdal raster clip` keeps them, but
/// those a warp does not copy either: `STATISTICS_*`, the items PCRaster, GRIB and netCDF files are
/// written by, the `.prj` text of a text grid, and `BAND_<n>#*`.
///
/// # Errors
///
/// Any error of reading the window.
pub fn clip_window(src: &mut LazyRaster, window: Window) -> Result<LazyRaster> {
    let mask = src.read_mask(window, None)?;
    let mut ds = src.read_window(window, &WindowOptions::default())?;
    let win = (window.x as f64, window.y as f64, window.width as f64, window.height as f64);
    let header = src.header();
    let bands: Vec<usize> = (1..=header.raster.bands).collect();
    let size = (src.width(), src.height());
    ds.raster.metadata = translated_items(&header, &TranslateOptions::default(), win, size, &bands, OverviewSelection::Auto);
    ds.raster.metadata.retain(|(k, _)| super::warp::copies_item(k));
    match mask {
        Some(mask) => LazyRaster::from_masked_dataset(ds, mask),
        None => Ok(LazyRaster::from(ds)),
    }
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
    fn bbox_snap_modes_match_out_near_and_in() {
        use super::{BboxSnap, bbox_window_snapped, vector_bbox_window_snapped};

        assert_eq!(BboxSnap::parse("out").unwrap(), BboxSnap::Out);
        assert_eq!(BboxSnap::parse("IN").unwrap(), BboxSnap::In);
        assert_eq!(BboxSnap::parse(" near ").unwrap(), BboxSnap::Near);
        assert!(BboxSnap::parse("invalid").is_err());

        // [112, 148, 138, 173] over GT [100, 10, 0, 200, 0, -10]:
        // u0=1.2, u1=3.8, v0=2.7, v1=5.2
        let bbox = [112.0, 148.0, 138.0, 173.0];
        let w_out = bbox_window_snapped(&GT, 10, 10, bbox, BboxSnap::Out).unwrap();
        assert_eq!((w_out.x, w_out.y, w_out.width, w_out.height), (1, 2, 3, 4));
        let w_near = bbox_window_snapped(&GT, 10, 10, bbox, BboxSnap::Near).unwrap();
        assert_eq!((w_near.x, w_near.y, w_near.width, w_near.height), (1, 3, 3, 2));
        let w_in = bbox_window_snapped(&GT, 10, 10, bbox, BboxSnap::In).unwrap();
        assert_eq!((w_in.x, w_in.y, w_in.width, w_in.height), (2, 3, 1, 2));

        // Half-pixel tie-breaking in Near: exact 0.5 breaks outward, >0.5 rounds inward.
        let w_tie = bbox_window_snapped(&GT, 10, 10, [115.0, 145.0, 135.0, 175.0], BboxSnap::Near).unwrap();
        assert_eq!((w_tie.x, w_tie.y, w_tie.width, w_tie.height), (1, 2, 3, 4));
        let w_past = bbox_window_snapped(&GT, 10, 10, [115.01, 145.01, 134.99, 174.99], BboxSnap::Near).unwrap();
        assert_eq!((w_past.x, w_past.y, w_past.width, w_past.height), (2, 3, 1, 2));
        // Fractional-resolution half-pixel tie where `(bbox - gt[0]) / gt[1]` incurs binary64 round-trip error.
        let gt_frac = [100.0, 0.1, 0.0, 200.0, 0.0, -10.0];
        let w_frac_tie = bbox_window_snapped(&gt_frac, 10, 10, [100.15, 145.0, 100.35, 175.0], BboxSnap::Near).unwrap();
        assert_eq!((w_frac_tie.x, w_frac_tie.y, w_frac_tie.width, w_frac_tie.height), (1, 2, 3, 4));
        // Large coordinate-to-resolution ratios (sub-mm UTM easting and mm UTM northing).
        let gt_east = [500000.0, 0.0001, 0.0, 200.0, 0.0, -10.0];
        let w_east_tie = bbox_window_snapped(&gt_east, 10, 10, [500000.00015, 145.0, 500000.00035, 175.0], BboxSnap::Near).unwrap();
        assert_eq!((w_east_tie.x, w_east_tie.y, w_east_tie.width, w_east_tie.height), (1, 2, 3, 4));
        let w_east_past = bbox_window_snapped(&gt_east, 10, 10, [500000.0001501, 145.01, 500000.0003499, 174.99], BboxSnap::Near).unwrap();
        assert_eq!((w_east_past.x, w_east_past.y, w_east_past.width, w_east_past.height), (2, 3, 1, 2));

        let gt_north = [100.0, 10.0, 0.0, 4480000.0, 0.0, -0.001];
        let w_north_tie = bbox_window_snapped(&gt_north, 10, 10, [115.0, 4479999.9945, 135.0, 4479999.9975], BboxSnap::Near).unwrap();
        assert_eq!((w_north_tie.x, w_north_tie.y, w_north_tie.width, w_north_tie.height), (1, 2, 3, 4));
        let w_north_past =
            bbox_window_snapped(&gt_north, 10, 10, [115.01, 4479999.994501, 134.99, 4479999.997499], BboxSnap::Near).unwrap();
        assert_eq!((w_north_past.x, w_north_past.y, w_north_past.width, w_north_past.height), (2, 3, 1, 2));

        // Symmetric 0.001-pixel edge tolerance in In.
        let w_in_tol = bbox_window_snapped(&GT, 10, 10, [110.005, 149.995, 129.995, 180.005], BboxSnap::In).unwrap();
        assert_eq!((w_in_tol.x, w_in_tol.y, w_in_tol.width, w_in_tol.height), (1, 2, 2, 3));

        // Empty snapped windows error in In and Near.
        assert!(bbox_window_snapped(&GT, 10, 10, [112.0, 152.0, 118.0, 158.0], BboxSnap::In).is_err());
        assert!(bbox_window_snapped(&GT, 10, 10, [115.1, 155.1, 124.9, 164.9], BboxSnap::Near).is_err());

        // Out-of-bounds bbox rejected across all 3 modes.
        for snap in [BboxSnap::Out, BboxSnap::In, BboxSnap::Near] {
            assert!(bbox_window_snapped(&GT, 10, 10, [96.0, 150.0, 130.0, 180.0], snap).is_err());
        }

        // vector_bbox_window_snapped across Out, Near, In.
        let layer = poly_layer(Some(32613), &[(112.0, 148.0), (138.0, 148.0), (138.0, 173.0), (112.0, 173.0), (112.0, 148.0)]);
        let srs = SpatialRef::from_epsg(32613).unwrap();
        assert_eq!(vector_bbox_window_snapped(&GT, 10, 10, &srs, &layer, BboxSnap::Out).unwrap(), w_out);
        assert_eq!(vector_bbox_window_snapped(&GT, 10, 10, &srs, &layer, BboxSnap::Near).unwrap(), w_near);
        assert_eq!(vector_bbox_window_snapped(&GT, 10, 10, &srs, &layer, BboxSnap::In).unwrap(), w_in);
    }

    #[test]
    fn unknown_raster_crs_skips_transform() {
        let layer = poly_layer(Some(4326), &[(500000.0, 4430000.0), (510000.0, 4430000.0), (510000.0, 4440000.0), (500000.0, 4430000.0)]);
        let unknown = SpatialRef::default();
        assert!(unknown.is_unknown());
        // GDAL 3.13.3 ignores -projwin_srs here and gives 100x100 at origin (500000, 4440000).
        // GDAL warns: "-projwin_srs ignored since the dataset has no projection."
        let (w, warnings) = crate::warnings::capture(|| vector_bbox_window(&UTM_GT, 1200, 600, &unknown, &layer).unwrap());
        assert_eq!((w.x, w.y, w.width, w.height), (600, 400, 100, 100));
        assert!(warnings.iter().any(|w| w.contains("the raster has none")), "{warnings:?}");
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

    // Clips and clip regions need vector-ops.
    #[cfg(feature = "vector-ops")]
    mod clips {
        use super::super::{ClipExtent, RasterClipOptions, clip, clip_lazy, clip_window};
        use super::*;
        use crate::ops::vector_clip::ClipRegion;
        use crate::{DataType, LazyRaster, Raster, RasterConfig, RasterDataset, Window};

        /// 40x30 Byte raster of 10 m pixels on EPSG:32613 from (500000, 4440000), nodata 255; pixel
        /// `(col, row)` holds `(row * 40 + col) % 200 + 1`. The GDAL 3.13.3 references below clip the
        /// same raster as a GeoTIFF with `gdal raster clip`.
        fn utm_raster() -> RasterDataset {
            let cfg = RasterConfig {
                cols: 40,
                rows: 30,
                bands: 1,
                x_min: 500000.0,
                y_min: 4439700.0,
                cell_size: 10.0,
                cell_size_y: Some(10.0),
                nodata: 255.0,
                data_type: DataType::U8,
                crs: crate::raster::CrsInfo::from_epsg(32613),
                metadata: vec![],
            };
            let data = (0..1200).map(|i| (i % 200 + 1) as f64).collect();
            RasterDataset::new(Raster::from_data(cfg, data).unwrap(), true)
        }

        fn opts(extent: ClipExtent) -> RasterClipOptions {
            RasterClipOptions { extent, only_bbox: false, allow_outside: false, add_alpha: false }
        }

        /// `(cols, rows, bands, origin, valid pixels of band 1, sum of band 1)`.
        fn summary(d: &RasterDataset) -> (usize, usize, usize, (f64, f64), usize, f64) {
            let v = d.raster.data.to_f64_vec();
            let n = d.raster.cols * d.raster.rows;
            let gt = d.geo_transform();
            (
                d.raster.cols,
                d.raster.rows,
                d.raster.bands,
                (gt[0], gt[3]),
                v[..n].iter().filter(|&&x| x != 255.0).count(),
                v[..n].iter().sum(),
            )
        }

        // Known difference from GDAL 3.13.3: with the vertex at (500255, 4439880) the triangle's edges
        // run exactly through pixel corners, and GDAL's warp-cutline burn keeps 183 pixels where its
        // own `gdal_rasterize -at` and terrio's all-touched burner keep 182, as terrio's raster-clip does.
        // The fixture moves that vertex to (500257, 4439881), where all agree.
        const TRIANGLE_UTM: &str = "POLYGON((500055 4439930,500257 4439881,500155 4439760,500055 4439930))";
        const TRIANGLE_WGS: &str =
            "POLYGON((-104.999354634 40.109673318,-104.996984401 40.109231808,-104.998181283 40.108141667,-104.999354634 40.109673318))";

        fn region(wkt: &str, epsg: u32) -> ClipExtent {
            ClipExtent::Region(ClipRegion::parse(wkt, Some(SpatialRef::from_epsg(epsg).unwrap())).unwrap())
        }

        #[test]
        fn clip_bbox_in_raster_crs_snaps_outward() {
            // gdal raster clip --bbox 500055,4439720,500255,4439900
            let out = clip(&utm_raster(), &opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None))).unwrap();
            assert_eq!(summary(&out), (21, 18, 1, (500050.0, 4439900.0), 378, 33768.0));
        }

        /// `gdal raster clip` 3.13.3 of the raster with these items keeps them for each extent smaller
        /// than the raster, but the band's statistics, and `NITF_BLOCKA_*` in a window. It also keeps
        /// the dataset's `STATISTICS_MEAN`, which terrio leaves out.
        #[test]
        fn a_clip_keeps_dataset_and_band_items() {
            let own = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
            let mut ds = utm_raster();
            ds.raster.metadata = own(&[
                ("SENSOR", "ETM"),
                ("CACHE_PATH", "/c"),
                ("NITF_BLOCKA_1", "x"),
                ("STATISTICS_MEAN", "9"),
                ("BAND_1#LEVEL", "3"),
                ("NC_GLOBAL#title", "t"),
            ]);
            ds.band_metadata = vec![crate::BandMetadata { items: own(&[("GAIN", "2"), ("STATISTICS_MEAN", "9")]), ..Default::default() }];
            let bbox = ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None);
            let mut lazy = LazyRaster::from(ds.clone());
            // A bbox smaller than the raster drops `CACHE_PATH` and `NITF_BLOCKA_*` (in `translate`);
            // a polygon clip is a warp, so it drops `CACHE_PATH` and keeps `NITF_BLOCKA_*`.
            let bbox_mem = own(&[("SENSOR", "ETM"), ("STATISTICS_MEAN", "9"), ("BAND_1#LEVEL", "3"), ("NC_GLOBAL#title", "t")]);
            let bbox_lazy = own(&[("SENSOR", "ETM")]);
            let poly_kept = own(&[("SENSOR", "ETM"), ("NITF_BLOCKA_1", "x")]);
            for (extent, in_memory, lazy_expected) in
                [(bbox, bbox_mem, bbox_lazy), (region(TRIANGLE_UTM, 32613), poly_kept.clone(), poly_kept)]
            {
                assert_eq!(clip(&ds, &opts(extent.clone())).unwrap().raster.metadata, in_memory, "{extent:?}");
                let out = clip_lazy(&mut lazy, &opts(extent.clone())).unwrap().0;
                assert_eq!(out.raster.metadata, lazy_expected, "{extent:?}");
                assert_eq!(out.band_metadata[0].items, own(&[("GAIN", "2")]), "{extent:?}");
            }
            ds.raster.metadata = own(&[("SENSOR", "ETM"), ("NITF_BLOCKA_1", "x"), ("TERRIO#X", "1"), ("STATISTICS_MEAN", "9")]);
            let mut lazy = LazyRaster::from(ds);
            let window = clip_window(&mut lazy, Window::new(5, 5, 4, 4)).unwrap().header();
            assert_eq!(window.raster.metadata, own(&[("SENSOR", "ETM")]));
            let whole = clip_window(&mut lazy, Window::full(40, 30)).unwrap().header();
            assert_eq!(whole.raster.metadata, own(&[("SENSOR", "ETM"), ("NITF_BLOCKA_1", "x")]));
        }

        /// GDAL 3.13.3 warns and clips in the raster's coordinates: "-projwin_srs ignored since the
        /// dataset has no projection" for a bbox, "the input vector layer has a SRS, but the source
        /// raster dataset does not" for a polygon.
        #[test]
        fn an_extent_with_a_crs_on_a_raster_without_one_warns() {
            let mut ds = utm_raster();
            ds.raster.crs = Default::default();
            let bbox = ClipExtent::Bbox([500050.0, 4439720.0, 500250.0, 4439900.0], Some(SpatialRef::from_epsg(32613).unwrap()));
            for extent in [bbox, region("POLYGON((500050 4439720,500250 4439720,500150 4439900,500050 4439720))", 32613)] {
                let (out, warnings) = crate::warnings::capture(|| clip(&ds, &opts(extent)).unwrap());
                assert_eq!(out.geo_transform()[0], 500050.0);
                assert!(warnings.iter().any(|w| w.contains("the raster has none")), "{warnings:?}");
            }
            let (_, warnings) =
                crate::warnings::capture(|| clip(&ds, &opts(ClipExtent::Bbox([500050.0, 4439720.0, 500250.0, 4439900.0], None))).unwrap());
            assert!(warnings.is_empty(), "{warnings:?}");
        }

        #[test]
        fn clip_bbox_in_other_crs_uses_densified_bounds() {
            // gdal raster clip --bbox -104.9993,40.1081,-104.9970,40.1097 --bbox-crs EPSG:4326
            let b = ClipExtent::Bbox([-104.9993, 40.1081, -104.9970, 40.1097], Some(SpatialRef::from_epsg(4326).unwrap()));
            assert_eq!(summary(&clip(&utm_raster(), &opts(b)).unwrap()), (21, 19, 1, (500050.0, 4439940.0), 399, 39984.0));
        }

        #[test]
        fn clip_only_bbox_of_other_crs_region_keeps_its_envelope() {
            // gdal raster clip --geometry <triangle> --geometry-crs EPSG:4326 --only-bbox
            let o = RasterClipOptions { only_bbox: true, ..opts(region(TRIANGLE_WGS, 4326)) };
            assert_eq!(summary(&clip(&utm_raster(), &o).unwrap()), (21, 17, 1, (500050.0, 4439930.0), 357, 35112.0));
        }

        #[test]
        fn clip_mask_keeps_touched_pixels_and_sets_the_rest_to_nodata() {
            // gdal raster clip --geometry <triangle> --geometry-crs EPSG:32613 (and EPSG:4326)
            for (wkt, epsg) in [(TRIANGLE_UTM, 32613), (TRIANGLE_WGS, 4326)] {
                let out = clip(&utm_raster(), &opts(region(wkt, epsg))).unwrap();
                let (c, r, b, origin, valid, _) = summary(&out);
                assert_eq!((c, r, b, origin, valid), (21, 17, 1, (500050.0, 4439930.0), 183), "{epsg}");
                assert_eq!(out.raster.nodata, 255.0);
            }
            let s = summary(&clip(&utm_raster(), &opts(region(TRIANGLE_UTM, 32613))).unwrap());
            assert_eq!(s.5, 61904.0);
        }

        #[test]
        fn clip_add_alpha_adds_a_band_that_is_opaque_inside_the_region() {
            // gdal raster clip --geometry <triangle> --geometry-crs EPSG:32613 --add-alpha
            let o = RasterClipOptions { add_alpha: true, ..opts(region(TRIANGLE_UTM, 32613)) };
            let out = clip(&utm_raster(), &o).unwrap();
            let v = out.raster.data.to_f64_vec();
            let n = 21 * 17;
            assert_eq!((out.raster.bands, v.len()), (2, 2 * n));
            assert_eq!(v[n..].iter().filter(|&&a| a != 0.0).count(), 183);
            assert_eq!(v[..n].iter().sum::<f64>(), 17534.0);
        }

        #[test]
        fn clip_rectangle_with_add_alpha_goes_through_warp() {
            // gdal raster clip --bbox 500055,4439720,500255,4439900 --add-alpha
            let o = RasterClipOptions { add_alpha: true, ..opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None)) };
            let out = clip(&utm_raster(), &o).unwrap();
            let v = out.raster.data.to_f64_vec();
            let n = 21 * 18;
            assert_eq!((out.raster.bands, out.geo_transform()[3]), (2, 4439900.0));
            assert_eq!((v[..n].iter().sum::<f64>(), v[n..].iter().filter(|&&a| a != 0.0).count()), (33768.0, 378));
        }

        #[test]
        fn clip_rectangular_region_is_clipped_as_a_bbox() {
            let wkt = "POLYGON((500055 4439720,500255 4439720,500255 4439900,500055 4439900,500055 4439720))";
            let out = clip(&utm_raster(), &opts(region(wkt, 32613))).unwrap();
            assert_eq!(summary(&out), (21, 18, 1, (500050.0, 4439900.0), 378, 33768.0));
        }

        #[test]
        fn clip_extent_outside_the_raster_errors_unless_allowed() {
            // gdal raster clip --bbox 499900,4439600,500255,4439900 -> error "falls partially outside";
            // with --allow-bbox-outside-source: 36x30 at (499900, 4439900), 520 valid pixels.
            let b = ClipExtent::Bbox([499900.0, 4439600.0, 500255.0, 4439900.0], None);
            assert!(matches!(clip(&utm_raster(), &opts(b.clone())), Err(Error::InvalidArgument(_))));
            let allowed = RasterClipOptions { allow_outside: true, ..opts(b) };
            assert_eq!(summary(&clip(&utm_raster(), &allowed).unwrap()), (36, 30, 1, (499900.0, 4439900.0), 520, 191420.0));
        }

        /// GDAL 3.13.3's `gdal raster clip --geometry` compares a polygon's envelope with the raster's
        /// extent exactly: an envelope on the edge is accepted, and one past it by 1e-9 m is refused.
        #[test]
        fn a_polygon_envelope_past_the_raster_edge_by_float_noise_is_refused() {
            let triangle = |west: f64| region(&format!("POLYGON(({west} 4439800,500200 4439990,500300 4439750,{west} 4439800))"), 32613);
            assert!(clip(&utm_raster(), &opts(triangle(500000.0))).is_ok());
            let e = clip(&utm_raster(), &opts(triangle(500000.0 - 1e-9))).unwrap_err();
            assert!(e.to_string().contains("outside"), "{e}");
        }

        #[test]
        fn clip_mask_outside_the_raster_errors_unless_allowed() {
            // gdal raster clip --geometry <triangle reaching x=499950> --geometry-crs EPSG:32613:
            // error; with --allow-bbox-outside-source: 31x17 at (499950, 4439930), 242 valid pixels.
            let wkt = "POLYGON((499950 4439930,500257 4439881,500155 4439760,499950 4439930))";
            assert!(clip(&utm_raster(), &opts(region(wkt, 32613))).is_err());
            let allowed = RasterClipOptions { allow_outside: true, ..opts(region(wkt, 32613)) };
            let s = summary(&clip(&utm_raster(), &allowed).unwrap());
            assert_eq!((s.0, s.1, s.3, s.4), (31, 17, (499950.0, 4439930.0), 242));
        }

        #[test]
        fn clip_of_a_bottom_up_or_east_to_west_raster_is_not_supported() {
            let bbox = opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None));
            for (gt, message) in [
                ([500000.0, 10.0, 0.0, 4439700.0, 0.0, 10.0], "bottom-up raster"),
                ([500400.0, -10.0, 0.0, 4440000.0, 0.0, -10.0], "columns do not run west to east"),
            ] {
                let mut d = utm_raster();
                d.set_geo_transform(gt);
                let e = clip(&d, &bbox).unwrap_err();
                assert!(e.to_string().contains(message), "{e}");
            }
        }

        // GDAL 3.13.3 `gdal raster clip --like g.geojson --only-bbox` over the UTM grid.
        fn layer_of(wkts: &[&str]) -> Layer {
            let mut l = Layer::new("g").with_crs_epsg(4326);
            for w in wkts {
                let csv = format!("WKT\n\"{w}\"\n").into_bytes();
                let g = crate::memory::open_vector_bytes(csv, "g.csv", &Default::default()).unwrap().layers[0].features[0]
                    .geometry
                    .clone()
                    .unwrap();
                l.add_feature(Some(g), &[]).unwrap();
            }
            l
        }
        const TRI: &str = "POLYGON ((-104.9 40.1, -104.8 40.1, -104.8 40.2, -104.9 40.1))";

        #[test]
        fn point_and_line_layers_have_no_clipping_geometry() {
            // GDAL: "Non-polygonal geometry ... will be ignored", then "No clipping geometry found".
            let utm = SpatialRef::from_epsg(32613).unwrap();
            for w in ["POINT (-104.8 40.2)", "LINESTRING (-104.9 40.2, -104.7 40.2)", "MULTIPOINT ((-104.9 40.1), (-104.7 40.3))"] {
                assert!(matches!(vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer_of(&[w])), Err(Error::InvalidArgument(_))), "{w}");
            }
        }

        #[test]
        fn points_beside_polygons_are_ignored() {
            // GDAL: 86x112 at origin (508500, 4450000), the triangle's window alone.
            let utm = SpatialRef::from_epsg(32613).unwrap();
            let w = vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer_of(&[TRI, "POINT (-104.5 40.4)"])).unwrap();
            assert_eq!((w.x, w.y, w.width, w.height), (685, 300, 86, 112));
        }

        #[test]
        fn a_collection_with_a_polygon_counts_whole() {
            // GDAL: 343x335 at origin (508400, 4472300); the collection's point widens the window.
            let utm = SpatialRef::from_epsg(32613).unwrap();
            let gc = format!("GEOMETRYCOLLECTION ({TRI}, POINT (-104.5 40.4))");
            let w = vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer_of(&[&gc])).unwrap();
            assert_eq!((w.x, w.y, w.width, w.height), (684, 77, 343, 335));
        }

        #[test]
        fn a_template_collection_with_a_point_widens_only_bbox_and_cannot_mask() {
            // GDAL 3.13.3 `gdal raster clip --like template.geojson --only-bbox` of a collection of
            // TRIANGLE_UTM and POINT (500350 4439720) gives 30x21 at (500050, 4439930); without
            // `--only-bbox` it fails with "Cannot open GEOMETRYCOLLECTION (...)".
            let gc = format!("GEOMETRYCOLLECTION ({TRIANGLE_UTM}, POINT (500350 4439720))");
            let template = layer_of(&[&gc]).with_crs_epsg(32613);
            let extent = ClipExtent::Region(ClipRegion::from_layer(&template).unwrap());
            let ds = utm_raster();
            let out = clip(&ds, &RasterClipOptions { only_bbox: true, ..opts(extent.clone()) }).unwrap();
            assert_eq!((out.raster.cols, out.raster.rows), (30, 21));
            let gt = out.geo_transform();
            assert_eq!((gt[0], gt[3]), (500050.0, 4439930.0));
            for add_alpha in [false, true] {
                let e = clip(&ds, &RasterClipOptions { add_alpha, ..opts(extent.clone()) });
                assert!(matches!(e, Err(Error::InvalidArgument(_))), "add_alpha={add_alpha}");
            }
        }

        #[test]
        fn a_zero_area_polygon_is_invalid() {
            // GDAL: "Geometry of feature 0 ... is invalid".
            let utm = SpatialRef::from_epsg(32613).unwrap();
            let flat = "POLYGON ((-104.9 40.2, -104.7 40.2, -104.8 40.2, -104.9 40.2))";
            assert!(matches!(vector_bbox_window(&UTM_GT, 1200, 600, &utm, &layer_of(&[flat])), Err(Error::InvalidArgument(_))));
        }

        fn same(a: &RasterDataset, b: &RasterDataset, what: &str) {
            assert_eq!((a.raster.cols, a.raster.rows, a.raster.bands), (b.raster.cols, b.raster.rows, b.raster.bands), "{what}");
            assert_eq!(a.geo_transform(), b.geo_transform(), "{what}");
            assert_eq!((a.raster.nodata, a.has_nodata), (b.raster.nodata, b.has_nodata), "{what}");
            assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{what}");
            assert!(a.crs().same_as(&b.crs()), "{what}");
        }

        /// The raster written as a GeoTIFF, with an internal mask when `mask` and 8x8 tiles.
        fn tiff(mask: bool) -> Vec<u8> {
            let m = mask.then(|| (0..1200).map(|i| u8::from(i % 7 != 0)).collect());
            let o = crate::RasterWriteOptions { tile_size: Some(16), mask: m, ..Default::default() };
            crate::memory::write_raster_bytes(&utm_raster(), "a.tif", &o).unwrap()
        }

        #[test]
        fn clip_lazy_origin_is_whole_pixels_from_the_source_origin() {
            // The USGS 1-arc-second grid: a window's origin plus an offset rounds differently from the
            // source's origin plus the whole offset, which GDAL computes.
            let (x0, y0, px) = (-106.001_666_667_082_42, 40.001_666_666_984_02, 0.000277777778036);
            let py = 0.000277777777787;
            let cfg = RasterConfig {
                cols: 3000,
                rows: 3000,
                bands: 1,
                x_min: x0,
                y_min: y0 - 3000.0 * py,
                cell_size: px,
                cell_size_y: Some(py),
                nodata: 255.0,
                data_type: DataType::U8,
                crs: crate::raster::CrsInfo::from_epsg(4269),
                metadata: vec![],
            };
            let ds = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 9_000_000]).unwrap(), true);
            let bytes =
                crate::memory::write_raster_bytes(&ds, "a.tif", &crate::RasterWriteOptions { tile_size: Some(256), ..Default::default() })
                    .unwrap();
            let mut lazy = crate::memory::open_raster_lazy_bytes(bytes, "a.tif").unwrap();
            let gt = lazy.header().geo_transform();
            for i in 0..40 {
                let (dx, dy) = (f64::from(i) * 0.0051, f64::from(i) * 0.0029);
                let bbox = [-105.7 + dx, 39.7 + dy, -105.6 + dx, 39.8 + dy];
                let (out, _) = clip_lazy(&mut lazy, &opts(ClipExtent::Bbox(bbox, None))).unwrap();
                let o = out.geo_transform();
                let (col, row) = (((o[0] - gt[0]) / gt[1]).round(), ((o[3] - gt[3]) / gt[5]).round());
                assert_eq!((o[0], o[3]), (gt[0] + col * gt[1], gt[3] + row * gt[5]), "bbox {bbox:?}");
            }
        }

        #[test]
        fn clip_lazy_equals_clip_on_the_loaded_raster() {
            let utm = SpatialRef::from_epsg(32613).unwrap();
            let wgs = SpatialRef::from_epsg(4326).unwrap();
            let cases = [
                ("bbox", opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None))),
                ("bbox_crs", opts(ClipExtent::Bbox([-104.9993, 40.1081, -104.9970, 40.1097], Some(wgs)))),
                ("bbox_utm_crs", opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], Some(utm)))),
                ("only_bbox", RasterClipOptions { only_bbox: true, ..opts(region(TRIANGLE_WGS, 4326)) }),
                ("mask_utm", opts(region(TRIANGLE_UTM, 32613))),
                ("mask_wgs", opts(region(TRIANGLE_WGS, 4326))),
                ("add_alpha", RasterClipOptions { add_alpha: true, ..opts(region(TRIANGLE_UTM, 32613)) }),
                (
                    "rect_alpha",
                    RasterClipOptions { add_alpha: true, ..opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None)) },
                ),
                ("rect_outside_refused", opts(ClipExtent::Bbox([499900.0, 4439800.0, 500100.0, 4440100.0], None))),
                (
                    "rect_outside_allowed",
                    RasterClipOptions { allow_outside: true, ..opts(ClipExtent::Bbox([499900.0, 4439800.0, 500100.0, 4440100.0], None)) },
                ),
                (
                    "rect_far_outside_allowed",
                    RasterClipOptions { allow_outside: true, ..opts(ClipExtent::Bbox([400000.0, 4339800.0, 400100.0, 4339900.0], None)) },
                ),
                ("mask_outside_refused", opts(region("POLYGON((499950 4439900,500150 4440050,500100 4439800,499950 4439900))", 32613))),
                (
                    "mask_outside_allowed",
                    RasterClipOptions {
                        allow_outside: true,
                        ..opts(region("POLYGON((499950 4439900,500150 4440050,500100 4439800,499950 4439900))", 32613))
                    },
                ),
            ];
            for with_mask in [false, true] {
                for (name, o) in &cases {
                    let whole = crate::memory::open_raster_bytes(tiff(with_mask), "a.tif").unwrap();
                    let mut lazy = crate::memory::open_raster_lazy_bytes(tiff(with_mask), "a.tif").unwrap();
                    let (a, b) = (clip(&whole, o), clip_lazy(&mut lazy, o));
                    let what = format!("{name} mask={with_mask}");
                    match (a, b) {
                        // The polygon and alpha paths apply a masked source's mask, which `clip` (no mask) does not:
                        // the grids are the same, and the pixels too except where the source mask hides them,
                        // which `clip_lazy` leaves empty (alpha 0, or nodata).
                        (Ok(a), Ok((b, none))) if with_mask && (name.contains("alpha") || name.starts_with("mask_")) => {
                            assert!(none.is_none(), "{what}");
                            assert_eq!(
                                (a.raster.cols, a.raster.rows, a.raster.bands),
                                (b.raster.cols, b.raster.rows, b.raster.bands),
                                "{what}"
                            );
                            assert_eq!(a.geo_transform(), b.geo_transform(), "{what}");
                            let (cols, rows, bands) = (b.raster.cols, b.raster.rows, b.raster.bands);
                            let gt = b.geo_transform();
                            let (c0, r0) = (((gt[0] - 500000.0) / 10.0).round() as i64, ((4440000.0 - gt[3]) / 10.0).round() as i64);
                            let (av, bv) = (a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec());
                            let plane = cols * rows;
                            for i in 0..plane {
                                let (c, r) = ((i % cols) as i64, (i / cols) as i64);
                                if valid(c + c0, r + r0) != 0 {
                                    assert!((0..bands).all(|k| av[k * plane + i] == bv[k * plane + i]), "{what} ({c}, {r})");
                                } else if bands == 2 {
                                    assert_eq!(bv[plane + i], 0.0, "{what} ({c}, {r}) alpha");
                                } else {
                                    assert_eq!(bv[i], b.raster.nodata, "{what} ({c}, {r}) nodata");
                                }
                            }
                        }
                        (Ok(a), Ok((b, mask))) => {
                            same(&a, &b, &what);
                            assert_eq!(mask.is_some(), with_mask && !name.contains("alpha"), "{what}");
                        }
                        // A window missing the raster is refused by translate with the window's coordinates,
                        // which are those of the one pixel read.
                        (Err(Error::InvalidArgument(a)), Err(Error::InvalidArgument(b))) => {
                            assert!(name.contains("far") || a == b, "{what}: {a} vs {b}")
                        }
                        (a, b) => panic!("{what}: {:?} vs {:?}", a.map(|_| ()), b.map(|_| ())),
                    }
                }
            }
        }

        /// Pixel `(col, row)` of `tiff(true)` is valid unless its index is a multiple of 7.
        fn valid(col: i64, row: i64) -> u8 {
            if (0..40).contains(&col) && (0..30).contains(&row) && (row * 40 + col) % 7 != 0 { 255 } else { 0 }
        }

        #[test]
        fn clip_lazy_returns_the_window_mask_with_the_outside_masked() {
            let mut lazy = crate::memory::open_raster_lazy_bytes(tiff(true), "a.tif").unwrap();
            // Columns 5..25, rows 10..28 of the source.
            let (ds, mask) = clip_lazy(&mut lazy, &opts(ClipExtent::Bbox([500050.0, 4439720.0, 500250.0, 4439900.0], None))).unwrap();
            assert_eq!((ds.raster.cols, ds.raster.rows), (20, 18));
            let want: Vec<u8> = (10..28).flat_map(|r| (5..25).map(move |c| valid(c, r))).collect();
            assert_eq!(mask.unwrap(), want);
            // Columns -5..15: the five columns outside the source are masked.
            let o = RasterClipOptions { allow_outside: true, ..opts(ClipExtent::Bbox([499950.0, 4439720.0, 500150.0, 4439900.0], None)) };
            let (ds, mask) = clip_lazy(&mut lazy, &o).unwrap();
            assert_eq!((ds.raster.cols, ds.raster.rows), (20, 18));
            let want: Vec<u8> = (10..28).flat_map(|r| (-5..15).map(move |c| valid(c, r))).collect();
            assert_eq!(mask.unwrap(), want);
            let mut plain = crate::memory::open_raster_lazy_bytes(tiff(false), "a.tif").unwrap();
            assert!(clip_lazy(&mut plain, &o).unwrap().1.is_none());
        }

        #[test]
        fn clip_lazy_applies_the_source_mask_to_a_polygon_clip() {
            for add_alpha in [false, true] {
                let o = RasterClipOptions { add_alpha, ..opts(region(TRIANGLE_UTM, 32613)) };
                let mut masked = crate::memory::open_raster_lazy_bytes(tiff(true), "a.tif").unwrap();
                let mut plain = crate::memory::open_raster_lazy_bytes(tiff(false), "a.tif").unwrap();
                let ((m, none), (p, _)) = (clip_lazy(&mut masked, &o).unwrap(), clip_lazy(&mut plain, &o).unwrap());
                assert!(none.is_none());
                assert_eq!((m.raster.cols, m.raster.rows, m.geo_transform()), (p.raster.cols, p.raster.rows, p.geo_transform()));
                let (cols, rows) = (m.raster.cols, m.raster.rows);
                let gt = m.geo_transform();
                let (c0, r0) = (((gt[0] - 500000.0) / 10.0).round() as i64, ((4440000.0 - gt[3]) / 10.0).round() as i64);
                let (mv, pv) = (m.raster.data.to_f64_vec(), p.raster.data.to_f64_vec());
                let plane = cols * rows;
                let mut hidden = 0;
                for r in 0..rows {
                    for c in 0..cols {
                        let i = r * cols + c;
                        let kept = if add_alpha { pv[plane + i] != 0.0 } else { pv[i] != 255.0 };
                        let src_valid = valid(c as i64 + c0, r as i64 + r0) != 0;
                        let (m_valid, same_px) =
                            if add_alpha { (mv[plane + i] != 0.0, mv[i] == pv[i]) } else { (mv[i] != 255.0, mv[i] == pv[i]) };
                        assert_eq!(m_valid, kept && src_valid, "alpha={add_alpha} ({c}, {r})");
                        if m_valid {
                            assert!(same_px, "alpha={add_alpha} ({c}, {r})");
                        } else if kept {
                            hidden += 1;
                        }
                    }
                }
                assert!(hidden > 0, "the mask hides some pixels the polygon keeps");
            }
        }

        /// A warp that splits its output into chunks reads the masked window in parts.
        #[test]
        fn a_masked_window_warped_in_chunks_equals_one_warp() {
            use crate::ops::warp::{WarpOptions, warp_sources};
            use crate::{Window, WindowOptions};
            let mut src = crate::memory::open_raster_lazy_bytes(tiff(true), "a.tif").unwrap();
            let (cols, rows) = (src.width(), src.height());
            let full = Window::full(cols, rows);
            let ds = src.read_window(full, &WindowOptions::default()).unwrap();
            let mask = src.read_mask(full, None).unwrap().unwrap();
            let gt = ds.geo_transform();
            let base = WarpOptions { resolution: Some((gt[1], -gt[5])), ..Default::default() };
            let warp_with = |memory_limit: f64| {
                let o = WarpOptions { memory_limit, ..base.clone() };
                warp_sources(&mut [&mut super::super::clipping::MaskedWindow { ds: &ds, mask: mask.clone(), parts: None }], &o).unwrap()
            };
            let (whole, chunked) = (warp_with(64.0 * 1024.0 * 1024.0), warp_with(1.0));
            assert_eq!(whole.raster.data.to_f64_vec(), chunked.raster.data.to_f64_vec());
            assert!(whole.raster.data.to_f64_vec().contains(&255.0), "the mask hides some pixels");
        }
    }
}
