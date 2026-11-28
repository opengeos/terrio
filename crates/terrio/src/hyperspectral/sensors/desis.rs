// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// DESIS GeoTIFF reading adapted from opengeos/HyperCoast (desis.py).

//! DLR DESIS hyperspectral GeoTIFF reader.

use crate::hyperspectral::tables::{DESIS_WAVELENGTHS_NM, ensure_nm};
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
    let mut wavelength_source = "table";
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(desis): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wavelength_source = "options";
        wl.clone()
    } else if let Some(vals) = super::enmap::parse_wavelength_metadata(metadata)
        && vals.len() == n_bands
    {
        wavelength_source = "metadata";
        ensure_nm(&vals, None)
    } else if n_bands == DESIS_WAVELENGTHS_NM.len() {
        DESIS_WAVELENGTHS_NM.to_vec()
    } else {
        wavelength_source = "index";
        (1..=n_bands).map(|i| i as f64).collect()
    };

    if let Some(ref f) = options.fwhm
        && f.len() != n_bands
    {
        return Err(Error::InvalidArgument(format!("hyperspectral(desis): supplied {} FWHM values for a {n_bands}-band cube", f.len())));
    }

    Ok(SpectralCube {
        sensor: Sensor::Desis,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm: options.fwhm.clone(),
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef: Georeferencing::Grid { crs, geo_transform: gt },
        orthorectified: true,
        nodata,
        attributes: serde_json::json!({"sensor": "desis", "wavelength_source": wavelength_source}),
        source: CubeSource::Raster { backing, scale: 1.0, offset: 0.0, fill_value: nodata, window: None },
    })
}
