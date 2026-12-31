// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Eager and lazy windowed raster bindings (`TrRast`).

use std::sync::{Arc, Mutex};

use savvy::IntoExtPtrSexp;
use savvy::{
    IntegerSexp, NotAvailableValue, OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp, OwnedStringSexp,
    RawSexp, RealSexp, Sexp, StringSexp, savvy,
};
use terrio::{
    CogValidation, CogValidationOptions, CogValidationProfile, DataType, FloatReadOptions, GeoTiffWriter, LazyRaster, Raster,
    RasterDataset, RasterWriteOptions, WholeDataset, Window, WindowOptions,
    crs::SpatialRef,
    formats::RasterDriver,
    info::{InfoOptions, lazy_raster_info, raster_info},
    raster::RasterData,
};

use crate::adapter::{dataset_from_values, extent_to_r, nan_vec_to_real_sxp, parse_raster_driver, parse_srs_opt, srs_to_sexp, to_err};
use crate::vect::TrVect;

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
}

#[derive(Clone, PartialEq, Eq)]
struct LocalFileStamp {
    main: FileStamp,
    aux_xml: Option<FileStamp>,
}

fn file_stamp(path: &str) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let unix = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        unix,
    })
}

fn local_file_stamp(path: &str) -> Option<LocalFileStamp> {
    Some(LocalFileStamp { main: file_stamp(path)?, aux_xml: file_stamp(&format!("{path}.aux.xml")) })
}

fn is_remote_path(path: &str) -> bool {
    path.contains("://")
        || path.starts_with("/vsicurl/")
        || path.starts_with("/vsis3/")
        || path.starts_with("/vsigs/")
        || path.starts_with("/vsiaz/")
        || path.starts_with("/vsioss/")
        || path.starts_with("/vsiswift/")
        || path.starts_with("/vsihttp/")
}

/// Source path and optional local file stamp recorded when opening a path-backed raster.
#[derive(Clone)]
pub(crate) struct SourcePath {
    path: String,
    stamp: Option<LocalFileStamp>,
}

impl SourcePath {
    fn from_open_path(path: &str) -> Self {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut resolved = std::fs::canonicalize(path).ok().and_then(|p| p.into_os_string().into_string().ok());
        #[cfg(windows)]
        if let Some(s) = resolved.as_deref() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                resolved = Some(format!(r"\\{unc}"));
            } else if let Some(local) = s.strip_prefix(r"\\?\") {
                resolved = Some(local.to_string());
            }
        }
        let stamp = resolved.as_deref().and_then(local_file_stamp);
        Self { path: resolved.unwrap_or_else(|| path.to_string()), stamp }
    }

    fn as_fresh_str(&self) -> Option<&str> {
        if let Some(expected) = &self.stamp
            && local_file_stamp(&self.path).as_ref() != Some(expected)
        {
            return None;
        }
        Some(&self.path)
    }

    fn as_stream_str(&self) -> Option<&str> {
        if self.stamp.is_none() && !is_remote_path(&self.path) {
            return None;
        }
        self.as_fresh_str()
    }
}

pub(crate) enum RastInner {
    Lazy { lazy: Mutex<LazyRaster>, source: Option<Box<SourcePath>>, meta_source: Option<Box<SourcePath>> },
    Eager { ds: Box<RasterDataset>, meta_source: Option<Box<SourcePath>> },
}

/// Rows of a mask read and written at once by [`write_mask`].
const MASK_ROWS: usize = 256;

/// Writes the per-dataset mask of `g` as a one-band GeoTIFF; returns whether a cell is invalid.
fn write_mask(g: &mut LazyRaster, path: &str) -> terrio::Result<bool> {
    if !g.has_mask() {
        return Ok(false);
    }
    let (cols, rows) = (g.width(), g.height());
    let raster = Raster { bands: 1, data_type: DataType::U8, metadata: Vec::new(), data: RasterData::U8(Vec::new()), ..g.header().raster };
    let mut header = RasterDataset::new(raster, false);
    header.set_geo_transform(g.geo_transform());
    header.geotransform_present = Some(g.geotransform_present());
    let mut writer = GeoTiffWriter::create(path, &header, &RasterWriteOptions::default())?;
    let mut invalid = false;
    for y in (0..rows).step_by(MASK_ROWS) {
        let h = MASK_ROWS.min(rows - y);
        let window = Window::new(0, y, cols, h);
        let mask = g.read_mask(window, None)?.unwrap_or_else(|| vec![255; cols * h]);
        invalid |= mask.contains(&0);
        writer.write_rows(&RasterData::U8(mask), h, None)?;
    }
    writer.finish()?;
    Ok(invalid)
}

#[savvy]
pub struct TrRast {
    pub(crate) inner: RastInner,
}

impl TrRast {
    pub(crate) fn from_dataset(ds: RasterDataset) -> Self {
        Self { inner: RastInner::Eager { ds: Box::new(ds), meta_source: None } }
    }

    pub(crate) fn from_lazy(lazy: LazyRaster) -> Self {
        Self { inner: RastInner::Lazy { lazy: Mutex::new(lazy), source: None, meta_source: None } }
    }

    pub(crate) fn from_lazy_with_source(lazy: LazyRaster, source: SourcePath) -> Self {
        Self { inner: RastInner::Lazy { lazy: Mutex::new(lazy), source: Some(Box::new(source)), meta_source: None } }
    }

    fn from_lazy_with_meta_source(lazy: LazyRaster, meta_source: Option<Box<SourcePath>>) -> Self {
        Self { inner: RastInner::Lazy { lazy: Mutex::new(lazy), source: None, meta_source } }
    }

    fn cloned_meta_source(&self) -> Option<Box<SourcePath>> {
        match &self.inner {
            RastInner::Lazy { source: Some(s), .. } => Some(s.clone()),
            RastInner::Lazy { meta_source: Some(s), .. } | RastInner::Eager { meta_source: Some(s), .. } => Some(s.clone()),
            _ => None,
        }
    }

    pub(crate) fn has_any_source(&self) -> bool {
        matches!(
            &self.inner,
            RastInner::Lazy { source: Some(_), .. }
                | RastInner::Lazy { meta_source: Some(_), .. }
                | RastInner::Eager { meta_source: Some(_), .. }
        )
    }

    pub(crate) fn source_path(&self) -> Option<&str> {
        match &self.inner {
            RastInner::Lazy { source: Some(s), .. } => s.as_fresh_str(),
            _ => None,
        }
    }

    pub(crate) fn stream_source_path(&self) -> Option<&str> {
        match &self.inner {
            RastInner::Lazy { source: Some(s), .. } => s.as_stream_str(),
            _ => None,
        }
    }

    pub(crate) fn metadata_source_path(&self) -> Option<&str> {
        match &self.inner {
            RastInner::Lazy { source: Some(s), .. } => s.as_fresh_str(),
            RastInner::Lazy { meta_source: Some(s), .. } | RastInner::Eager { meta_source: Some(s), .. } => s.as_fresh_str(),
            _ => None,
        }
    }

    // A raster in memory: without a mask, as its dataset, which holds everything.
    pub(crate) fn from_memory(raster: LazyRaster) -> savvy::Result<Self> {
        Self::from_memory_with_meta_source(raster, None)
    }

    fn from_memory_with_meta_source(raster: LazyRaster, meta_source: Option<Box<SourcePath>>) -> savvy::Result<Self> {
        if raster.has_mask() {
            return Ok(Self::from_lazy_with_meta_source(raster, meta_source));
        }
        let ds = raster.shared_dataset().ok_or_else(|| savvy::Error::new("the raster is not in memory"))?;
        drop(raster);
        Ok(Self { inner: RastInner::Eager { ds: Box::new(Arc::unwrap_or_clone(ds)), meta_source } })
    }

    pub(crate) fn dispatch<T>(
        &self,
        eager: impl FnOnce(&RasterDataset) -> savvy::Result<T>,
        lazy: impl FnOnce(&mut LazyRaster) -> savvy::Result<T>,
    ) -> savvy::Result<T> {
        match &self.inner {
            RastInner::Eager { ds, .. } => eager(ds),
            RastInner::Lazy { lazy: m, .. } => {
                let mut guard = m.lock().map_err(|_| savvy::Error::new("Poisoned LazyRaster lock"))?;
                lazy(&mut guard)
            }
        }
    }

    fn dispatch_ok<T>(&self, eager: impl FnOnce(&RasterDataset) -> T, lazy: impl FnOnce(&mut LazyRaster) -> T) -> savvy::Result<T> {
        self.dispatch(|ds| Ok(eager(ds)), |g| Ok(lazy(g)))
    }

    pub(crate) fn srs(&self) -> savvy::Result<SpatialRef> {
        self.dispatch_ok(|ds| ds.crs(), |g| g.crs())
    }

    // Band descriptions as core reports them; empty when a band has none.
    pub(crate) fn descriptions(&self) -> savvy::Result<Vec<String>> {
        let from = |meta: &[terrio::BandMetadata], n: usize| -> Vec<String> {
            (0..n).map(|i| meta.get(i).and_then(|m| m.description.clone()).unwrap_or_default()).collect()
        };
        self.dispatch_ok(|ds| from(&ds.band_metadata, ds.band_count()), |g| from(g.band_metadata(), g.band_count()))
    }

    // Names for R's `names()`: the band descriptions, or `lyr.N` where a band has none.
    pub(crate) fn display_names(&self) -> savvy::Result<Vec<String>> {
        Ok(self.descriptions()?.into_iter().enumerate().map(|(i, d)| if d.is_empty() { format!("lyr.{}", i + 1) } else { d }).collect())
    }

    pub(crate) fn materialize_dataset(&self) -> savvy::Result<RasterDataset> {
        self.dispatch(
            |ds| Ok(ds.clone()),
            |g| match g.dataset() {
                Some(ds) => Ok(ds.clone()),
                None => g.read().map_err(to_err),
            },
        )
    }

    // A window-capable `LazyRaster` sharing this one's reader, without reading pixels.
    pub(crate) fn to_lazy_handle(&self) -> savvy::Result<LazyRaster> {
        self.dispatch_ok(|ds| LazyRaster::from(ds.clone()), |g| g.shared())
    }

    pub(crate) fn grid_metadata(&self) -> savvy::Result<([f64; 6], usize, usize, SpatialRef)> {
        self.dispatch_ok(
            |ds| (ds.geo_transform(), ds.raster.cols, ds.raster.rows, ds.crs()),
            |g| (g.geo_transform(), g.width(), g.height(), g.crs()),
        )
    }

    pub(crate) fn to_bytes_vec(&self, filename: &str, mut opts: RasterWriteOptions) -> savvy::Result<Vec<u8>> {
        let mut lazy = self.to_lazy_handle()?;
        opts = lazy.with_copied_overviews(filename, &opts).map_err(to_err)?;
        lazy.prepare_output_mask(filename, &mut opts, Window::full(lazy.width(), lazy.height()), None).map_err(to_err)?;
        let ds = self.materialize_dataset()?;
        terrio::memory::write_raster_bytes(&ds, filename, &opts).map_err(to_err)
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
        if v.is_na() || v < 2 {
            return Err(savvy::Error::new("overview decimation factors must be integers >= 2"));
        }
        ovs.push(v as usize);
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
        // Core reads formats without a windowed reader whole, so its errors are real ones.
        let source = SourcePath::from_open_path(path);
        if lazy {
            Ok(Self::from_lazy_with_source(LazyRaster::open(path).map_err(to_err)?, source))
        } else {
            Self::from_memory_with_meta_source(LazyRaster::open_whole(path).map_err(to_err)?, Some(Box::new(source)))
        }
    }

    pub fn open_bytes(raw: RawSexp, name: &str, lazy: bool) -> savvy::Result<Self> {
        let bytes = raw.as_slice().to_vec();
        if lazy {
            Ok(Self::from_lazy(terrio::memory::open_raster_lazy_bytes(bytes, name).map_err(to_err)?))
        } else {
            Self::from_memory(terrio::memory::open_raster_whole_bytes(bytes, name).map_err(to_err)?)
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
        // R does not take core's warnings elsewhere: drop those of earlier calls.
        let _ = terrio::warnings::take();
        let built = dataset_from_values(&vec_vals, rows as usize, cols as usize, bands as usize, gt_arr, crs, nd_opt, &name_vec, data_type);
        // Taken before the first `r_warn`, which fails under `options(warn = 2)`, so none stays queued.
        for warning in terrio::warnings::take() {
            savvy::io::r_warn(&warning)?;
        }
        Ok(Self::from_dataset(built?))
    }

    pub fn dims(&self) -> savvy::Result<Sexp> {
        let (rows, cols, bands) =
            self.dispatch_ok(|ds| (ds.raster.rows, ds.raster.cols, ds.band_count()), |g| (g.height(), g.width(), g.band_count()))?;
        let mut out = OwnedIntegerSexp::new(3)?;
        out.set_elt(0, rows as i32)?;
        out.set_elt(1, cols as i32)?;
        out.set_elt(2, bands as i32)?;
        Ok(out.into())
    }

    pub fn extent(&self) -> savvy::Result<Sexp> {
        let ext = self.dispatch_ok(
            |ds| {
                let e = ds.raster.extent();
                extent_to_r(e.x_min, e.y_min, e.x_max, e.y_max)
            },
            |g| {
                let e = g.extent();
                extent_to_r(e.x_min, e.y_min, e.x_max, e.y_max)
            },
        )?;
        let mut out = OwnedRealSexp::new(4)?;
        out.as_mut_slice().copy_from_slice(&ext);
        Ok(out.into())
    }

    pub fn res(&self) -> savvy::Result<Sexp> {
        let (gt, _, _, _) = self.grid_metadata()?;
        let r = [gt[1].hypot(gt[4]), gt[2].hypot(gt[5])];
        let mut out = OwnedRealSexp::new(2)?;
        out.as_mut_slice().copy_from_slice(&r);
        Ok(out.into())
    }

    pub fn crs_info(&self) -> savvy::Result<Sexp> {
        let srs = self.srs()?;
        srs_to_sexp(&srs, None)
    }

    // Copy-on-modify CRS override without materializing lazy rasters.
    // A new handle with `crs` assigned (core `LazyRaster::assign_crs`, as `gdal_translate -a_srs`).
    pub fn with_crs(&self, crs: &str) -> savvy::Result<Self> {
        let mut lazy = self.to_lazy_handle()?;
        lazy.assign_crs(&parse_srs_opt(crs)?.unwrap_or_default());
        Ok(Self::from_lazy_with_meta_source(lazy, self.cloned_meta_source()))
    }

    pub fn band_names(&self) -> savvy::Result<Sexp> {
        let names = self.display_names()?;
        let mut out = OwnedStringSexp::new(names.len())?;
        for (i, nm) in names.iter().enumerate() {
            out.set_elt(i, nm)?;
        }
        Ok(out.into())
    }

    // A new handle with band descriptions assigned (core `LazyRaster::assign_band_descriptions`).
    pub fn with_band_names(&self, names: StringSexp) -> savvy::Result<Self> {
        let names: Vec<String> = names.iter().map(std::string::ToString::to_string).collect();
        let mut lazy = self.to_lazy_handle()?;
        lazy.assign_band_descriptions(&names).map_err(to_err)?;
        Ok(Self::from_lazy_with_meta_source(lazy, self.cloned_meta_source()))
    }

    pub fn driver_name(&self) -> savvy::Result<Sexp> {
        let drv = self.dispatch_ok(|ds| ds.driver, |g| g.driver())?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, drv.info().name)?;
        Ok(out.into())
    }

    pub fn data_type(&self) -> savvy::Result<Sexp> {
        let dt = self.dispatch_ok(|ds| ds.raster.data_type.as_str(), |g| g.data_type().as_str())?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, dt)?;
        Ok(out.into())
    }

    pub fn is_lazy(&self) -> savvy::Result<Sexp> {
        let flag = self.dispatch_ok(|_| false, |g| g.is_lazy())?;
        let mut out = OwnedLogicalSexp::new(1)?;
        out.set_elt(0, flag)?;
        Ok(out.into())
    }

    pub fn overviews(&self) -> savvy::Result<Sexp> {
        let ovs = self.dispatch_ok(|_| Vec::new(), |g| g.overviews())?;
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
        let rinfo = self.dispatch(
            |ds| Ok(raster_info(ds, &opts)),
            |g| if stats { Ok(raster_info(&g.read().map_err(to_err)?, &opts)) } else { lazy_raster_info(g, &opts).map_err(to_err) },
        )?;
        let json = serde_json::to_string(&terrio::info::Info::Raster(Box::new(rinfo))).map_err(to_err)?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &json)?;
        Ok(out.into())
    }

    pub fn info_text(&self) -> savvy::Result<Sexp> {
        let opts = InfoOptions { statistics: false, histogram: false };
        let rinfo = self.dispatch(|ds| Ok(raster_info(ds, &opts)), |g| lazy_raster_info(g, &opts).map_err(to_err))?;
        let text = terrio::info::Info::Raster(Box::new(rinfo)).to_text();
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &text)?;
        Ok(out.into())
    }

    // Writes the per-dataset mask (0 for invalid cells) as a one-band Byte GeoTIFF on the raster's
    // grid, some rows at a time. `FALSE` when no cell is invalid (without a mask, no file is written).
    pub fn write_mask(&self, path: &str) -> savvy::Result<Sexp> {
        let invalid = self.dispatch(|_| Ok(false), |g| write_mask(g, path).map_err(to_err))?;
        let mut out = OwnedLogicalSexp::new(1)?;
        out.set_elt(0, invalid)?;
        Ok(out.into())
    }

    // Read all pixel values as `f64` (band-major, row-major top-down; nodata & masks mapped to `NA_real_`).
    pub fn values(&self, unscale: bool) -> savvy::Result<Sexp> {
        let opts = FloatReadOptions { bands: Vec::new(), overview: None, unscale };
        let vals = self.dispatch(
            |ds| ds.read_window_f64(Window::full(ds.raster.cols, ds.raster.rows), &opts).map_err(to_err),
            |g| g.read_window_f64(Window::full(g.width(), g.height()), &opts).map_err(to_err),
        )?;
        nan_vec_to_real_sxp(&vals)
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
        let needs_unscale = unscale
            && self.dispatch_ok(
                |ds| has_non_identity_scale(ds, &band_vec),
                |g| {
                    has_non_identity_scale(&g.header(), &band_vec)
                        || has_mixed_band_types(g, &band_vec)
                        || has_inexact_64bit_nodata(g, &band_vec, ov)
                },
            )?;

        if !needs_unscale {
            let wopts = WindowOptions { bands: band_vec, overview: ov };
            return Self::from_memory(self.to_lazy_handle()?.read_window_masked(win, &wopts).map_err(to_err)?);
        }

        let all_names = self.descriptions()?;
        let srs = self.srs()?;
        let mut lazy = self.to_lazy_handle()?;
        let total_bands = lazy.band_count();
        let chosen_bands: Vec<usize> = if band_vec.is_empty() { (1..=total_bands).collect() } else { band_vec };
        let chosen_names: Vec<String> = chosen_bands.iter().map(|&b1| all_names.get(b1 - 1).cloned().unwrap_or_default()).collect();

        let fopts = FloatReadOptions { bands: chosen_bands.clone(), overview: ov, unscale: true };
        let vals = lazy.read_window_f64(win, &fopts).map_err(to_err)?;
        let new_gt = lazy.window_geo_transform(win, ov).map_err(to_err)?;
        let crs_wkt = srs.to_wkt().unwrap_or_default();
        // Unscaled physical values already encode invalid pixels as `NaN` (do not reapply raw stored sentinel).
        let ds = dataset_from_values(&vals, win.height, win.width, chosen_bands.len(), new_gt, &crs_wkt, None, &chosen_names, "float64")?;
        Ok(Self::from_dataset(ds))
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
        self.dispatch(|ds| terrio::write_raster_dataset(ds, path, &opts).map_err(to_err), |g| g.write(path, &opts).map_err(to_err))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn to_bytes(
        &self,
        filename: &str,
        driver: &str,
        compress: &str,
        cog: bool,
        tile_size: i32,
        overviews: IntegerSexp,
        co_keys: StringSexp,
        co_vals: StringSexp,
    ) -> savvy::Result<Sexp> {
        let opts = build_write_options(driver, compress, cog, tile_size, overviews, co_keys, co_vals)?;
        let bytes = self.to_bytes_vec(filename, opts)?;
        let mut out = OwnedRawSexp::new(bytes.len())?;
        out.as_mut_slice().copy_from_slice(&bytes);
        Ok(out.into())
    }
}

fn selected_bands(total: usize, bands: &[usize]) -> Vec<usize> {
    if bands.is_empty() { (1..=total).collect() } else { bands.iter().copied().filter(|&b| (1..=total).contains(&b)).collect() }
}

fn has_non_identity_scale(header: &RasterDataset, bands: &[usize]) -> bool {
    selected_bands(header.band_count(), bands).into_iter().any(|b| terrio::ops::pixel::band_scale_offset(header, b) != (1.0, 0.0))
}

fn has_mixed_band_types(g: &LazyRaster, bands: &[usize]) -> bool {
    let chosen = selected_bands(g.band_count(), bands);
    let Some(&first) = chosen.first() else {
        return false;
    };
    let first_dt = g.band_data_type(first);
    chosen[1..].iter().any(|&b| g.band_data_type(b) != first_dt)
}

fn has_inexact_64bit_nodata(g: &LazyRaster, bands: &[usize], overview: Option<usize>) -> bool {
    if overview.is_none() && g.has_mask() {
        return false;
    }
    const MAX_EXACT_F64_INT: f64 = (1u64 << 53) as f64;
    selected_bands(g.band_count(), bands).into_iter().any(|b| {
        matches!(g.band_data_type(b), DataType::I64 | DataType::U64)
            && g.band_nodata_for_type(b, overview).is_some_and(|nd| nd.abs() >= MAX_EXACT_F64_INT)
    })
}

fn cog_validation_options(strict: bool, profile: &str, has_full_check: bool, full_check: bool) -> savvy::Result<CogValidationOptions> {
    let prof = match profile {
        "rio-cogeo" => CogValidationProfile::RioCogeo,
        "gdal" => CogValidationProfile::Gdal,
        _ => return Err(savvy::Error::new("`profile` must be \"rio-cogeo\" or \"gdal\"")),
    };
    Ok(CogValidationOptions { strict, profile: prof, full_check: if has_full_check { Some(full_check) } else { None } })
}

fn cog_validation_to_sexp(res: CogValidation) -> savvy::Result<Sexp> {
    let mut out = OwnedListSexp::new(3, true)?;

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

    Ok(out.into())
}

enum OpenedBytes {
    Raster(TrRast),
    Vector(TrVect),
}

// Open a raster or vector dataset from an in-memory raw byte buffer (`terrio::memory`).
#[savvy]
pub fn tr_open_bytes_impl(raw: RawSexp, filename: &str, lazy: bool) -> savvy::Result<Sexp> {
    let opened = if lazy {
        OpenedBytes::Raster(TrRast::open_bytes(raw, filename, lazy)?)
    } else {
        match terrio::memory::open_whole_bytes(raw.as_slice().to_vec(), filename).map_err(to_err)? {
            WholeDataset::Raster(raster) => OpenedBytes::Raster(TrRast::from_memory(*raster)?),
            WholeDataset::Vector(ds) => OpenedBytes::Vector(TrVect { ds, layer_idx: 0 }),
        }
    };
    let kind_str = match &opened {
        OpenedBytes::Raster(_) => "raster",
        OpenedBytes::Vector(_) => "vector",
    };
    let mut kind = OwnedStringSexp::new(1)?;
    kind.set_elt(0, kind_str)?;
    let mut out = OwnedListSexp::new(2, true)?;
    out.set_name_and_value(0, "kind", kind)?;
    // `into_external_pointer()` returns an unprotected SEXP; create it only after all prior R
    // allocations and pass it straight to `set_name_and_value()`, which protects its value
    // before allocating the slot name.
    let handle_sexp = match opened {
        OpenedBytes::Raster(r) => r.into_external_pointer(),
        OpenedBytes::Vector(v) => v.into_external_pointer(),
    };
    out.set_name_and_value(1, "handle", handle_sexp)?;
    Ok(out.into())
}

// Validate a Cloud Optimized GeoTIFF file path or raw byte buffer.
#[savvy]
pub fn tr_validate_cog_path_impl(path: &str, strict: bool, profile: &str, has_full_check: bool, full_check: bool) -> savvy::Result<Sexp> {
    let opts = cog_validation_options(strict, profile, has_full_check, full_check)?;
    let res = terrio::validate_cog_with_options(path, &opts).map_err(to_err)?;
    cog_validation_to_sexp(res)
}

#[savvy]
pub fn tr_validate_cog_bytes_impl(
    raw: RawSexp,
    strict: bool,
    profile: &str,
    has_full_check: bool,
    full_check: bool,
) -> savvy::Result<Sexp> {
    let opts = cog_validation_options(strict, profile, has_full_check, full_check)?;
    let res = terrio::validate_cog_bytes(raw.as_slice(), &opts).map_err(to_err)?;
    cog_validation_to_sexp(res)
}

// Parse and format any CRS input (`EPSG:XXXX`, WKT, PROJ, PROJJSON).
#[savvy]
pub fn tr_parse_crs_impl(crs: &str) -> savvy::Result<Sexp> {
    if crs.trim().is_empty() {
        return srs_to_sexp(&SpatialRef::default(), None);
    }
    let srs = SpatialRef::parse(crs).map_err(to_err)?;
    srs_to_sexp(&srs, Some(crs))
}

#[cfg(test)]
mod bytes_tests {
    use super::*;

    #[test]
    fn lazy_cog_to_bytes_preserves_overviews_like_write() {
        let data: Vec<f64> = (0..(600 * 600)).map(|i| i as f64).collect();
        let ds = dataset_from_values(&data, 600, 600, 1, [0.0, 1.0, 0.0, 600.0, 0.0, -1.0], "EPSG:4326", None, &[], "float64").unwrap();
        let mut cog_opts = RasterWriteOptions {
            driver: Some(RasterDriver::Cog),
            compression: Some("DEFLATE".into()),
            tile_size: Some(256),
            overviews: vec![2],
            ..Default::default()
        };
        let src_bytes = terrio::memory::write_raster_bytes(&ds, "src.tif", &cog_opts).unwrap();
        let lazy = terrio::memory::open_raster_lazy_bytes(src_bytes, "src.tif").unwrap();
        let tr = TrRast::from_lazy(lazy);

        // Re-encode as COG without specifying `overviews`: must copy source overviews.
        cog_opts.overviews.clear();
        cog_opts.tile_size = None;
        let out_bytes = tr.to_bytes_vec("out.tif", cog_opts).unwrap();
        let out_lazy = terrio::memory::open_raster_lazy_bytes(out_bytes.clone(), "out.tif").unwrap();
        assert!(!out_lazy.overviews().is_empty(), "expected copied overviews on lazy COG to_bytes");
        let val = terrio::validate_cog_bytes(&out_bytes, &CogValidationOptions { strict: true, ..Default::default() }).unwrap();
        assert!(val.is_valid, "expected valid strict COG, got errors={:?} warnings={:?}", val.errors, val.warnings);
    }

    #[test]
    fn multi_layer_kml_round_trips_to_gpkg_bytes() {
        let kml = br#"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2"><Document>
  <Folder><name>layer_a</name><Placemark><name>a</name><Point><coordinates>0,0</coordinates></Point></Placemark></Folder>
  <Folder><name>layer_b</name><Placemark><name>b</name><Point><coordinates>1,1</coordinates></Point></Placemark></Folder>
</Document></kml>"#;
        let terrio::Dataset::Vector(ds) = terrio::memory::open_bytes(kml.to_vec(), "multi.kml").unwrap() else {
            panic!("expected vector dataset");
        };
        let names: Vec<&str> = ds.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["layer_a", "layer_b"]);

        let gpkg_all = terrio::memory::write_vector_bytes(&ds.layers, "all.gpkg", &terrio::VectorWriteOptions::default()).unwrap();
        let terrio::Dataset::Vector(back_all) = terrio::memory::open_bytes(gpkg_all, "all.gpkg").unwrap() else {
            panic!("expected vector dataset");
        };
        let back_names: Vec<&str> = back_all.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(back_names, vec!["layer_a", "layer_b"]);

        let err = terrio::memory::open_raster_lazy_bytes(b"{\"type\":\"FeatureCollection\",\"features\":[]}".to_vec(), "pts.geojson")
            .unwrap_err();
        assert!(err.to_string().contains("vector dataset, not a raster"), "unexpected error: {err}");
    }

    #[test]
    fn source_path_tracks_sidecars_and_filters_relative_subdatasets() {
        let dir = std::env::temp_dir().join(format!("terrio_r_source_path_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tif = dir.join("src.tif");
        std::fs::write(&tif, b"abc").unwrap();
        let sp = SourcePath::from_open_path(tif.to_str().unwrap());
        assert!(sp.as_stream_str().is_some());

        // Creating an .aux.xml sidecar invalidates the stamp.
        let aux = dir.join("src.tif.aux.xml");
        std::fs::write(&aux, b"<PAMDataset/>").unwrap();
        assert!(sp.as_fresh_str().is_none());
        assert!(sp.as_stream_str().is_none());

        // Remote URLs keep streaming; relative subdataset strings fall back on non-VRT warps.
        let url = SourcePath::from_open_path("https://example.com/a.tif");
        assert_eq!(url.as_stream_str(), Some("https://example.com/a.tif"));
        let sub = SourcePath::from_open_path("NETCDF:\"data/x.nc\":temp");
        assert_eq!(sub.as_fresh_str(), Some("NETCDF:\"data/x.nc\":temp"));
        assert!(sub.as_stream_str().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
