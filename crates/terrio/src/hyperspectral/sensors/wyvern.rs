// SPDX-FileCopyrightText: Copyright (c) 2025-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Wyvern Dragonette GeoTIFF reading adapted from opengeos/HyperCoast (wyvern.py).

//! Wyvern Dragonette hyperspectral GeoTIFF reader.

use crate::hyperspectral::tables::{WYVERN_DRAGONETTE1_WAVELENGTHS_NM, WYVERN_DRAGONETTE3_WAVELENGTHS_NM, ensure_nm};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, RasterBacking, Sensor, SpectralCube};
use crate::{Error, RasterDataset, Result};
use std::sync::Arc;

pub(crate) fn open_path(path: &str, options: &OpenOptions) -> Result<SpectralCube> {
    let lazy = crate::LazyRaster::open(path)?;
    open_raster_meta(
        lazy.height(),
        lazy.width(),
        lazy.band_count(),
        lazy.geo_transform(),
        lazy.crs().to_crs_info(),
        lazy.nodata(),
        &lazy.metadata(),
        RasterBacking::Path(path.to_string()),
        options,
    )
}

pub(crate) fn open_raster_dataset(ds: RasterDataset, options: &OpenOptions) -> Result<SpectralCube> {
    let rows = ds.raster.rows;
    let cols = ds.raster.cols;
    let n_bands = ds.raster.bands;
    let gt = ds.geo_transform();
    let crs = ds.crs().to_crs_info();
    let nodata = ds.nodata();
    let metadata = ds.raster.metadata.clone();
    open_raster_meta(rows, cols, n_bands, gt, crs, nodata, &metadata, RasterBacking::Dataset(Arc::new(ds)), options)
}

fn parse_band_name_wavelengths(metadata: &[(String, String)], n_bands: usize) -> Option<Vec<f64>> {
    let mut out = Vec::with_capacity(n_bands);
    for b in 1..=n_bands {
        let key = format!("band_{b}_name");
        let name = metadata.iter().find(|(k, _)| k == &key).map(|(_, v)| v.as_str())?;
        // Wyvern uses descriptions like "Band_503" or "Band_503_nm".
        let token = name.split('_').nth(1)?;
        let wl: f64 = token.parse().ok()?;
        if !wl.is_finite() {
            return None;
        }
        out.push(wl);
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn open_raster_meta(
    rows: usize,
    cols: usize,
    n_bands: usize,
    gt: [f64; 6],
    crs: wbraster::CrsInfo,
    nodata: Option<f64>,
    metadata: &[(String, String)],
    backing: RasterBacking,
    options: &OpenOptions,
) -> Result<SpectralCube> {
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(wyvern): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wl.clone()
    } else if let Some(vals) = parse_band_name_wavelengths(metadata, n_bands) {
        vals
    } else if let Some(vals) = super::enmap::parse_wavelength_metadata(metadata)
        && vals.len() == n_bands
    {
        ensure_nm(&vals, None)
    } else if n_bands == WYVERN_DRAGONETTE1_WAVELENGTHS_NM.len() {
        WYVERN_DRAGONETTE1_WAVELENGTHS_NM.to_vec()
    } else if n_bands == WYVERN_DRAGONETTE3_WAVELENGTHS_NM.len() {
        WYVERN_DRAGONETTE3_WAVELENGTHS_NM.to_vec()
    } else {
        (1..=n_bands).map(|i| i as f64).collect()
    };

    let fwhm_nm = super::validate_fwhm("wyvern", options.fwhm.as_deref(), n_bands)?;

    Ok(SpectralCube {
        sensor: Sensor::Wyvern,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef: Georeferencing::Grid { crs, geo_transform: gt },
        orthorectified: true,
        nodata,
        attributes: serde_json::json!({"sensor": "wyvern"}),
        source: CubeSource::Raster { backing, scale: 1.0, offset: 0.0, fill_value: nodata, window: None },
    })
}
