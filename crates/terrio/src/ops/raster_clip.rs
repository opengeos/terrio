// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalalg_raster_clip.cpp
//     apps/gdalalg_clip_common.cpp
// No code is translated from these sources.

//! `gdal raster clip` (reference: GDAL 3.13.3): [`clip`], and the pixel window of a bounding-box
//! clip, as `gdal raster clip --bbox` computes it.

#[cfg(feature = "vector-ops")]
use super::translate::{TranslateOptions, translate};
#[cfg(feature = "vector-ops")]
use super::warp::{AlphaBand, Cutline, Polygons, WarpOptions, WarpSource, WarpSourceInfo, warp, warp_sources};
use crate::crs::{SpatialRef, Transformer};
use crate::vector::{Geometry, Layer};
use crate::{Error, Result, Window};
#[cfg(feature = "vector-ops")]
use crate::{LazyRaster, RasterDataset, WindowOptions};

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
/// Only the layer's areal features count, as in GDAL's clip template: points and lines are
/// skipped with a warning, and a collection with an areal member counts whole.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the layer has no areal feature, an areal feature is invalid,
/// or the window is rejected by [`bbox_window`]; a CRS transformation error otherwise.
pub fn vector_bbox_window(gt: &[f64; 6], width: usize, height: usize, raster_srs: &SpatialRef, layer: &Layer) -> Result<Window> {
    // The template rules of GDAL's clip: areal features only, valid, at least one.
    // Validity needs the vector-ops geometry engine; without it only the areal filter applies.
    #[cfg(feature = "vector-ops")]
    super::vector_clip::ClipRegion::from_layer(layer)?;
    let areal = layer.features.iter().filter_map(|f| f.geometry.as_ref()).filter(|g| is_areal(g));
    let ext = crate::vector::extent_of(areal.filter_map(|g| g.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)))
        .ok_or_else(|| Error::InvalidArgument("no clipping geometry found: the layer has no polygons".to_string()))?;
    let layer_srs = SpatialRef::from_layer(layer);
    let ext = bounds_in(ext, &layer_srs, raster_srs)?;
    bbox_window(gt, width, height, [ext.0, ext.1, ext.2, ext.3])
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

/// `ext` in `to`, densified as GDAL does, when both CRSs are known and differ.
fn bounds_in(ext: (f64, f64, f64, f64), from: &SpatialRef, to: &SpatialRef) -> Result<(f64, f64, f64, f64)> {
    if !to.is_unknown() && !from.is_unknown() && !to.same_as(from) { Transformer::new(from, to)?.transform_bounds(ext) } else { Ok(ext) }
}

#[cfg(feature = "vector-ops")]
/// What [`clip`] keeps of a raster.
#[derive(Debug, Clone)]
pub enum ClipExtent {
    /// A bounding box `[xmin, ymin, xmax, ymax]` in the given CRS, the raster's when `None`
    /// (`--bbox`, `--bbox-crs`).
    Bbox([f64; 4], Option<SpatialRef>),
    /// A polygon or multipolygon, in its own CRS when it has one, else the raster's
    /// (`--geometry`, `--like`).
    Region(super::vector_clip::ClipRegion),
}

#[cfg(feature = "vector-ops")]
/// Options for [`clip`], named after `gdal raster clip`'s.
#[derive(Debug, Clone)]
pub struct RasterClipOptions {
    /// What to keep.
    pub extent: ClipExtent,
    /// Clip to the extent's bounding box instead of masking by the polygon (`--only-bbox`).
    pub only_bbox: bool,
    /// Let the extent reach beyond the raster (`--allow-bbox-outside-source`); an error otherwise.
    pub allow_outside: bool,
    /// Add an alpha band that is 0 outside the polygon (`--add-alpha`).
    pub add_alpha: bool,
}

#[cfg(feature = "vector-ops")]
/// Clips a north-up raster as `gdal raster clip` does (reference: GDAL 3.13.3).
///
/// A rectangle (a bbox, an `only_bbox` region, or a region that is itself an axis-aligned
/// rectangle) is a [`translate`] of the window it covers, with the extent's corners transformed
/// with 21 points per edge. Any other region, and any extent with `add_alpha`, is a [`warp`] at the
/// source resolution onto the region's envelope snapped to whole pixels (within 0.001 pixel),
/// with every pixel the region touches kept and the others set to nodata, or to 0 without one.
///
/// A bottom-up raster is not supported.
///
/// # Errors
///
/// [`Error::InvalidArgument`] for a raster without a finite north-up geotransform, a bottom-up
/// raster, an empty region, or an extent not inside the raster unless `allow_outside`.
pub fn clip(ds: &RasterDataset, o: &RasterClipOptions) -> Result<RasterDataset> {
    let plan = Plan::new(&ds.geo_transform(), ds.crs(), o)?;
    plan.check_inside(&ds.raster.extent(), ds.raster.cols, ds.raster.rows, o)?;
    plan.run(ds, o, None)
}

#[cfg(feature = "vector-ops")]
/// [`clip`] of a raster read by window: only the pixels the clip needs are read, and the result
/// is that of [`clip`] on the whole raster, plus the source's dataset mask.
///
/// A rectangle clip returns the mask of the result's grid (255 valid, 0 invalid, row by row;
/// pixels outside the source, when `allow_outside` pads, are 0), or `None` when the source has
/// none. A polygon or `add_alpha` clip applies the mask as `gdalwarp` does: masked source pixels
/// become nodata, or alpha 0, and the mask returned is `None`.
///
/// # Errors
///
/// As [`clip`], plus any error of reading the window.
pub fn clip_lazy(src: &mut LazyRaster, o: &RasterClipOptions) -> Result<(RasterDataset, Option<Vec<u8>>)> {
    let h = src.header();
    let (cols, rows) = (h.raster.cols, h.raster.rows);
    let gt = h.geo_transform();
    let plan = Plan::new(&gt, h.crs(), o)?;
    plan.check_inside(&h.raster.extent(), cols, rows, o)?;
    // The envelope in pixels, a margin around it for the rounding of translate and of the warp's
    // snapping, clamped to the grid. Outside the grid the in-memory path pads, as `clip` does.
    const MARGIN: f64 = 2.;
    let (px, py) = (gt[1], -gt[5]);
    let e = plan.src_env;
    let lo = |v: f64, n: usize| (v.floor() - MARGIN).clamp(0., n as f64);
    let hi = |v: f64, n: usize| (v.ceil() + MARGIN).clamp(0., n as f64);
    let (x0, x1) = (lo((e.0 - gt[0]) / px, cols), hi((e.2 - gt[0]) / px, cols));
    let (y0, y1) = (lo((gt[3] - e.3) / py, rows), hi((gt[3] - e.1) / py, rows));
    // A window that misses the grid reads one pixel, which the path pads away.
    let (x0, y0) = (x0.min(cols as f64 - 1.) as usize, y0.min(rows as f64 - 1.) as usize);
    let window =
        Window { x: x0, y: y0, width: ((x1 as usize).saturating_sub(x0)).max(1), height: ((y1 as usize).saturating_sub(y0)).max(1) };
    let ds = src.read_window(window, &WindowOptions::default())?;
    let rect = plan.rect && !o.add_alpha;
    // A source that reports a mask must give one: a polygon clip never drops it silently.
    let window_mask = if rect || !LazyRaster::has_mask(src) {
        None
    } else {
        Some(src.read_mask(window, None)?.ok_or_else(|| Error::InvalidData("the source's mask vanished".into()))?)
    };
    let mut out = plan.run(&ds, o, window_mask)?;
    // The result sits whole pixels from the window; place it whole pixels from the source's origin,
    // as GDAL does (`origin + offset * size`), not by adding the window's rounded origin.
    let (w, mut r) = (ds.geo_transform(), out.geo_transform());
    r[0] = gt[0] + (x0 as f64 + ((r[0] - w[0]) / gt[1]).round()) * gt[1];
    r[3] = gt[3] + (y0 as f64 + ((r[3] - w[3]) / gt[5]).round()) * gt[5];
    out.set_geo_transform(r);
    let mask = if rect && LazyRaster::has_mask(src) { Some(result_mask(src, &out, cols, rows)?) } else { None };
    Ok((out, mask))
}

#[cfg(feature = "vector-ops")]
/// The source's mask over the grid of `out`, a window of the source possibly reaching past it:
/// 255 or 0 from the source, 0 outside it.
fn result_mask(src: &mut LazyRaster, out: &RasterDataset, cols: usize, rows: usize) -> Result<Vec<u8>> {
    let (gt, r) = (src.header().geo_transform(), out.geo_transform());
    let (w, h) = (out.raster.cols as i64, out.raster.rows as i64);
    let (c0, r0) = (((r[0] - gt[0]) / gt[1]).round() as i64, ((r[3] - gt[3]) / gt[5]).round() as i64);
    let (x0, y0, x1, y1) = (c0.max(0), r0.max(0), (c0 + w).min(cols as i64), (r0 + h).min(rows as i64));
    let mut mask = vec![0u8; (w * h) as usize];
    if x1 > x0 && y1 > y0 {
        let win = Window::new(x0 as usize, y0 as usize, (x1 - x0) as usize, (y1 - y0) as usize);
        let inner = src.read_mask(win, None)?.ok_or_else(|| Error::InvalidData("the source's mask vanished".into()))?;
        for (i, row) in inner.chunks((x1 - x0) as usize).enumerate() {
            let at = ((y0 - r0) as usize + i) * w as usize + (x0 - c0) as usize;
            mask[at..at + row.len()].copy_from_slice(row);
        }
    }
    Ok(mask)
}

#[cfg(feature = "vector-ops")]
/// A window already read, with its dataset mask, as a warp source: the warp applies the mask
/// without reading the rest of the source.
struct MaskedWindow<'a> {
    ds: &'a RasterDataset,
    mask: Vec<u8>,
    /// The window as a reader, made on the first partial read (a warp split into chunks).
    parts: Option<LazyRaster>,
}

#[cfg(feature = "vector-ops")]
impl WarpSource for MaskedWindow<'_> {
    fn info(&mut self) -> Result<WarpSourceInfo> {
        Ok(WarpSourceInfo { raster: self.ds.clone(), overviews: Vec::new() })
    }
    fn has_mask(&mut self) -> Result<bool> {
        Ok(true)
    }
    fn read_mask(&mut self, window: Window, _overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        let cols = self.ds.raster.cols;
        let mut out = Vec::with_capacity(window.width * window.height);
        for row in window.y..window.y + window.height {
            out.extend_from_slice(&self.mask[row * cols + window.x..row * cols + window.x + window.width]);
        }
        Ok(Some(out))
    }
    fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
        if window == Window::full(self.ds.raster.cols, self.ds.raster.rows) {
            return Ok(self.ds.clone());
        }
        self.parts.get_or_insert_with(|| LazyRaster::from(self.ds.clone())).read_window(window, options)
    }
}

#[cfg(feature = "vector-ops")]
/// What a clip keeps, worked out from the geotransform and CRS alone.
struct Plan {
    polygons: Polygons,
    /// The extent's CRS, `None` for the raster's.
    crs: Option<SpatialRef>,
    /// The extent's envelope, in `crs`.
    env: (f64, f64, f64, f64),
    /// The envelope in the raster's CRS.
    src_env: (f64, f64, f64, f64),
    gt: [f64; 6],
    rect: bool,
}

#[cfg(feature = "vector-ops")]
impl Plan {
    fn new(gt: &[f64; 6], ds_crs: SpatialRef, o: &RasterClipOptions) -> Result<Plan> {
        let invalid = |s: &str| Error::InvalidArgument(s.to_string());
        if !gt.iter().all(|v| v.is_finite()) {
            return Err(invalid("raster clip requires a finite geotransform"));
        }
        if gt[2] != 0. || gt[4] != 0. {
            return Err(invalid("raster clip of a raster whose geotransform has rotation terms is not supported"));
        }
        if gt[1] <= 0. || gt[5] > 0. {
            return Err(invalid("raster clip of a bottom-up raster is not supported"));
        }
        let (mut polygons, crs, extra) = match &o.extent {
            ClipExtent::Bbox(b, crs) => {
                let r = super::vector_clip::ClipRegion::bbox(*b, crs.clone())?;
                (region_polygons(&r.geometry), r.crs, None)
            }
            ClipExtent::Region(r) => (region_polygons(&r.geometry), r.crs.clone(), r.dropped_extent),
        };
        let mut env = envelope(&polygons).ok_or_else(|| invalid("the clip region has no polygon"))?;
        // GDAL's template is the union of its features, so a collection's points and lines stay in
        // it: they widen the bounding box, and a cutline of such a union cannot be opened.
        if let Some(x) = extra {
            if !o.only_bbox {
                return Err(invalid("the clip template has points or lines in a collection, which cannot be a cutline; use only_bbox"));
            }
            env = (env.0.min(x.0), env.1.min(x.1), env.2.max(x.2), env.3.max(x.3));
        }
        if o.only_bbox {
            polygons = vec![vec![rect_ring(env)]];
        }
        let from = crs.clone().unwrap_or_else(|| ds_crs.clone());
        let rect = polygons.len() == 1 && polygons[0].len() == 1 && is_rectangle(&polygons[0][0]);
        let mut src_env = env;
        if rect && !o.add_alpha {
            src_env = bounds_in(env, &from, &ds_crs)?;
        } else if !from.is_unknown() && !ds_crs.is_unknown() && !from.same_as(&ds_crs) {
            // The envelope from the transformed vertices, as GDAL takes it.
            let t = Transformer::new(&from, &ds_crs)?;
            let mut pts: Vec<(f64, f64)> = polygons.iter().flatten().flatten().copied().collect();
            t.transform_slice(&mut pts)?;
            src_env = envelope(&vec![vec![pts]]).ok_or_else(|| invalid("the clip region has no polygon"))?;
        }
        Ok(Plan { polygons, crs, env, src_env, gt: *gt, rect })
    }

    /// The refusal of an extent reaching past the raster, unless `allow_outside`.
    fn check_inside(&self, r: &crate::raster::Extent, cols: usize, rows: usize, o: &RasterClipOptions) -> Result<()> {
        if o.allow_outside {
            return Ok(());
        }
        if self.rect && !o.add_alpha {
            let e = self.src_env;
            bbox_window(&self.gt, cols, rows, [e.0, e.1, e.2, e.3])?;
        } else {
            let env = self.src_env;
            if !(r.x_min <= env.0 && r.y_min <= env.1 && env.2 <= r.x_max && env.3 <= r.y_max) {
                return Err(Error::InvalidArgument(
                    "the clip region is partially or totally outside the extent of the raster; allow the extent outside the source to proceed".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn run(self, ds: &RasterDataset, o: &RasterClipOptions, mask: Option<Vec<u8>>) -> Result<RasterDataset> {
        let Plan { polygons, crs, env, src_env, rect, .. } = self;
        if rect && !o.add_alpha {
            let t = TranslateOptions { proj_win: Some((env.0, env.3, env.2, env.1)), proj_win_srs: crs, ..Default::default() };
            return translate(ds, &t);
        }
        // A window's geotransform is the raster's shifted by whole pixels, so the snapping is the same.
        let gt = ds.geo_transform();
        let env = src_env;
        const EPS: f64 = 1e-3;
        let (px, py) = (gt[1], -gt[5]);
        let min_x = gt[0] + ((env.0 - gt[0]) / px + EPS).floor() * px;
        let max_x = gt[0] + ((env.2 - gt[0]) / px - EPS).ceil() * px;
        let max_y = gt[3] - ((gt[3] - env.3) / py + EPS).floor() * py;
        let min_y = gt[3] - ((gt[3] - env.1) / py - EPS).ceil() * py;
        let w = WarpOptions {
            extent: Some((min_x, min_y, max_x, max_y)),
            resolution: Some((px, py)),
            cutline: Some(Cutline { polygons, srs: crs }),
            // GDAL 3.13.3's warp with CUTLINE_ALL_TOUCHED=YES ignores the source's dataset mask (it
            // applies it without all-touched); terrio applies it, as `terrio warp` does, so masked pixels stay hidden.
            cutline_all_touched: true,
            dst_alpha: if o.add_alpha { AlphaBand::Last } else { AlphaBand::Auto },
            ..Default::default()
        };
        match mask {
            Some(mask) => warp_sources(&mut [&mut MaskedWindow { ds, mask, parts: None }], &w),
            None => warp(&[ds], &w),
        }
    }
}

#[cfg(feature = "vector-ops")]
fn region_polygons(g: &Geometry) -> Polygons {
    match g {
        Geometry::Polygon { exterior, interiors } => {
            vec![
                std::iter::once(exterior)
                    .chain(interiors)
                    .filter(|r| !r.0.is_empty())
                    .map(|r| r.0.iter().map(|c| (c.x, c.y)).collect())
                    .collect(),
            ]
        }
        Geometry::MultiPolygon(ps) => {
            ps.iter().flat_map(|(e, i)| region_polygons(&Geometry::Polygon { exterior: e.clone(), interiors: i.clone() })).collect()
        }
        Geometry::GeometryCollection(gs) => gs.iter().flat_map(region_polygons).collect(),
        _ => vec![],
    }
}

#[cfg(feature = "vector-ops")]
fn envelope(polygons: &Polygons) -> Option<(f64, f64, f64, f64)> {
    let mut it = polygons.iter().flatten().flatten().copied();
    let (x, y) = it.next()?;
    Some(it.fold((x, y, x, y), |e, (x, y)| (e.0.min(x), e.1.min(y), e.2.max(x), e.3.max(y))))
}

#[cfg(feature = "vector-ops")]
fn rect_ring(e: (f64, f64, f64, f64)) -> Vec<(f64, f64)> {
    vec![(e.0, e.1), (e.2, e.1), (e.2, e.3), (e.0, e.3), (e.0, e.1)]
}

#[cfg(feature = "vector-ops")]
/// GDAL's `IsRectangle`: a closed ring of four axis-aligned sides.
fn is_rectangle(r: &[(f64, f64)]) -> bool {
    r.len() == 5
        && r[0] == r[4]
        && ((r[0].0 == r[1].0 && r[1].1 == r[2].1 && r[2].0 == r[3].0 && r[3].1 == r[0].1)
            || (r[0].1 == r[1].1 && r[1].0 == r[2].0 && r[2].1 == r[3].1 && r[3].0 == r[0].0))
}

// The tests build clips and clip regions, which need vector-ops.
#[cfg(all(test, feature = "vector-ops"))]
mod tests {
    use super::{ClipExtent, RasterClipOptions, bbox_window, clip, vector_bbox_window};
    use crate::crs::SpatialRef;
    use crate::ops::vector_clip::ClipRegion;
    use crate::vector::{Coord, Geometry, Layer};
    use crate::{DataType, Error, Raster, RasterConfig, RasterDataset};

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
        (d.raster.cols, d.raster.rows, d.raster.bands, (gt[0], gt[3]), v[..n].iter().filter(|&&x| x != 255.0).count(), v[..n].iter().sum())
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
    fn clip_bottom_up_raster_is_not_supported() {
        let mut d = utm_raster();
        d.set_geo_transform([500000.0, 10.0, 0.0, 4439700.0, 0.0, 10.0]);
        let e = clip(&d, &opts(ClipExtent::Bbox([500055.0, 4439720.0, 500255.0, 4439900.0], None))).unwrap_err();
        assert!(e.to_string().contains("bottom-up raster is not supported"), "{e}");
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
            let (out, _) = super::clip_lazy(&mut lazy, &opts(ClipExtent::Bbox(bbox, None))).unwrap();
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
                let (a, b) = (clip(&whole, o), super::clip_lazy(&mut lazy, o));
                let what = format!("{name} mask={with_mask}");
                match (a, b) {
                    // A masked source is applied by the polygon and alpha paths, which differ from `clip`
                    // (see `clip_lazy_applies_the_source_mask_to_a_polygon_clip`).
                    (Ok(a), Ok((b, _))) if with_mask && (name.contains("alpha") || name.starts_with("mask_")) => {
                        assert_eq!((a.raster.cols, a.raster.rows), (b.raster.cols, b.raster.rows), "{what}");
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
        let (ds, mask) = super::clip_lazy(&mut lazy, &opts(ClipExtent::Bbox([500050.0, 4439720.0, 500250.0, 4439900.0], None))).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows), (20, 18));
        let want: Vec<u8> = (10..28).flat_map(|r| (5..25).map(move |c| valid(c, r))).collect();
        assert_eq!(mask.unwrap(), want);
        // Columns -5..15: the five columns outside the source are masked.
        let o = RasterClipOptions { allow_outside: true, ..opts(ClipExtent::Bbox([499950.0, 4439720.0, 500150.0, 4439900.0], None)) };
        let (ds, mask) = super::clip_lazy(&mut lazy, &o).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows), (20, 18));
        let want: Vec<u8> = (10..28).flat_map(|r| (-5..15).map(move |c| valid(c, r))).collect();
        assert_eq!(mask.unwrap(), want);
        let mut plain = crate::memory::open_raster_lazy_bytes(tiff(false), "a.tif").unwrap();
        assert!(super::clip_lazy(&mut plain, &o).unwrap().1.is_none());
    }

    #[test]
    fn clip_lazy_applies_the_source_mask_to_a_polygon_clip() {
        for add_alpha in [false, true] {
            let o = RasterClipOptions { add_alpha, ..opts(region(TRIANGLE_UTM, 32613)) };
            let mut masked = crate::memory::open_raster_lazy_bytes(tiff(true), "a.tif").unwrap();
            let mut plain = crate::memory::open_raster_lazy_bytes(tiff(false), "a.tif").unwrap();
            let ((m, none), (p, _)) = (super::clip_lazy(&mut masked, &o).unwrap(), super::clip_lazy(&mut plain, &o).unwrap());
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
        use super::{WarpOptions, Window, WindowOptions, warp_sources};
        let mut src = crate::memory::open_raster_lazy_bytes(tiff(true), "a.tif").unwrap();
        let (cols, rows) = (src.width(), src.height());
        let full = Window::full(cols, rows);
        let ds = src.read_window(full, &WindowOptions::default()).unwrap();
        let mask = src.read_mask(full, None).unwrap().unwrap();
        let gt = ds.geo_transform();
        let base = WarpOptions { resolution: Some((gt[1], -gt[5])), ..Default::default() };
        let warp_with = |memory_limit: f64| {
            let o = WarpOptions { memory_limit, ..base.clone() };
            warp_sources(&mut [&mut super::MaskedWindow { ds: &ds, mask: mask.clone(), parts: None }], &o).unwrap()
        };
        let (whole, chunked) = (warp_with(64.0 * 1024.0 * 1024.0), warp_with(1.0));
        assert_eq!(whole.raster.data.to_f64_vec(), chunked.raster.data.to_f64_vec());
        assert!(whole.raster.data.to_f64_vec().contains(&255.0), "the mask hides some pixels");
    }
}
