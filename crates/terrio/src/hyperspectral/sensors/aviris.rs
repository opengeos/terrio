// SPDX-FileCopyrightText: Copyright (c) 2024 Jack McNelis <jjmcne@gmail.com>
// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// AVIRIS ENVI and AVIRIS-3/5 NetCDF-4 handling adapted from opengeos/HyperCoast (aviris.py).

//! NASA AVIRIS Classic/NG (ENVI `.hdr`) and AVIRIS-3/5 (NetCDF-4) hyperspectral reader.

use super::{attr_f64, attr_str, crs_from_text, read_array_f64};
use crate::hyperspectral::tables::{ensure_fwhm_nm, ensure_nm, round2};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, RasterBacking, Sensor, SpectralCube};
use crate::raster::CrsInfo;
use crate::{Error, RasterDataset, Result, multidim};
use std::path::Path;
use std::sync::Arc;

/// Opens an AVIRIS scene from a local ENVI/GeoTIFF path or a local/remote NetCDF-4 path.
pub(crate) fn open_path(path: &str, options: &OpenOptions) -> Result<SpectralCube> {
    if super::is_hdf_or_netcdf_name(path) {
        let md = multidim::open(path)?;
        return open_multidim(md, options);
    }
    let p = Path::new(path);
    let spectral = if crate::drivers::envi::is_envi(p) { Some(crate::drivers::envi::read_spectral_header(p)?) } else { None };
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
        spectral,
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
    open_raster_meta(rows, cols, n_bands, gt, crs, nodata, &metadata, RasterBacking::Dataset(Arc::new(ds)), None, options)
}

#[allow(clippy::too_many_arguments)]
fn open_raster_meta(
    rows: usize,
    cols: usize,
    n_bands: usize,
    gt: [f64; 6],
    crs: CrsInfo,
    nodata: Option<f64>,
    metadata: &[(String, String)],
    backing: RasterBacking,
    spectral: Option<crate::drivers::envi::EnviSpectralHeader>,
    options: &OpenOptions,
) -> Result<SpectralCube> {
    let fill_value = nodata.or_else(|| spectral.as_ref().and_then(|s| s.data_ignore_value)).or(Some(-9999.0));
    let scale =
        spectral.as_ref().and_then(|s| s.reflectance_scale_factor).filter(|&sf| sf.is_finite() && sf != 0.0).map_or(1.0, |sf| 1.0 / sf);

    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(aviris): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wl.clone()
    } else if let Some(ref hdr) = spectral
        && hdr.wavelengths.len() == n_bands
    {
        ensure_nm(&hdr.wavelengths, hdr.wavelength_units.as_deref()).into_iter().map(round2).collect()
    } else if let Some(vals) = super::enmap::parse_wavelength_metadata(metadata)
        && vals.len() == n_bands
    {
        ensure_nm(&vals, None).into_iter().map(round2).collect()
    } else {
        Vec::new()
    };

    let fwhm_nm = super::validate_fwhm("aviris", options.fwhm.as_deref(), n_bands)?
        .or_else(|| spectral.as_ref().filter(|h| h.fwhm.len() == n_bands).map(|h| ensure_fwhm_nm(&h.fwhm, h.wavelength_units.as_deref())));
    let good_wavelengths = spectral.as_ref().filter(|h| h.bbl.len() == n_bands).map(|h| h.bbl.iter().map(|&b| b != 0).collect());

    Ok(SpectralCube {
        sensor: Sensor::Aviris,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths,
        band_indices: (0..n_bands).collect(),
        georef: Georeferencing::Grid { crs, geo_transform: gt },
        orthorectified: true,
        nodata: fill_value,
        attributes: serde_json::json!({"Conventions": "CF-1.6", "standard_name": "reflectance"}),
        source: CubeSource::Raster { backing, scale, offset: 0.0, fill_value, window: None },
    })
}

/// Opens an AVIRIS-3/5 orthocorrected NetCDF-4 file lazily (local or remote HTTP/S3).
pub(crate) fn open_multidim(md: multidim::Dataset, options: &OpenOptions) -> Result<SpectralCube> {
    let group = match options.group.as_deref() {
        Some(req) => md.group(req).ok_or_else(|| Error::InvalidArgument(format!("hyperspectral(aviris): group '{req}' not found")))?,
        None => md.group("reflectance").unwrap_or(&md.root),
    };
    let array = if let Some(var) = options.variable.as_deref() {
        group
            .arrays
            .iter()
            .find(|a| a.info.name.eq_ignore_ascii_case(var))
            .or_else(|| md.root.arrays.iter().find(|a| a.info.name.eq_ignore_ascii_case(var)))
            .cloned()
            .ok_or_else(|| Error::InvalidArgument(format!("hyperspectral(aviris): variable '{var}' not found")))?
    } else {
        group
            .arrays
            .iter()
            .find(|a| {
                a.shape().len() == 3 && matches!(a.info.name.to_ascii_lowercase().as_str(), "reflectance" | "rfl" | "surface_reflectance")
            })
            .or_else(|| group.arrays.iter().find(|a| a.shape().len() == 3))
            .or_else(|| md.root.arrays.iter().find(|a| a.shape().len() == 3))
            .cloned()
            .ok_or_else(|| Error::InvalidData("hyperspectral(aviris): could not find a 3-D reflectance variable".into()))?
    };

    let shape = array.shape();
    if shape.len() != 3 {
        return Err(Error::InvalidData(format!("hyperspectral(aviris): expected 3-D array, got shape {shape:?}")));
    }

    let dim_names: Vec<String> = array.info.dimensions.iter().map(|d| d.name.to_ascii_lowercase()).collect();
    let row_axis =
        dim_names.iter().position(|n| matches!(n.as_str(), "northing" | "y" | "projection_y_coordinate" | "lat" | "latitude")).unwrap_or(0);
    let col_axis =
        dim_names.iter().position(|n| matches!(n.as_str(), "easting" | "x" | "projection_x_coordinate" | "lon" | "longitude")).unwrap_or(1);
    let band_axis = dim_names
        .iter()
        .position(|n| matches!(n.as_str(), "wavelength" | "wavelengths" | "band" | "bands"))
        .unwrap_or_else(|| (0..3).find(|&ax| ax != row_axis && ax != col_axis).unwrap_or(2));

    let rows = shape[row_axis];
    let cols = shape[col_axis];
    let n_bands = shape[band_axis];

    let mut wavelength_source = "file";
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(aviris): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wavelength_source = "options";
        wl.clone()
    } else {
        let wl_arr = find_coord(&md, group, &["wavelength", "wavelengths"]);
        match wl_arr {
            Some(a) => {
                let vals = read_array_f64(&a)?;
                if vals.len() != n_bands {
                    return Err(Error::InvalidData(format!(
                        "hyperspectral(aviris): wavelengths has {} entries for a {n_bands}-band cube",
                        vals.len()
                    )));
                }
                ensure_nm(&vals, attr_str(&a.info.attributes, &["units"])).into_iter().map(round2).collect()
            }
            None => {
                wavelength_source = "none";
                Vec::new()
            }
        }
    };

    let fwhm_nm = super::validate_fwhm("aviris", options.fwhm.as_deref(), n_bands)?.or_else(|| {
        find_coord(&md, group, &["fwhm", "FWHM"]).and_then(|a| {
            read_array_f64(&a).ok().filter(|v| v.len() == n_bands).map(|v| ensure_fwhm_nm(&v, attr_str(&a.info.attributes, &["units"])))
        })
    });

    // Resolve CRS from grid_mapping variable or root/group attributes.
    let crs = resolve_aviris_crs(&md, group, &array);
    let georef = match (
        find_coord(&md, group, &["easting", "x", "projection_x_coordinate", "lon", "longitude"]),
        find_coord(&md, group, &["northing", "y", "projection_y_coordinate", "lat", "latitude"]),
    ) {
        (Some(xa), Some(ya)) if cols > 0 && rows > 0 && xa.shape() == [cols] && ya.shape() == [rows] => {
            let xs = read_array_f64(&xa)?;
            let ys = read_array_f64(&ya)?;
            if !xs.is_empty() && !ys.is_empty() {
                let dx = if xs.len() >= 2 { (xs[xs.len() - 1] - xs[0]) / ((xs.len() - 1) as f64) } else { 1.0 };
                let dy = if ys.len() >= 2 { (ys[ys.len() - 1] - ys[0]) / ((ys.len() - 1) as f64) } else { -1.0 };
                let gt = [xs[0] - 0.5 * dx, dx, 0.0, ys[0] - 0.5 * dy, 0.0, dy];
                Georeferencing::Grid { crs, geo_transform: gt }
            } else {
                Georeferencing::None
            }
        }
        _ => Georeferencing::None,
    };

    let scale = attr_f64(&array.info.attributes, &["scale_factor"]).unwrap_or(1.0);
    let offset = attr_f64(&array.info.attributes, &["add_offset"]).unwrap_or(0.0);
    let fill_value = attr_f64(&array.info.attributes, &["_FillValue", "missing_value"]).or(Some(-9999.0));
    let mut attrs = match md.root.attributes.clone() {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    attrs.insert("wavelength_source".into(), serde_json::Value::String(wavelength_source.into()));

    Ok(SpectralCube {
        sensor: Sensor::Aviris,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef,
        orthorectified: true,
        nodata: fill_value,
        attributes: serde_json::Value::Object(attrs),
        source: CubeSource::Multidim {
            array,
            band_axis: Some(band_axis),
            row_axis,
            col_axis,
            scale,
            offset,
            fill_value,
            valid_raw_range: None,
            glt: None,
            elev: None,
            window: None,
        },
    })
}

fn find_coord(md: &multidim::Dataset, group: &multidim::Group, names: &[&str]) -> Option<multidim::Array> {
    for &n in names {
        if let Some(a) = group.arrays.iter().find(|a| a.info.name.eq_ignore_ascii_case(n)) {
            return Some(a.clone());
        }
        if let Some(a) = md.root.arrays.iter().find(|a| a.info.name.eq_ignore_ascii_case(n)) {
            return Some(a.clone());
        }
    }
    None
}

fn resolve_aviris_crs(md: &multidim::Dataset, group: &multidim::Group, array: &multidim::Array) -> CrsInfo {
    let mut gm_names: Vec<String> = Vec::new();
    if let Some(gm) = attr_str(&array.info.attributes, &["grid_mapping"]) {
        gm_names.push(gm.to_string());
    }
    gm_names.extend(["transverse_mercator".into(), "crs".into(), "spatial_ref".into()]);
    for name in &gm_names {
        let found = group.arrays.iter().find(|a| a.info.name == *name).or_else(|| md.root.arrays.iter().find(|a| a.info.name == *name));
        if let Some(var) = found
            && let Some(text) = attr_str(&var.info.attributes, &["spatial_ref", "crs_wkt"])
            && !text.trim().is_empty()
        {
            return crs_from_text(text);
        }
    }
    if let Some(text) = attr_str(&md.root.attributes, &["crs", "spatial_ref", "crs_wkt"]) {
        return crs_from_text(text);
    }
    CrsInfo::default()
}
