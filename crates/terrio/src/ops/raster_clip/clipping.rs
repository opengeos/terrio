// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalalg_raster_clip.cpp
//     apps/gdalalg_clip_common.cpp
// No code is translated from these sources.

//! [`clip`] and [`clip_lazy`]: a raster clipped to a bbox or a polygon region, as `gdal raster
//! clip` clips it (reference: GDAL 3.13.3). Regions are [`ClipRegion`]s, so this needs vector-ops.

use super::super::translate::{TranslateOptions, translate};
use super::super::vector_clip::ClipRegion;
use super::super::warp::{AlphaBand, Cutline, Polygons, WarpOptions, WarpSource, WarpSourceInfo, warp, warp_sources};
use super::{bbox_window, bounds_in, warn_if_raster_has_no_crs};
use crate::crs::{SpatialRef, Transformer};
use crate::vector::Geometry;
use crate::{Error, LazyRaster, RasterDataset, Result, Window, WindowOptions};

/// What [`clip`] keeps of a raster.
#[derive(Debug, Clone)]
pub enum ClipExtent {
    /// A bounding box `[xmin, ymin, xmax, ymax]` in the given CRS, the raster's when `None`
    /// (`--bbox`, `--bbox-crs`).
    Bbox([f64; 4], Option<SpatialRef>),
    /// A polygon or multipolygon, in its own CRS when it has one, else the raster's
    /// (`--geometry`, `--like`).
    Region(ClipRegion),
}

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

/// Clips a north-up raster as `gdal raster clip` does (reference: GDAL 3.13.3).
///
/// A rectangle (a bbox, an `only_bbox` region, or a region that is itself an axis-aligned
/// rectangle) is a [`translate`] of the window it covers, with the extent's corners transformed
/// with 21 points per edge. Any other region, and any extent with `add_alpha`, is a [`warp`] at the
/// source resolution onto the region's envelope snapped to whole pixels (within 0.001 pixel),
/// with every pixel the region touches kept and the others set to nodata, or to 0 without one.
///
/// A rotated raster, a bottom-up raster and one whose columns run east to west are not supported.
/// When either the raster or the extent has no CRS, coordinates are used as given without
/// transformation, matching `gdal_translate` and `terrio vector-clip`; an extent with a CRS on a
/// raster without one also warns, as GDAL 3.13.3 does.
///
/// # Errors
///
/// [`Error::InvalidArgument`] for a raster without a finite north-up geotransform (rotated,
/// bottom-up, or with columns running east to west), an empty region, or an extent not inside
/// the raster unless `allow_outside`.
pub fn clip(ds: &RasterDataset, o: &RasterClipOptions) -> Result<RasterDataset> {
    let plan = Plan::new(&ds.geo_transform(), ds.crs(), o)?;
    plan.check_inside(&ds.raster.extent(), ds.raster.cols, ds.raster.rows, o)?;
    Ok(plan.run(ds, o, None)?.unreferenced_as(ds))
}

/// [`clip`] of a raster read by window: only the pixels the clip needs are read, and the result
/// is that of [`clip`] on the whole raster, plus the source's dataset mask. A rectangle clip leaves
/// out the dataset metadata items that a warp does not copy, which [`clip`] keeps.
///
/// A rectangle clip returns the mask of the result's grid (255 valid, 0 invalid, row by row;
/// pixels outside the source, when `allow_outside` pads, are 0), or `None` when the source has
/// none. A polygon or `add_alpha` clip applies the mask, as `terrio warp` does (GDAL's cutline
/// warp ignores it): masked source pixels become nodata, or alpha 0, and the mask returned is
/// `None`.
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
    // A window that misses the grid reads one pixel. Translate then refuses a rectangle wholly
    // outside the raster, as in `clip`; only the window in its message differs.
    let (x0, y0) = (x0.min(cols as f64 - 1.) as usize, y0.min(rows as f64 - 1.) as usize);
    let window =
        Window { x: x0, y: y0, width: ((x1 as usize).saturating_sub(x0)).max(1), height: ((y1 as usize).saturating_sub(y0)).max(1) };
    let mut ds = src.read_window(window, &WindowOptions::default())?;
    // A window read leaves the dataset's items out; `gdal raster clip` keeps them.
    ds.raster.metadata = src.metadata();
    ds.raster.metadata.retain(|(k, _)| crate::ops::warp::copies_item(k));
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
    let out = out.unreferenced_as(&ds);
    let mask = if rect && LazyRaster::has_mask(src) { Some(result_mask(src, &out, cols, rows)?) } else { None };
    Ok((out, mask))
}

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

/// A window already read, with its dataset mask, as a warp source: the warp applies the mask
/// without reading the rest of the source.
pub(super) struct MaskedWindow<'a> {
    pub(super) ds: &'a RasterDataset,
    pub(super) mask: Vec<u8>,
    /// The window as a reader, made on the first partial read (a warp split into chunks).
    pub(super) parts: Option<LazyRaster>,
}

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

impl Plan {
    fn new(gt: &[f64; 6], ds_crs: SpatialRef, o: &RasterClipOptions) -> Result<Plan> {
        let invalid = |s: &str| Error::InvalidArgument(s.to_string());
        if !gt.iter().all(|v| v.is_finite()) {
            return Err(invalid("raster clip requires a finite geotransform"));
        }
        if gt[2] != 0. || gt[4] != 0. {
            return Err(invalid("raster clip of a raster whose geotransform has rotation terms is not supported"));
        }
        if gt[1] <= 0. {
            return Err(invalid("raster clip of a raster whose columns do not run west to east is not supported"));
        }
        if gt[5] >= 0. {
            return Err(invalid("raster clip of a bottom-up raster is not supported"));
        }
        let (mut polygons, crs, extra) = match &o.extent {
            ClipExtent::Bbox(b, crs) => {
                let r = ClipRegion::bbox(*b, crs.clone())?;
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
        warn_if_raster_has_no_crs(&from, &ds_crs);
        let rect = polygons.len() == 1 && polygons[0].len() == 1 && is_rectangle(&polygons[0][0]);
        let mut src_env = env;
        if rect && !o.add_alpha {
            src_env = bounds_in(env, &from, &ds_crs)?;
        } else if !from.is_unknown() && !ds_crs.is_unknown() && !from.same_as(&ds_crs) {
            // The envelope from the transformed vertices, as GDAL takes it. A rectangle with `add_alpha`
            // comes here too, so its edges are not densified as on the rectangle path; the follow-up
            // that densifies warp cutlines revisits it.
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
            // `gdal raster clip` warps with CUTLINE_ALL_TOUCHED=YES.
            cutline_all_touched: true,
            dst_alpha: if o.add_alpha { AlphaBand::Last } else { AlphaBand::Auto },
            ..Default::default()
        };
        // GDAL 3.13.3's warp ignores the source's dataset mask when a cutline is set; terrio applies
        // it, as `terrio warp` does, so masked pixels stay hidden.
        match mask {
            Some(mask) => warp_sources(&mut [&mut MaskedWindow { ds, mask, parts: None }], &w),
            None => warp(&[ds], &w),
        }
    }
}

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

fn envelope(polygons: &Polygons) -> Option<(f64, f64, f64, f64)> {
    let mut it = polygons.iter().flatten().flatten().copied();
    let (x, y) = it.next()?;
    Some(it.fold((x, y, x, y), |e, (x, y)| (e.0.min(x), e.1.min(y), e.2.max(x), e.3.max(y))))
}

fn rect_ring(e: (f64, f64, f64, f64)) -> Vec<(f64, f64)> {
    vec![(e.0, e.1), (e.2, e.1), (e.2, e.3), (e.0, e.3), (e.0, e.1)]
}

/// GDAL's `IsRectangle`: a closed ring of four axis-aligned sides.
fn is_rectangle(r: &[(f64, f64)]) -> bool {
    r.len() == 5
        && r[0] == r[4]
        && ((r[0].0 == r[1].0 && r[1].1 == r[2].1 && r[2].0 == r[3].0 && r[3].1 == r[0].1)
            || (r[0].1 == r[1].1 && r[1].0 == r[2].0 && r[2].1 == r[3].1 && r[3].0 == r[0].0))
}
