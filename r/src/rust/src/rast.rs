// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Eager and lazy windowed raster bindings (`TrRast`).

use std::sync::Mutex;

use savvy::{
    IntegerSexp, NotAvailableValue, OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp, OwnedStringSexp,
    RawSexp, RealSexp, Sexp, StringSexp, savvy,
};
use terrio::{
    CogValidationOptions, CogValidationProfile, Dataset, FloatReadOptions, LazyRaster, RasterDataset, RasterWriteOptions,
    ResampledReadOptions, Window, WindowOptions,
    crs::SpatialRef,
    formats::RasterDriver,
    info::{InfoOptions, lazy_raster_info, raster_info},
    ops::{Resampling, overview::OverviewSelection},
};

use crate::adapter::{
    dataset_from_values, gt_to_extent, gt_to_res, nan_vec_to_real_sxp, parse_raster_driver, parse_srs_opt, srs_to_sexp, to_err,
};
use crate::sparse::{TrSparse, TrSparseObjects};

pub(crate) enum RastInner {
    Lazy { path: Option<String>, lazy: Mutex<LazyRaster> },
    Eager { path: Option<String>, ds: Box<RasterDataset> },
}

#[savvy]
pub struct TrRast {
    pub(crate) inner: RastInner,
    pub(crate) crs_override: Option<Option<SpatialRef>>,
    pub(crate) names_override: Option<Vec<String>>,
}

impl TrRast {
    pub(crate) fn from_dataset(ds: RasterDataset, path: Option<String>) -> Self {
        Self { inner: RastInner::Eager { path, ds: Box::new(ds) }, crs_override: None, names_override: None }
    }

    pub(crate) fn from_lazy(lazy: LazyRaster, path: Option<String>) -> Self {
        Self { inner: RastInner::Lazy { path, lazy: Mutex::new(lazy) }, crs_override: None, names_override: None }
    }

    pub(crate) fn effective_srs(&self) -> savvy::Result<SpatialRef> {
        if let Some(ov) = &self.crs_override {
            return Ok(ov.clone().unwrap_or_default());
        }
        match &self.inner {
            RastInner::Eager { ds, .. } => Ok(ds.crs()),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                Ok(g.crs())
            }
        }
    }

    pub(crate) fn effective_names(&self) -> savvy::Result<Vec<String>> {
        if let Some(nms) = &self.names_override {
            return Ok(nms.clone());
        }
        match &self.inner {
            RastInner::Eager { ds, .. } => Ok((0..ds.band_count())
                .map(|i| {
                    ds.band_metadata
                        .get(i)
                        .and_then(|m| m.description.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("lyr.{}", i + 1))
                })
                .collect()),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                let meta = g.band_metadata();
                Ok((0..g.band_count())
                    .map(|i| {
                        meta.get(i)
                            .and_then(|m| m.description.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("lyr.{}", i + 1))
                    })
                    .collect())
            }
        }
    }

    fn apply_overrides_to_ds(&self, ds: &mut RasterDataset) {
        if let Some(ov) = &self.crs_override {
            ds.raster.crs = match ov {
                Some(srs) => srs.to_crs_info(),
                None => terrio::raster::CrsInfo::new(),
            };
        }
        if let Some(nms) = &self.names_override {
            let nb = ds.band_count();
            if ds.band_metadata.len() < nb {
                ds.band_metadata.resize_with(nb, || terrio::BandMetadata {
                    description: None,
                    scale: None,
                    offset: None,
                    unit: None,
                    color_interp: None,
                    color_association: None,
                    items: Vec::new(),
                    color_table: Vec::new(),
                    categories: Vec::new(),
                    rat: None,
                });
            }
            for (i, nm) in nms.iter().take(nb).enumerate() {
                ds.band_metadata[i].description = Some(nm.clone());
            }
        }
    }

    pub(crate) fn materialize_dataset(&self) -> savvy::Result<RasterDataset> {
        let mut ds = match &self.inner {
            RastInner::Eager { ds, .. } => (**ds).clone(),
            RastInner::Lazy { lazy, .. } => {
                let mut guard = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                guard.read().map_err(to_err)?
            }
        };
        self.apply_overrides_to_ds(&mut ds);
        Ok(ds)
    }

    // Obtain a window-capable `LazyRaster` WITHOUT materializing full-resolution pixels on lazy sources,
    // even when `crs_override` or `names_override` is active (callers overlay effective metadata).
    pub(crate) fn to_lazy_handle(&self) -> savvy::Result<LazyRaster> {
        match &self.inner {
            RastInner::Lazy { lazy, .. } => {
                let mut guard = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                Ok(guard.shared())
            }
            RastInner::Eager { ds, .. } => {
                let mut cloned = (**ds).clone();
                self.apply_overrides_to_ds(&mut cloned);
                Ok(LazyRaster::from(cloned))
            }
        }
    }

    pub(crate) fn grid_metadata(&self) -> savvy::Result<([f64; 6], usize, usize, SpatialRef)> {
        let srs = self.effective_srs()?;
        match &self.inner {
            RastInner::Eager { ds, .. } => Ok((ds.geo_transform(), ds.raster.cols, ds.raster.rows, srs)),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                Ok((g.geo_transform(), g.width(), g.height(), srs))
            }
        }
    }

    fn clone_inner_handle(&self) -> savvy::Result<RastInner> {
        match &self.inner {
            RastInner::Lazy { path, lazy } => {
                let mut g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                Ok(RastInner::Lazy { path: path.clone(), lazy: Mutex::new(g.shared()) })
            }
            RastInner::Eager { path, ds } => Ok(RastInner::Eager { path: path.clone(), ds: Box::new((**ds).clone()) }),
        }
    }
}

pub(crate) fn set_band_descriptions(ds: &mut RasterDataset, names: &[String]) {
    let nb = ds.band_count();
    let target = nb.min(names.len());
    if ds.band_metadata.len() < target {
        ds.band_metadata.resize_with(nb, || terrio::BandMetadata {
            description: None,
            scale: None,
            offset: None,
            unit: None,
            color_interp: None,
            color_association: None,
            items: Vec::new(),
            color_table: Vec::new(),
            categories: Vec::new(),
            rat: None,
        });
    }
    for (i, nm) in names.iter().take(target).enumerate() {
        ds.band_metadata[i].description = Some(nm.clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn build_write_options(
    driver: &str,
    compress: &str,
    cog: bool,
    tile_size: i32,
    overviews: IntegerSexp,
    co_keys: StringSexp,
    co_vals: StringSexp,
) -> savvy::Result<RasterWriteOptions> {
    let drv = if cog { Some(RasterDriver::Cog) } else { parse_raster_driver(driver)? };
    let compression = if compress.trim().is_empty() { None } else { Some(compress.trim().to_uppercase()) };
    let ts = if tile_size > 0 { Some(tile_size as u32) } else { None };
    let mut ovs = Vec::new();
    for &v in overviews.iter() {
        if v > 1 {
            ovs.push(v as usize);
        }
    }
    if co_keys.len() != co_vals.len() {
        return Err(savvy::Error::new("creation_options keys and values must have equal length"));
    }
    let mut cos = Vec::with_capacity(co_keys.len());
    for (k, v) in co_keys.iter().zip(co_vals.iter()) {
        cos.push((k.to_string(), v.to_string()));
    }
    Ok(RasterWriteOptions { driver: drv, compression, tile_size: ts, overviews: ovs, creation_options: cos, ..Default::default() })
}

#[savvy]
impl TrRast {
    pub fn open_path(path: &str, lazy: bool) -> savvy::Result<Self> {
        if lazy {
            match LazyRaster::open(path) {
                Ok(l) => Ok(Self::from_lazy(l, Some(path.to_string()))),
                Err(_) => {
                    let ds = terrio::open_raster(path).map_err(to_err)?;
                    Ok(Self::from_dataset(ds, Some(path.to_string())))
                }
            }
        } else {
            let ds = terrio::open_raster(path).map_err(to_err)?;
            Ok(Self::from_dataset(ds, Some(path.to_string())))
        }
    }

    pub fn open_bytes(raw: RawSexp, name: &str, lazy: bool) -> savvy::Result<Self> {
        let bytes = raw.as_slice().to_vec();
        if lazy {
            match terrio::memory::open_raster_lazy_bytes(bytes.clone(), name) {
                Ok(l) => Ok(Self::from_lazy(l, None)),
                Err(_) => {
                    let ds = terrio::memory::open_raster_bytes(bytes, name).map_err(to_err)?;
                    Ok(Self::from_dataset(ds, None))
                }
            }
        } else {
            let ds = terrio::memory::open_raster_bytes(bytes, name).map_err(to_err)?;
            Ok(Self::from_dataset(ds, None))
        }
    }

    pub fn from_sparse(sparse: &TrSparse) -> savvy::Result<Self> {
        match LazyRaster::from_sparse(sparse.inner.clone()).map_err(to_err)? {
            Some(l) => Ok(Self::from_lazy(l, None)),
            None => Err(savvy::Error::new("Sparse source is not recognized as a Cloud Optimized GeoTIFF / TIFF")),
        }
    }

    #[allow(unused_variables)]
    pub fn from_zarr_objects(objs: &TrSparseObjects, name: &str, key: &str) -> savvy::Result<Self> {
        #[cfg(feature = "zarr")]
        {
            let l = LazyRaster::from_zarr_objects(objs.inner.clone(), name, key).map_err(to_err)?;
            Ok(Self::from_lazy(l, None))
        }
        #[cfg(not(feature = "zarr"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'zarr' feature"))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_values(
        values: RealSexp,
        rows: i32,
        cols: i32,
        bands: i32,
        gt: RealSexp,
        crs: &str,
        has_nodata: bool,
        nodata: f64,
        names: StringSexp,
        data_type: &str,
    ) -> savvy::Result<Self> {
        if rows <= 0 || cols <= 0 || bands <= 0 {
            return Err(savvy::Error::new("rows, cols, and bands must be positive"));
        }
        if gt.len() != 6 {
            return Err(savvy::Error::new("GeoTransform `gt` must have length 6"));
        }
        let mut gt_arr = [0.0f64; 6];
        gt_arr.copy_from_slice(gt.as_slice());

        let mut vec_vals = Vec::with_capacity(values.len());
        for v in values.iter() {
            if v.is_na() || v.is_nan() {
                vec_vals.push(f64::NAN);
            } else {
                vec_vals.push(*v);
            }
        }
        let name_vec: Vec<String> = names.iter().map(std::string::ToString::to_string).collect();
        let nd_opt = if has_nodata { Some(nodata) } else { None };
        let ds = dataset_from_values(&vec_vals, rows as usize, cols as usize, bands as usize, gt_arr, crs, nd_opt, &name_vec, data_type)?;
        Ok(Self::from_dataset(ds, None))
    }

    pub fn dims(&self) -> savvy::Result<Sexp> {
        let (rows, cols, bands) = match &self.inner {
            RastInner::Eager { ds, .. } => (ds.raster.rows, ds.raster.cols, ds.band_count()),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                (g.height(), g.width(), g.band_count())
            }
        };
        let mut out = OwnedIntegerSexp::new(3)?;
        out.set_elt(0, rows as i32)?;
        out.set_elt(1, cols as i32)?;
        out.set_elt(2, bands as i32)?;
        Ok(out.into())
    }

    pub fn geo_transform(&self) -> savvy::Result<Sexp> {
        let (gt, _, _, _) = self.grid_metadata()?;
        let mut out = OwnedRealSexp::new(6)?;
        out.as_mut_slice().copy_from_slice(&gt);
        Ok(out.into())
    }

    pub fn extent(&self) -> savvy::Result<Sexp> {
        let (gt, cols, rows, _) = self.grid_metadata()?;
        let ext = gt_to_extent(&gt, cols, rows);
        let mut out = OwnedRealSexp::new(4)?;
        out.as_mut_slice().copy_from_slice(&ext);
        Ok(out.into())
    }

    pub fn res(&self) -> savvy::Result<Sexp> {
        let (gt, _, _, _) = self.grid_metadata()?;
        let r = gt_to_res(&gt);
        let mut out = OwnedRealSexp::new(2)?;
        out.as_mut_slice().copy_from_slice(&r);
        Ok(out.into())
    }

    pub fn crs_info(&self) -> savvy::Result<Sexp> {
        let srs = self.effective_srs()?;
        srs_to_sexp(&srs)
    }

    // Copy-on-modify CRS override without materializing lazy rasters.
    pub fn with_crs(&self, crs: &str) -> savvy::Result<Self> {
        let parsed = parse_srs_opt(crs)?;
        Ok(Self { inner: self.clone_inner_handle()?, crs_override: Some(parsed), names_override: self.names_override.clone() })
    }

    pub fn band_names(&self) -> savvy::Result<Sexp> {
        let names = self.effective_names()?;
        let mut out = OwnedStringSexp::new(names.len())?;
        for (i, nm) in names.iter().enumerate() {
            out.set_elt(i, nm)?;
        }
        Ok(out.into())
    }

    // Copy-on-modify band-name override without materializing lazy rasters.
    pub fn with_band_names(&self, names: StringSexp) -> savvy::Result<Self> {
        let nb = match &self.inner {
            RastInner::Eager { ds, .. } => ds.band_count(),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.band_count()
            }
        };
        if names.len() != nb {
            return Err(savvy::Error::new(format!("Expected {nb} band names, got {}", names.len())));
        }
        let nvec: Vec<String> = names.iter().map(std::string::ToString::to_string).collect();
        Ok(Self { inner: self.clone_inner_handle()?, crs_override: self.crs_override.clone(), names_override: Some(nvec) })
    }

    pub fn driver_name(&self) -> savvy::Result<Sexp> {
        let drv = match &self.inner {
            RastInner::Eager { ds, .. } => ds.driver,
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.driver()
            }
        };
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, drv.info().name)?;
        Ok(out.into())
    }

    pub fn data_type(&self) -> savvy::Result<Sexp> {
        let dt = match &self.inner {
            RastInner::Eager { ds, .. } => ds.raster.data_type.as_str(),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.data_type().as_str()
            }
        };
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, dt)?;
        Ok(out.into())
    }

    pub fn nodata(&self) -> savvy::Result<Sexp> {
        let nd = match &self.inner {
            RastInner::Eager { ds, .. } => ds.nodata(),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.nodata()
            }
        };
        let mut out = OwnedRealSexp::new(1)?;
        match nd {
            Some(v) if !v.is_nan() => out.set_elt(0, v)?,
            _ => out.set_na(0)?,
        }
        Ok(out.into())
    }

    pub fn is_lazy(&self) -> savvy::Result<Sexp> {
        let flag = match &self.inner {
            RastInner::Eager { .. } => false,
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.is_lazy()
            }
        };
        let mut out = OwnedLogicalSexp::new(1)?;
        out.set_elt(0, flag)?;
        Ok(out.into())
    }

    pub fn source_path(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedStringSexp::new(1)?;
        if self.crs_override.is_none()
            && self.names_override.is_none()
            && let Some(p) = self.path_opt()
        {
            out.set_elt(0, &p)?;
        } else {
            out.set_elt(0, "")?;
        }
        Ok(out.into())
    }

    pub fn overviews(&self) -> savvy::Result<Sexp> {
        let ovs = match &self.inner {
            RastInner::Eager { .. } => Vec::new(),
            RastInner::Lazy { lazy, .. } => {
                let g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.overviews()
            }
        };
        let mut widths = OwnedIntegerSexp::new(ovs.len())?;
        let mut heights = OwnedIntegerSexp::new(ovs.len())?;
        for (i, (w, h)) in ovs.into_iter().enumerate() {
            widths.set_elt(i, w as i32)?;
            heights.set_elt(i, h as i32)?;
        }
        let mut out = OwnedListSexp::new(2, true)?;
        out.set_name_and_value(0, "width", widths)?;
        out.set_name_and_value(1, "height", heights)?;
        Ok(out.into())
    }

    pub fn info_json(&self, stats: bool) -> savvy::Result<Sexp> {
        let opts = InfoOptions { statistics: stats, histogram: false };
        let rinfo = match &self.inner {
            RastInner::Eager { ds, .. } => {
                if self.crs_override.is_some() || self.names_override.is_some() {
                    let mut cloned = (**ds).clone();
                    self.apply_overrides_to_ds(&mut cloned);
                    raster_info(&cloned, &opts)
                } else {
                    raster_info(ds, &opts)
                }
            }
            RastInner::Lazy { lazy, .. } => {
                let mut g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                if stats {
                    let mut ds = g.read().map_err(to_err)?;
                    self.apply_overrides_to_ds(&mut ds);
                    raster_info(&ds, &opts)
                } else {
                    let mut info = lazy_raster_info(&mut g, &opts).map_err(to_err)?;
                    if self.crs_override.is_some() {
                        let mut hdr = g.header();
                        self.apply_overrides_to_ds(&mut hdr);
                        let hdr_info = raster_info(&hdr, &InfoOptions { statistics: false, histogram: false });
                        info.crs = hdr_info.crs;
                        info.wgs84_extent = hdr_info.wgs84_extent;
                    }
                    if let Some(nms) = &self.names_override {
                        for (b_info, nm) in info.bands.iter_mut().zip(nms.iter()) {
                            b_info.description = Some(nm.clone());
                        }
                    }
                    info
                }
            }
        };
        let json = serde_json::to_string(&terrio::info::Info::Raster(Box::new(rinfo))).map_err(to_err)?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &json)?;
        Ok(out.into())
    }

    // Read all pixel values as `f64` (band-major, row-major top-down; nodata & masks mapped to `NA_real_`).
    pub fn values(&self, unscale: bool) -> savvy::Result<Sexp> {
        match &self.inner {
            RastInner::Eager { ds, .. } => {
                let win = Window::full(ds.raster.cols, ds.raster.rows);
                let opts = FloatReadOptions { bands: Vec::new(), overview: None, unscale };
                let vals = ds.read_window_f64(win, &opts).map_err(to_err)?;
                nan_vec_to_real_sxp(&vals)
            }
            RastInner::Lazy { lazy, .. } => {
                let mut g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                let win = Window::full(g.width(), g.height());
                let opts = FloatReadOptions { bands: Vec::new(), overview: None, unscale };
                let vals = g.read_window_f64(win, &opts).map_err(to_err)?;
                nan_vec_to_real_sxp(&vals)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_window(
        &self,
        col_off: i32,
        row_off: i32,
        width: i32,
        height: i32,
        bands: IntegerSexp,
        overview: i32,
        unscale: bool,
    ) -> savvy::Result<Self> {
        if col_off < 0 || row_off < 0 || width <= 0 || height <= 0 {
            return Err(savvy::Error::new("Window offsets must be >= 0 and width/height must be >= 1"));
        }
        let win = Window::new(col_off as usize, row_off as usize, width as usize, height as usize);
        let mut band_vec = Vec::new();
        for &b in bands.iter() {
            if b <= 0 {
                return Err(savvy::Error::new("Band indices must be >= 1"));
            }
            band_vec.push(b as usize);
        }
        let ov = if overview >= 0 { Some(overview as usize) } else { None };

        let all_names = self.effective_names()?;
        let eff_srs = self.effective_srs()?;
        let mut lazy = self.to_lazy_handle()?;
        let total_bands = lazy.band_count();
        let chosen_bands: Vec<usize> = if band_vec.is_empty() { (1..=total_bands).collect() } else { band_vec.clone() };
        let chosen_names: Vec<String> =
            chosen_bands.iter().map(|&b1| all_names.get(b1 - 1).cloned().unwrap_or_else(|| format!("lyr.{b1}"))).collect();

        if !unscale {
            let wopts = WindowOptions { bands: band_vec, overview: ov };
            let mut ds = lazy.read_window(win, &wopts).map_err(to_err)?;
            if self.crs_override.is_some() {
                ds.raster.crs = eff_srs.to_crs_info();
            }
            set_band_descriptions(&mut ds, &chosen_names);
            return Ok(Self::from_dataset(ds, None));
        }

        let fopts = FloatReadOptions { bands: chosen_bands.clone(), overview: ov, unscale: true };
        let vals = lazy.read_window_f64(win, &fopts).map_err(to_err)?;
        let base_gt = lazy.level_geo_transform(ov).map_err(to_err)?;
        let x0 = base_gt[0] + (win.x as f64) * base_gt[1] + (win.y as f64) * base_gt[2];
        let y0 = base_gt[3] + (win.x as f64) * base_gt[4] + (win.y as f64) * base_gt[5];
        let new_gt = [x0, base_gt[1], base_gt[2], y0, base_gt[4], base_gt[5]];
        let crs_wkt = eff_srs.to_wkt().unwrap_or_default();
        // Unscaled physical values already encode invalid pixels as `NaN` (do not reapply raw stored sentinel).
        let ds = dataset_from_values(&vals, win.height, win.width, chosen_bands.len(), new_gt, &crs_wkt, None, &chosen_names, "float64")?;
        Ok(Self::from_dataset(ds, None))
    }

    pub fn read_resampled(&self, out_width: i32, out_height: i32, method: &str, bands: IntegerSexp) -> savvy::Result<Self> {
        if out_width <= 0 || out_height <= 0 {
            return Err(savvy::Error::new("Output width and height must be >= 1"));
        }
        let resampling = Resampling::parse(method).map_err(to_err)?;
        let mut band_vec = Vec::new();
        for &b in bands.iter() {
            if b <= 0 {
                return Err(savvy::Error::new("Band indices must be >= 1"));
            }
            band_vec.push(b as usize);
        }
        let all_names = self.effective_names()?;
        let mut lazy = self.to_lazy_handle()?;
        let total_bands = lazy.band_count();
        let chosen_bands: Vec<usize> = if band_vec.is_empty() { (1..=total_bands).collect() } else { band_vec.clone() };
        let chosen_names: Vec<String> =
            chosen_bands.iter().map(|&b1| all_names.get(b1 - 1).cloned().unwrap_or_else(|| format!("lyr.{b1}"))).collect();
        let opts = ResampledReadOptions {
            bands: band_vec,
            window: None,
            size: (out_width as usize, out_height as usize),
            resampling,
            overview: OverviewSelection::Auto,
        };
        let mut ds = lazy.read_resampled(&opts).map_err(to_err)?;
        if self.crs_override.is_some() {
            ds.raster.crs = self.effective_srs()?.to_crs_info();
        }
        set_band_descriptions(&mut ds, &chosen_names);
        Ok(Self::from_dataset(ds, None))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_path(
        &self,
        path: &str,
        driver: &str,
        compress: &str,
        cog: bool,
        tile_size: i32,
        overviews: IntegerSexp,
        co_keys: StringSexp,
        co_vals: StringSexp,
    ) -> savvy::Result<()> {
        let opts = build_write_options(driver, compress, cog, tile_size, overviews, co_keys, co_vals)?;
        if self.crs_override.is_some() || self.names_override.is_some() {
            let ds = self.materialize_dataset()?;
            return terrio::write_raster_dataset(&ds, path, &opts).map_err(to_err);
        }
        match &self.inner {
            RastInner::Eager { ds, .. } => terrio::write_raster_dataset(ds, path, &opts).map_err(to_err),
            RastInner::Lazy { lazy, .. } => {
                let mut g = lazy.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                g.write(path, &opts).map_err(to_err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_bytes(
        &self,
        name: &str,
        driver: &str,
        compress: &str,
        cog: bool,
        tile_size: i32,
        overviews: IntegerSexp,
        co_keys: StringSexp,
        co_vals: StringSexp,
    ) -> savvy::Result<Sexp> {
        let opts = build_write_options(driver, compress, cog, tile_size, overviews, co_keys, co_vals)?;
        let ds = self.materialize_dataset()?;
        let bytes = terrio::memory::write_raster_bytes(&ds, name, &opts).map_err(to_err)?;
        let mut out = OwnedRawSexp::new(bytes.len())?;
        out.as_mut_slice().copy_from_slice(&bytes);
        Ok(out.into())
    }
}

impl TrRast {
    fn path_opt(&self) -> Option<String> {
        match &self.inner {
            RastInner::Lazy { path, .. } | RastInner::Eager { path, .. } => path.clone(),
        }
    }
}

// Validate a Cloud Optimized GeoTIFF file or raw byte buffer.
#[savvy]
pub fn tr_validate_cog_path_impl(path: &str, strict: bool, profile: &str) -> savvy::Result<Sexp> {
    let prof = if profile.eq_ignore_ascii_case("gdal") { CogValidationProfile::Gdal } else { CogValidationProfile::RioCogeo };
    let opts = CogValidationOptions { strict, profile: prof, full_check: None };
    let res = terrio::validate_cog_with_options(path, &opts).map_err(to_err)?;
    cog_validation_to_sexp(res)
}

#[savvy]
pub fn tr_validate_cog_bytes_impl(raw: RawSexp, strict: bool, profile: &str) -> savvy::Result<Sexp> {
    let prof = if profile.eq_ignore_ascii_case("gdal") { CogValidationProfile::Gdal } else { CogValidationProfile::RioCogeo };
    let opts = CogValidationOptions { strict, profile: prof, full_check: None };
    let res = terrio::validate_cog_bytes(raw.as_slice(), &opts).map_err(to_err)?;
    cog_validation_to_sexp(res)
}

fn cog_validation_to_sexp(res: terrio::CogValidation) -> savvy::Result<Sexp> {
    let mut out = OwnedListSexp::new(4, true)?;

    let mut valid = OwnedLogicalSexp::new(1)?;
    valid.set_elt(0, res.is_valid)?;
    out.set_name_and_value(0, "is_valid", valid)?;

    let mut errs = OwnedStringSexp::new(res.errors.len())?;
    for (i, e) in res.errors.iter().enumerate() {
        errs.set_elt(i, e)?;
    }
    out.set_name_and_value(1, "errors", errs)?;

    let mut warns = OwnedStringSexp::new(res.warnings.len())?;
    for (i, w) in res.warnings.iter().enumerate() {
        warns.set_elt(i, w)?;
    }
    out.set_name_and_value(2, "warnings", warns)?;

    let mut ovs = OwnedIntegerSexp::new(res.overview_factors.len())?;
    for (i, f) in res.overview_factors.iter().enumerate() {
        ovs.set_elt(i, *f as i32)?;
    }
    out.set_name_and_value(3, "overview_factors", ovs)?;

    Ok(out.into())
}

// Auto-detect raster or vector from an in-memory raw byte buffer without full-raster pixel decoding.
#[savvy]
pub fn tr_detect_bytes_kind_impl(raw: RawSexp, name: &str) -> savvy::Result<Sexp> {
    let bytes = raw.as_slice();
    let kind = if terrio::memory::open_raster_lazy_bytes(bytes.to_vec(), name).is_ok() {
        "raster"
    } else if terrio::memory::open_vector_bytes(bytes.to_vec(), name, &terrio::VectorOpenOptions::default()).is_ok() {
        "vector"
    } else {
        let ds = terrio::memory::open_bytes(bytes.to_vec(), name).map_err(to_err)?;
        match ds {
            Dataset::Raster(_) => "raster",
            Dataset::Vector(_) => "vector",
        }
    };
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, kind)?;
    Ok(out.into())
}

// Parse and format any CRS input (`EPSG:XXXX`, WKT, PROJ, PROJJSON).
#[savvy]
pub fn tr_parse_crs_impl(crs: &str) -> savvy::Result<Sexp> {
    if crs.trim().is_empty() {
        return srs_to_sexp(&SpatialRef::default());
    }
    let srs = SpatialRef::parse(crs).map_err(to_err)?;
    srs_to_sexp(&srs)
}
