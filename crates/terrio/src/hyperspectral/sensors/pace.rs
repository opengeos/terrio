// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// PACE OCI NetCDF-4 layout handling adapted from opengeos/HyperCoast (pace.py).

//! NASA PACE OCI (L2 AOP / BGC) NetCDF-4 hyperspectral reader.

use super::{attr_f64, attr_str, read_array_f64};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, Sensor, SpectralCube};
use crate::multidim;
use crate::raster::CrsInfo;
use crate::{Error, Result};
use std::sync::Arc;

/// Opens a NASA PACE OCI L2 NetCDF-4 file lazily.
pub(crate) fn open_multidim(md: multidim::Dataset, options: &OpenOptions) -> Result<SpectralCube> {
    let geo_group =
        md.group("/geophysical_data").ok_or_else(|| Error::InvalidData("hyperspectral(pace): missing /geophysical_data group".into()))?;
    let primary = if let Some(var) = options.variable.as_deref() {
        md.array(&format!("/geophysical_data/{}", var.trim_start_matches('/'))).or_else(|_| md.array(var))?
    } else {
        ["Rrs", "rhos", "chlor_a", "aot_865"]
            .iter()
            .find_map(|name| md.array(&format!("/geophysical_data/{name}")).ok())
            .or_else(|| geo_group.arrays.iter().find(|a| a.shape().len() == 3).cloned())
            .or_else(|| geo_group.arrays.iter().find(|a| a.shape().len() == 2).cloned())
            .ok_or_else(|| Error::InvalidData("hyperspectral(pace): no 2-D or 3-D variable in /geophysical_data".into()))?
    };

    let shape = primary.shape();
    let (rows, cols, n_bands, row_axis, col_axis, band_axis, array, is_2d) = match shape.as_slice() {
        [r, c, b] => (*r, *c, *b, 0usize, 1usize, Some(2usize), primary, false),
        [r, c] => (*r, *c, 1usize, 0usize, 1usize, None, primary, true),
        other => {
            return Err(Error::InvalidData(format!(
                "hyperspectral(pace): expected 2-D or 3-D array for '{}', got shape {other:?}",
                primary.info.path
            )));
        }
    };

    let mut wavelength_source = "file";
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(pace): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wavelength_source = "options";
        wl.clone()
    } else if is_2d {
        wavelength_source = "none";
        Vec::new()
    } else if let Ok(w_arr) = md.array("/sensor_band_parameters/wavelength_3d").or_else(|_| md.array("/sensor_band_parameters/wavelength"))
    {
        let vals = read_array_f64(&w_arr)?;
        if vals.len() != n_bands {
            return Err(Error::InvalidData(format!(
                "hyperspectral(pace): wavelengths has {} entries for a {n_bands}-band cube",
                vals.len()
            )));
        }
        crate::hyperspectral::tables::ensure_nm(&vals, attr_str(&w_arr.info.attributes, &["units"]))
    } else {
        wavelength_source = "none";
        Vec::new()
    };

    let fwhm_nm = super::validate_fwhm("pace", options.fwhm.as_deref(), n_bands)?;

    let georef = read_pace_swath(&md, rows, cols)?;
    let scale = attr_f64(&array.info.attributes, &["scale_factor"]).unwrap_or(1.0);
    let offset = attr_f64(&array.info.attributes, &["add_offset"]).unwrap_or(0.0);
    let fill_value = attr_f64(&array.info.attributes, &["_FillValue", "missing_value"]);
    let mut attrs = match md.root.attributes.clone() {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    attrs.insert("wavelength_source".into(), serde_json::Value::String(wavelength_source.into()));

    Ok(SpectralCube {
        sensor: Sensor::Pace,
        variable: array.info.name.clone(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef,
        orthorectified: false,
        nodata: fill_value,
        attributes: serde_json::Value::Object(attrs),
        source: CubeSource::Multidim {
            array,
            band_axis,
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

fn read_pace_swath(md: &multidim::Dataset, rows: usize, cols: usize) -> Result<Georeferencing> {
    let (Ok(lat_a), Ok(lon_a)) = (md.array("/navigation_data/latitude"), md.array("/navigation_data/longitude")) else {
        return Ok(Georeferencing::None);
    };
    if lat_a.shape() != [rows, cols] || lon_a.shape() != [rows, cols] {
        return Ok(Georeferencing::None);
    }
    Ok(Georeferencing::Swath {
        crs: CrsInfo::from_epsg(4326),
        latitude: Arc::new(read_array_f64(&lat_a)?),
        longitude: Arc::new(read_array_f64(&lon_a)?),
    })
}
