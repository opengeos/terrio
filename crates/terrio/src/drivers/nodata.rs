// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdalpamdataset.cpp
//     frmts/hfa/hfadataset.cpp
// No code is translated from these sources.

//! Fixes for rasters read by wbraster's drivers: whether the file declares a nodata value (the
//! drivers default to -9999 when it does not), and CRSs the drivers miss.

use super::common;
use crate::RasterDataset;
use crate::formats::RasterDriver;
use std::path::Path;
use wbraster::Raster;

/// Wraps a raster read by wbraster, with what the file really declares.
pub(crate) fn finish(path: &str, driver: RasterDriver, mut raster: Raster) -> RasterDataset {
    let p = Path::new(path);
    let has_nodata = match driver {
        // Formats without a nodata value of their own (GDAL may keep one in `.aux.xml`).
        RasterDriver::PNG | RasterDriver::JPEG | RasterDriver::XYZ | RasterDriver::GPKG => false,
        RasterDriver::RST => rst_flag(p, &mut raster),
        // DTED's void value.
        RasterDriver::DTED => {
            raster.nodata = -32767.0;
            true
        }
        // PCRaster marks missing REAL4 cells with NaN, which GDAL reports as the lowest float.
        RasterDriver::PCRaster => {
            if let wbraster::raster::RasterData::F32(v) = &mut raster.data {
                for x in v.iter_mut().filter(|x| x.is_nan()) {
                    *x = -f32::MAX;
                }
                raster.nodata = -f32::MAX as f64;
            }
            true
        }
        _ => true,
    };
    RasterDataset::with_driver(raster, driver, has_nodata)
}

/// Fills in what a GDAL `.aux.xml` sidecar holds and the file does not: CRS, geotransform,
/// nodata; and the band color interpretations, which override the file's as GDAL reads them.
pub(crate) fn apply_pam(path: &str, ds: &mut RasterDataset) {
    if let Some(pam) = common::read_pam(Path::new(path)) {
        apply(pam, ds);
    }
}

/// Fills in what a sidecar holds and the dataset does not.
pub(crate) fn apply(pam: common::Pam, ds: &mut RasterDataset) {
    if !ds.has_nodata && !pam.band_nodata.is_empty() {
        ds.band_nodata = (1..=ds.raster.bands)
            .map(|b| pam.band_nodata.iter().find(|(i, _)| *i == b).map(|(_, v)| *v).or(pam.dataset_nodata).or(ds.nodata()))
            .collect();
        ds.has_nodata = ds.band_nodata[0].is_some();
        ds.raster.nodata = ds.band_nodata[0].unwrap_or(-9999.);
    }
    if ds.raster.crs.is_unknown()
        && let Some(crs) = pam.crs
    {
        ds.raster.crs = crs;
    }
    if let Some(gt) = pam.geo_transform
        && ds.affine.is_none()
        && ds.geotransform_present != Some(true)
        && ds.raster.x_min == 0.0
        && ds.raster.cell_size_x == 1.0
        && ds.raster.cell_size_y == 1.0
        && gt.iter().all(|v| v.is_finite())
    {
        ds.set_geo_transform(gt);
    }
    if !ds.has_nodata
        && let Some(nd) = pam.nodata
    {
        ds.raster.nodata = nd;
        ds.has_nodata = true;
    }
    let bands = ds.raster.bands;
    let color_tables: Vec<(usize, Vec<[u8; 4]>)> = pam.band_color_table.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let colors: Vec<(usize, String)> = pam.band_color_interp.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let categories: Vec<(usize, Vec<String>)> = pam.band_categories.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    let rats: Vec<(usize, crate::RasterAttributeTable)> = pam.band_rat.into_iter().filter(|(b, _)| (1..=bands).contains(b)).collect();
    if (!color_tables.is_empty() || !colors.is_empty() || !categories.is_empty() || !rats.is_empty()) && ds.band_metadata.len() < bands {
        ds.band_metadata.resize_with(bands, Default::default);
    }
    for (band, table) in color_tables {
        if band == 1 {
            ds.color_table = table;
            ds.band_metadata[0].color_interp = Some("Palette".into());
        }
    }
    for (band, color) in colors {
        ds.band_metadata[band - 1].color_interp = Some(color);
    }
    for (band, cats) in categories {
        ds.band_metadata[band - 1].categories = cats;
    }
    for (band, rat) in rats {
        ds.band_metadata[band - 1].rat = Some(rat);
    }
}

/// Whether an Idrisi raster declares nodata (`flag def'n` of missing data or background), and
/// its value.
fn rst_flag(path: &Path, raster: &mut Raster) -> bool {
    let Ok(text) = std::fs::read_to_string(common::sibling(path, "rdc")) else { return false };
    let get = |k: &str| {
        text.lines().find(|l| l.to_ascii_lowercase().starts_with(k)).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string())
    };
    let def = get("flag def").unwrap_or_default().to_ascii_lowercase();
    match get("flag value").and_then(|v| common::parse_f64(&v)) {
        Some(v) if def == "missing data" || def == "background" => {
            raster.nodata = v;
            true
        }
        _ => false,
    }
}
