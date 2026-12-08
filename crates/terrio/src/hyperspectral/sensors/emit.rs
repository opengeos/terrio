// SPDX-FileCopyrightText: Copyright (c) 2024 Erik Bolch <ebolch@contractor.usgs.gov>
// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: Apache-2.0 AND MIT
//
// EMIT NetCDF-4 reading and GLT orthorectification adapted from nasa/EMIT-Data-Resources
// (Apache-2.0) and opengeos/HyperCoast (emit.py, MIT).

//! NASA EMIT L1B/L2A/L2B NetCDF-4 hyperspectral reader.

use super::{attr_f64, attr_f64_vec, attr_str, crs_from_text, read_array_f64};
use crate::hyperspectral::glt::Glt;
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, Sensor, SpectralCube, buffer_to_i32};
use crate::multidim;
use crate::raster::CrsInfo;
use crate::{Error, Result};
use serde_json::Value;
use std::sync::Arc;

/// Opens a NASA EMIT NetCDF-4 dataset lazily, optionally applying GLT orthorectification.
pub(crate) fn open_multidim(md: multidim::Dataset, source_name: &str, options: &OpenOptions) -> Result<SpectralCube> {
    // Pick the primary 3-D variable in the root group (typically `reflectance` or `radiance`).
    let primary = select_primary_array(&md, options.variable.as_deref())?;
    let shape = primary.shape();
    if shape.len() != 3 {
        return Err(Error::InvalidData(format!("hyperspectral(emit): expected 3-D cube for '{}', got shape {shape:?}", primary.info.path)));
    }
    // EMIT stores cubes as (downtrack, crosstrack, bands).
    let (row_axis, col_axis, band_axis) = detect_axes(&primary);
    let src_rows = shape[row_axis];
    let src_cols = shape[col_axis];
    let n_bands = shape[band_axis];

    // Read wavelengths, FWHM, and good_wavelengths from /sensor_band_parameters.
    let mut wavelength_source = "file";
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(emit): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wavelength_source = "options";
        wl.clone()
    } else if let Ok(w_arr) = md.array("/sensor_band_parameters/wavelengths") {
        let vals = read_array_f64(&w_arr)?;
        if vals.len() != n_bands {
            return Err(Error::InvalidData(format!(
                "hyperspectral(emit): wavelengths has {} entries for a {n_bands}-band cube",
                vals.len()
            )));
        }
        crate::hyperspectral::tables::ensure_nm(&vals, attr_str(&w_arr.info.attributes, &["units"]))
    } else {
        wavelength_source = "none";
        Vec::new()
    };

    let fwhm_nm = if let Some(ref f) = options.fwhm {
        if f.len() != n_bands {
            return Err(Error::InvalidArgument(format!("hyperspectral(emit): supplied {} FWHM values for a {n_bands}-band cube", f.len())));
        }
        Some(f.clone())
    } else if let Ok(f_arr) = md.array("/sensor_band_parameters/fwhm") {
        let vals = read_array_f64(&f_arr)?;
        (vals.len() == n_bands).then(|| crate::hyperspectral::tables::ensure_fwhm_nm(&vals, attr_str(&f_arr.info.attributes, &["units"])))
    } else {
        None
    };

    let good_wavelengths = md
        .array("/sensor_band_parameters/good_wavelengths")
        .ok()
        .and_then(|a| read_array_f64(&a).ok())
        .filter(|v| v.len() == n_bands)
        .map(|v| v.into_iter().map(|x| x != 0.0).collect::<Vec<bool>>());

    let fill_value = attr_f64(&primary.info.attributes, &["_FillValue", "missing_value"]).or(Some(-9999.0));
    let scale = attr_f64(&primary.info.attributes, &["scale_factor"]).unwrap_or(1.0);
    let offset = attr_f64(&primary.info.attributes, &["add_offset"]).unwrap_or(0.0);
    let elev = md.array("/location/elev").ok();

    let explicit_crs = attr_str(&md.root.attributes, &["spatial_ref", "crs_wkt"]).map(crs_from_text);

    let (rows, cols, georef, glt, orthorectified) = if options.ortho {
        let glt_x_arr = md.array("/location/glt_x")?;
        let glt_y_arr = md.array("/location/glt_y")?;
        let gshape = glt_x_arr.shape();
        if gshape.len() != 2 || glt_y_arr.shape() != gshape {
            return Err(Error::InvalidData("hyperspectral(emit): glt_x and glt_y must be matching 2-D arrays".into()));
        }
        let gt_vec = attr_f64_vec(&md.root.attributes, &["geotransform"]).ok_or_else(|| {
            Error::InvalidData("hyperspectral(emit): missing 6-element 'geotransform' root attribute for orthorectification".into())
        })?;
        if gt_vec.len() < 6 {
            return Err(Error::InvalidData("hyperspectral(emit): 'geotransform' attribute has fewer than 6 elements".into()));
        }
        let gt = [gt_vec[0], gt_vec[1], gt_vec[2], gt_vec[3], gt_vec[4], gt_vec[5]];
        let crs = match explicit_crs {
            Some(c) => c,
            None => {
                // Standard EMIT L2A granules are in geographic degrees (EPSG:4326); check
                // geotransform magnitude before defaulting so projected meters are not mislabeled.
                let looks_geographic = gt[0].abs() <= 360.0 && gt[3].abs() <= 90.0 && gt[1].abs() <= 10.0 && gt[5].abs() <= 10.0;
                if looks_geographic {
                    CrsInfo::from_epsg(4326)
                } else {
                    crate::warnings::warn(
                        "hyperspectral(emit): missing spatial_ref/crs_wkt on projected geotransform; leaving CRS unset".to_string(),
                    );
                    CrsInfo::default()
                }
            }
        };
        let glt_x = buffer_to_i32(&glt_x_arr.read()?)?;
        let glt_y = buffer_to_i32(&glt_y_arr.read()?)?;
        let glt = Arc::new(Glt::new(gshape[0], gshape[1], glt_x, glt_y, gt, crs.clone())?);
        (gshape[0], gshape[1], Georeferencing::Grid { crs, geo_transform: gt }, Some(glt), true)
    } else {
        let crs = explicit_crs.unwrap_or_else(|| CrsInfo::from_epsg(4326));
        let georef = match (md.array("/location/lat"), md.array("/location/lon")) {
            (Ok(lat_a), Ok(lon_a)) if lat_a.shape() == [src_rows, src_cols] && lon_a.shape() == [src_rows, src_cols] => {
                Georeferencing::Swath { crs, latitude: Arc::new(read_array_f64(&lat_a)?), longitude: Arc::new(read_array_f64(&lon_a)?) }
            }
            _ => Georeferencing::None,
        };
        (src_rows, src_cols, georef, None, false)
    };

    let mut attrs = match md.root.attributes.clone() {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let clean_source = source_name.split(['?', '#']).next().unwrap_or(source_name);
    let granule_id = clean_source.rsplit(['/', '\\']).next().unwrap_or(clean_source).split('.').next().unwrap_or(clean_source);
    attrs.insert("granule_id".into(), Value::String(granule_id.to_string()));
    attrs.insert("Orthorectified".into(), Value::String(if orthorectified { "True" } else { "False" }.into()));
    attrs.insert("wavelength_source".into(), Value::String(wavelength_source.into()));

    Ok(SpectralCube {
        sensor: Sensor::Emit,
        variable: primary.info.name.clone(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths,
        band_indices: (0..n_bands).collect(),
        georef,
        orthorectified,
        nodata: fill_value,
        attributes: Value::Object(attrs),
        source: CubeSource::Multidim {
            array: primary,
            band_axis: Some(band_axis),
            row_axis,
            col_axis,
            scale,
            offset,
            fill_value,
            valid_raw_range: None,
            glt,
            elev,
            window: None,
        },
    })
}

fn select_primary_array(md: &multidim::Dataset, requested: Option<&str>) -> Result<multidim::Array> {
    if let Some(var) = requested {
        return md.array(var);
    }
    for candidate in ["reflectance", "radiance", "mask", "obs", "reflectance_uncertainty"] {
        if let Ok(a) = md.array(candidate)
            && a.shape().len() == 3
        {
            return Ok(a);
        }
    }
    md.root
        .arrays
        .iter()
        .find(|a| a.shape().len() == 3 && a.info.name != "flat_field_update")
        .cloned()
        .ok_or_else(|| Error::InvalidData("hyperspectral(emit): no 3-D spectral variable found in root group".into()))
}

fn detect_axes(arr: &multidim::Array) -> (usize, usize, usize) {
    let names: Vec<String> = arr.info.dimensions.iter().map(|d| d.name.to_ascii_lowercase()).collect();
    let row = names.iter().position(|n| n == "downtrack" || n == "latitude" || n == "y").unwrap_or(0);
    let col = names.iter().position(|n| n == "crosstrack" || n == "longitude" || n == "x").unwrap_or(1);
    let band = names.iter().position(|n| n.contains("band") || n.contains("wavelength")).unwrap_or(2);
    if row != col && row != band && col != band { (row, col, band) } else { (0, 1, 2) }
}
