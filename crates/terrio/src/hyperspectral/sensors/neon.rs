// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// NEON AOP HDF5 structure and scaling adapted from opengeos/HyperCoast (neon.py).

//! NEON Airborne Observation Platform (AOP) HDF5 hyperspectral reader.

use super::{attr_f64, read_array_f64};
use crate::hyperspectral::tables::round2;
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, Sensor, SpectralCube};
use crate::multidim;
use crate::raster::CrsInfo;
use crate::{Error, Result};

/// Opens a NEON AOP HDF5 reflectance file lazily.
pub(crate) fn open_multidim(md: multidim::Dataset, options: &OpenOptions) -> Result<SpectralCube> {
    let site = md
        .root
        .groups
        .iter()
        .find(|g| g.groups.iter().any(|c| c.name == "Reflectance"))
        .or_else(|| md.root.groups.first())
        .ok_or_else(|| Error::InvalidData("hyperspectral(neon): no root site group found in HDF5 file".into()))?;
    let site_code = &site.name;
    let refl_path = format!("/{site_code}/Reflectance/Reflectance_Data");
    let array = md.array(&refl_path)?;
    let shape = array.shape();
    if shape.len() != 3 {
        return Err(Error::InvalidData(format!("hyperspectral(neon): expected 3-D Reflectance_Data, got shape {shape:?}")));
    }
    let (rows, cols, n_bands) = (shape[0], shape[1], shape[2]);

    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(neon): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wl.clone()
    } else {
        let wl_arr = md.array(&format!("/{site_code}/Reflectance/Metadata/Spectral_Data/Wavelength"))?;
        let vals: Vec<f64> = read_array_f64(&wl_arr)?.into_iter().map(round2).collect();
        if vals.len() != n_bands {
            return Err(Error::InvalidData(format!(
                "hyperspectral(neon): Wavelength dataset has {} entries for a {n_bands}-band cube",
                vals.len()
            )));
        }
        vals
    };

    let fwhm_nm = if let Some(ref f) = options.fwhm {
        if f.len() != n_bands {
            return Err(Error::InvalidArgument(format!("hyperspectral(neon): supplied {} FWHM values for a {n_bands}-band cube", f.len())));
        }
        Some(f.clone())
    } else {
        md.array(&format!("/{site_code}/Reflectance/Metadata/Spectral_Data/FWHM"))
            .ok()
            .and_then(|a| read_array_f64(&a).ok())
            .filter(|v| v.len() == n_bands)
    };

    let epsg_path = format!("/{site_code}/Reflectance/Metadata/Coordinate_System/EPSG Code");
    let wkt_path = format!("/{site_code}/Reflectance/Metadata/Coordinate_System/Coordinate_System_String");
    let crs = md
        .read_string(&epsg_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(CrsInfo::from_epsg)
        .or_else(|| md.read_string(&wkt_path).ok().filter(|s| !s.trim().is_empty()).map(|w| super::crs_from_text(&w)))
        .unwrap_or_default();

    let map_info_path = format!("/{site_code}/Reflectance/Metadata/Coordinate_System/Map_Info");
    let map_info = md.read_string(&map_info_path)?;
    let parts: Vec<&str> = map_info.split(',').map(str::trim).collect();
    if parts.len() < 7 {
        return Err(Error::InvalidData(format!("hyperspectral(neon): malformed Map_Info '{map_info}'")));
    }
    let ref_x: f64 =
        parts[1].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid refX in Map_Info '{map_info}'")))?;
    let ref_y: f64 =
        parts[2].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid refY in Map_Info '{map_info}'")))?;
    let x_tie: f64 =
        parts[3].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid xMin in Map_Info '{map_info}'")))?;
    let y_tie: f64 =
        parts[4].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid yMax in Map_Info '{map_info}'")))?;
    let res_x: f64 =
        parts[5].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid xRes in Map_Info '{map_info}'")))?;
    let res_y: f64 =
        parts[6].parse().map_err(|_| Error::InvalidData(format!("hyperspectral(neon): invalid yRes in Map_Info '{map_info}'")))?;
    let x_min = x_tie - (ref_x - 1.0) * res_x;
    let y_max = y_tie + (ref_y - 1.0) * res_y;
    let geo_transform = [x_min, res_x, 0.0, y_max, 0.0, -res_y];

    let scale_factor = attr_f64(&array.info.attributes, &["Scale_Factor", "scale_factor"]).unwrap_or(10_000.0);
    if !scale_factor.is_finite() || scale_factor == 0.0 {
        return Err(Error::InvalidData(format!("hyperspectral(neon): invalid Scale_Factor {scale_factor}")));
    }
    let ignore_val = attr_f64(&array.info.attributes, &["Data_Ignore_Value", "_FillValue"]).or(Some(-9999.0));

    let attrs = serde_json::json!({
        "site_code": site_code,
        "scale_factor": scale_factor,
        "no_data_value": ignore_val,
        "crs": crate::hyperspectral::crs_label(&crs),
        "map_info": map_info,
    });

    Ok(SpectralCube {
        sensor: Sensor::Neon,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef: Georeferencing::Grid { crs, geo_transform },
        orthorectified: false,
        nodata: ignore_val,
        attributes: attrs,
        source: CubeSource::Multidim {
            array,
            band_axis: Some(2),
            row_axis: 0,
            col_axis: 1,
            scale: 1.0 / scale_factor,
            offset: 0.0,
            fill_value: ignore_val,
            valid_raw_range: Some((0.0, scale_factor)),
            glt: None,
            elev: None,
            window: None,
        },
    })
}
