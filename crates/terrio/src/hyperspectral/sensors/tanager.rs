// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Planet Tanager HDF5 layout discovery, product classification and STAC eo:bands
// extraction adapted from opengeos/HyperCoast (tanager.py).

//! Planet Tanager HDF5 hyperspectral reader (`basic_radiance`, `ortho_radiance`, `basic_sr`, `ortho_sr`).

use super::{attr_f64, attr_f64_vec, attr_str, read_array_f64};
use crate::hyperspectral::tables::{ensure_fwhm_nm, ensure_nm};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, Sensor, SpectralCube};
use crate::raster::CrsInfo;
use crate::{DataType, Error, Result, multidim};
use serde_json::Value;
use std::sync::Arc;

fn product_var_name(product: &str) -> Option<&'static str> {
    match product {
        "basic_radiance" | "ortho_radiance" => Some("toa_radiance"),
        "basic_sr" | "ortho_sr" => Some("surface_reflectance"),
        _ => None,
    }
}

fn product_stac_asset(product: &str) -> &'static str {
    match product {
        "ortho_radiance" => "ortho_radiance_hdf5",
        "basic_sr" => "basic_sr_hdf5",
        "ortho_sr" => "ortho_sr_hdf5",
        _ => "basic_radiance_hdf5",
    }
}

fn cube_name_to_product(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("ortho") && (lower.contains("reflect") || lower.ends_with("_sr")) {
        Some("ortho_sr")
    } else if lower.contains("ortho") && lower.contains("radiance") {
        Some("ortho_radiance")
    } else if lower.contains("reflect") || lower.ends_with("_sr") {
        Some("basic_sr")
    } else if lower.contains("radiance") {
        Some("basic_radiance")
    } else {
        None
    }
}

/// Opens a Planet Tanager HDF5 scene lazily.
pub(crate) fn open_multidim(md: multidim::Dataset, source_path: Option<&str>, options: &OpenOptions) -> Result<SpectralCube> {
    const HDFEOS_ROOTS: &[&str] = &["/HDFEOS/SWATHS/HYP", "/HDFEOS/GRIDS/HYP"];
    let mut found: Option<(multidim::Array, Option<&'static str>)> = None;

    if let Some(ref forced) = options.product {
        if product_var_name(forced).is_none() {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(tanager): unknown product '{forced}' (expected basic_radiance, ortho_radiance, basic_sr, or ortho_sr)"
            )));
        }
        let candidates: &[&str] = match forced.as_str() {
            "basic_radiance" => &["toa_radiance"],
            "ortho_radiance" => &["toa_radiance", "ortho_radiance"],
            "basic_sr" => &["surface_reflectance"],
            "ortho_sr" => &["surface_reflectance", "ortho_surface_reflectance"],
            _ => &[],
        };
        'outer: for &root in HDFEOS_ROOTS {
            for &cand in candidates {
                let p = format!("{root}/Data Fields/{cand}");
                if let Ok(a) = md.array(&p) {
                    found = Some((a, Some(root)));
                    break 'outer;
                }
            }
        }
        if found.is_none() {
            return Err(Error::InvalidData(format!("hyperspectral(tanager): forced product '{forced}' data cube not found in HDF5 file")));
        }
    }

    if found.is_none() {
        'auto: for &root in HDFEOS_ROOTS {
            for cand in ["toa_radiance", "surface_reflectance", "ortho_radiance", "ortho_surface_reflectance"] {
                let p = format!("{root}/Data Fields/{cand}");
                if let Ok(a) = md.array(&p) {
                    found = Some((a, Some(root)));
                    break 'auto;
                }
            }
        }
    }

    if found.is_none() {
        // Generic sweep: largest 3-D floating-point array with 100..=600 bands (or any 3-D cube if smaller in synthetic fixtures).
        let all = md.root.arrays_recursive();
        let best = all
            .iter()
            .filter(|a| a.shape().len() == 3 && matches!(a.info.data_type, DataType::F32 | DataType::F64))
            .filter(|a| a.shape().iter().copied().min().is_some_and(|b| (100..=600).contains(&b)))
            .max_by_key(|a| a.shape().iter().product::<usize>())
            .or_else(|| all.iter().filter(|a| a.shape().len() == 3).max_by_key(|a| a.shape().iter().product::<usize>()));
        if let Some(a) = best {
            let root = HDFEOS_ROOTS.iter().copied().find(|r| a.info.path.starts_with(r));
            found = Some(((*a).clone(), root));
        }
    }

    let (array, hdfeos_root) = found.ok_or_else(|| Error::InvalidData("hyperspectral(tanager): no 3-D spectral cube found".into()))?;
    let shape = array.shape();
    if shape.len() != 3 {
        return Err(Error::InvalidData(format!("hyperspectral(tanager): expected 3-D cube, got shape {shape:?}")));
    }

    let mut product = options.product.as_deref().or_else(|| cube_name_to_product(&array.info.name)).unwrap_or("basic_radiance");
    if options.product.is_none() && hdfeos_root.is_some_and(|r| r.contains("/GRIDS/")) {
        product = match product {
            "basic_radiance" => "ortho_radiance",
            "basic_sr" => "ortho_sr",
            other => other,
        };
    }
    let data_var_name = product_var_name(product).unwrap_or("toa_radiance");

    // HDFEOS SWATHS/GRIDS store cubes in (band, y, x) order; generic cubes inspect dimension
    // names first and fall back to the smallest axis with a warning when unnamed.
    let (band_axis, row_axis, col_axis) = if hdfeos_root.is_some() {
        (0, 1, 2)
    } else {
        let dim_names: Vec<String> = array.info.dimensions.iter().map(|d| d.name.to_ascii_lowercase()).collect();
        let named_band = dim_names.iter().position(|n| n.contains("wavelength") || n.contains("band"));
        let named_row = dim_names.iter().position(|n| matches!(n.as_str(), "y" | "row" | "rows" | "lat" | "latitude" | "northing"));
        let named_col = dim_names.iter().position(|n| matches!(n.as_str(), "x" | "col" | "cols" | "lon" | "longitude" | "easting"));
        if let Some(b) = named_band {
            let r = named_row.filter(|&i| i != b).unwrap_or_else(|| (0..3).find(|&i| i != b).unwrap_or(1));
            let c = named_col.filter(|&i| i != b && i != r).unwrap_or_else(|| (0..3).find(|&i| i != b && i != r).unwrap_or(2));
            (b, r, c)
        } else {
            let min_ax = shape.iter().enumerate().min_by_key(|&(_, s)| *s).map_or(0, |(i, _)| i);
            crate::warnings::warn(format!(
                "hyperspectral(tanager): non-HDFEOS cube '{}' has unnamed dimensions {shape:?}; assuming band axis {min_ax}",
                array.info.path
            ));
            match min_ax {
                0 => (0, 1, 2),
                1 => (1, 0, 2),
                _ => (2, 0, 1),
            }
        }
    };
    let n_bands = shape[band_axis];
    let rows = shape[row_axis];
    let cols = shape[col_axis];

    // Geolocation arrays.
    let georef = resolve_tanager_georef(&md, hdfeos_root, rows, cols)?;

    // Wavelengths & FWHM precedence: options -> HDF5 dataset/attrs -> STAC eo:bands -> fallback indices.
    let (mut wl_nm, mut fwhm_nm) = read_wavelengths_from_hdf5(&md, &array, hdfeos_root, n_bands);

    let mut wavelength_source = if wl_nm.is_some() { "hdf5" } else { "none" };
    if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(tanager): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wl_nm = Some(wl.clone());
        wavelength_source = "options";
    }
    if let Some(ref f) = options.fwhm {
        if f.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(tanager): supplied {} FWHM values for a {n_bands}-band cube",
                f.len()
            )));
        }
        fwhm_nm = Some(f.clone());
    }

    if wl_nm.is_none() {
        let asset_key = product_stac_asset(product);
        if let Some(ref raw_json) = options.stac_item_json {
            let item: Value = serde_json::from_str(raw_json)
                .map_err(|e| Error::InvalidArgument(format!("hyperspectral(tanager): invalid STAC JSON: {e}")))?;
            let (stac_wl, stac_fwhm) = parse_stac_eo_bands(&item, asset_key, n_bands)?;
            wl_nm = Some(stac_wl);
            wavelength_source = "stac";
            if fwhm_nm.is_none() {
                fwhm_nm = stac_fwhm;
            }
        } else if let Some(ref url) = options.stac_url {
            let (stac_wl, stac_fwhm) = fetch_stac_eo_bands(url, asset_key, n_bands)?;
            wl_nm = Some(stac_wl);
            wavelength_source = "stac";
            if fwhm_nm.is_none() {
                fwhm_nm = stac_fwhm;
            }
        } else if let Some(path) = source_path
            && let Some((stac_wl, stac_fwhm)) = find_sibling_stac_eo_bands(path, asset_key, n_bands)
        {
            wl_nm = Some(stac_wl);
            wavelength_source = "stac";
            if fwhm_nm.is_none() {
                fwhm_nm = stac_fwhm;
            }
        }
    }

    let wavelengths_nm = wl_nm.unwrap_or_default();
    let scale = attr_f64(&array.info.attributes, &["scale_factor"]).unwrap_or(1.0);
    let offset = attr_f64(&array.info.attributes, &["add_offset"]).unwrap_or(0.0);
    let fill_value = attr_f64(&array.info.attributes, &["_FillValue", "FillValue", "missing_value"]).or(Some(-9999.0));

    let attrs = serde_json::json!({
        "product": product,
        "data_path": array.info.path,
        "scale_factor": scale,
        "add_offset": offset,
        "wavelength_source": wavelength_source,
    });

    Ok(SpectralCube {
        sensor: Sensor::Tanager,
        variable: data_var_name.into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef,
        orthorectified: product.starts_with("ortho"),
        nodata: fill_value,
        attributes: attrs,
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

fn resolve_tanager_georef(md: &multidim::Dataset, hdfeos_root: Option<&str>, rows: usize, cols: usize) -> Result<Georeferencing> {
    let mut lat_arr = hdfeos_root.and_then(|r| md.array(&format!("{r}/Geolocation Fields/Latitude")).ok());
    let mut lon_arr = hdfeos_root.and_then(|r| md.array(&format!("{r}/Geolocation Fields/Longitude")).ok());
    if lat_arr.is_none() || lon_arr.is_none() {
        for a in md.root.arrays_recursive() {
            if a.shape() != [rows, cols] {
                continue;
            }
            let leaf = a.info.name.to_ascii_lowercase();
            if lat_arr.is_none() && matches!(leaf.as_str(), "latitude" | "lat") {
                lat_arr = Some(a.clone());
            } else if lon_arr.is_none() && matches!(leaf.as_str(), "longitude" | "lon") {
                lon_arr = Some(a.clone());
            }
        }
    }
    if let (Some(la), Some(lo)) = (lat_arr, lon_arr)
        && la.shape() == [rows, cols]
        && lo.shape() == [rows, cols]
    {
        return Ok(Georeferencing::Swath {
            crs: CrsInfo::from_epsg(4326),
            latitude: Arc::new(read_array_f64(&la)?),
            longitude: Arc::new(read_array_f64(&lo)?),
        });
    }
    Ok(Georeferencing::None)
}

fn read_wavelengths_from_hdf5(
    md: &multidim::Dataset,
    cube: &multidim::Array,
    hdfeos_root: Option<&str>,
    n_bands: usize,
) -> (Option<Vec<f64>>, Option<Vec<f64>>) {
    let mut wl_candidates: Vec<String> = Vec::new();
    let mut fwhm_candidates: Vec<String> = Vec::new();
    if let Some(root) = hdfeos_root {
        for name in ["Wavelength", "Wavelengths", "wavelength", "wavelengths"] {
            wl_candidates.push(format!("{root}/Data Fields/{name}"));
            wl_candidates.push(format!("{root}/{name}"));
        }
        for name in ["FWHM", "fwhm"] {
            fwhm_candidates.push(format!("{root}/Data Fields/{name}"));
            fwhm_candidates.push(format!("{root}/{name}"));
        }
    }
    wl_candidates.extend(["/Wavelengths".into(), "/Wavelength".into(), "/wavelengths".into(), "/wavelength".into()]);
    fwhm_candidates.extend(["/FWHM".into(), "/fwhm".into()]);

    let mut wl_nm = None;
    for p in &wl_candidates {
        if let Ok(a) = md.array(p)
            && let Ok(vals) = read_array_f64(&a)
            && vals.len() == n_bands
        {
            wl_nm = Some(ensure_nm(&vals, attr_str(&a.info.attributes, &["units", "Units"])));
            break;
        }
    }
    if wl_nm.is_none()
        && let Some(vals) = attr_f64_vec(&cube.info.attributes, &["wavelengths", "center_wavelengths", "band_center_wavelengths"])
        && vals.len() == n_bands
    {
        wl_nm = Some(ensure_nm(&vals, attr_str(&cube.info.attributes, &["wavelength_units", "units"])));
    }

    let mut fwhm_nm = None;
    for p in &fwhm_candidates {
        if let Ok(a) = md.array(p)
            && let Ok(vals) = read_array_f64(&a)
            && vals.len() == n_bands
        {
            fwhm_nm = Some(ensure_fwhm_nm(&vals, attr_str(&a.info.attributes, &["units", "Units"])));
            break;
        }
    }
    if fwhm_nm.is_none()
        && let Some(vals) = attr_f64_vec(&cube.info.attributes, &["fwhm", "full_width_half_max"])
        && vals.len() == n_bands
    {
        fwhm_nm = Some(ensure_fwhm_nm(&vals, attr_str(&cube.info.attributes, &["fwhm_units", "fwhm_unit", "units"])));
    }
    (wl_nm, fwhm_nm)
}

fn parse_stac_eo_bands(item: &Value, asset_key: &str, expected_bands: usize) -> Result<(Vec<f64>, Option<Vec<f64>>)> {
    let assets = item
        .get("assets")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::InvalidData("hyperspectral(tanager): STAC item has no 'assets' object".into()))?;
    let asset = assets
        .get(asset_key)
        .or_else(|| assets.values().find(|a| a.get("eo:bands").and_then(Value::as_array).is_some()))
        .ok_or_else(|| Error::InvalidData(format!("hyperspectral(tanager): STAC item has no asset '{asset_key}' with eo:bands")))?;
    let bands = asset
        .get("eo:bands")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::InvalidData(format!("hyperspectral(tanager): STAC asset '{asset_key}' has no eo:bands")))?;
    if bands.len() != expected_bands {
        return Err(Error::InvalidData(format!(
            "hyperspectral(tanager): STAC eo:bands has {} bands, cube has {expected_bands}",
            bands.len()
        )));
    }
    let mut raw_wl = Vec::with_capacity(bands.len());
    for (i, b) in bands.iter().enumerate() {
        let Some(w) = b.get("center_wavelength").and_then(Value::as_f64).filter(|w| w.is_finite()) else {
            return Err(Error::InvalidData(format!("hyperspectral(tanager): STAC eo:bands[{i}] is missing a finite center_wavelength")));
        };
        raw_wl.push(w);
    }
    let wl_nm = ensure_nm(&raw_wl, None);
    let raw_fwhm: Vec<f64> = bands.iter().map(|b| b.get("full_width_half_max").and_then(Value::as_f64).unwrap_or(f64::NAN)).collect();
    let fwhm_nm = raw_fwhm.iter().any(|v| v.is_finite()).then(|| ensure_fwhm_nm(&raw_fwhm, None));
    Ok((wl_nm, fwhm_nm))
}

fn find_sibling_stac_eo_bands(source_path: &str, asset_key: &str, expected_bands: usize) -> Option<(Vec<f64>, Option<Vec<f64>>)> {
    if source_path.contains("://") {
        return None;
    }
    let path = std::path::Path::new(source_path);
    let candidate = path.with_extension("json");
    if !candidate.is_file() {
        return None;
    }
    let bytes = match std::fs::read(&candidate) {
        Ok(b) => b,
        Err(e) => {
            crate::warnings::warn(format!("hyperspectral(tanager): could not read sibling STAC '{}': {e}", candidate.display()));
            return None;
        }
    };
    let item: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            crate::warnings::warn(format!("hyperspectral(tanager): invalid JSON in sibling STAC '{}': {e}", candidate.display()));
            return None;
        }
    };
    match parse_stac_eo_bands(&item, asset_key, expected_bands) {
        Ok(v) => Some(v),
        Err(e) => {
            crate::warnings::warn(format!("hyperspectral(tanager): ignoring sibling STAC '{}': {e}", candidate.display()));
            None
        }
    }
}

#[cfg(remote)]
fn fetch_stac_eo_bands(url: &str, asset_key: &str, expected_bands: usize) -> Result<(Vec<f64>, Option<Vec<f64>>)> {
    let loc = crate::vfs::Location::parse(url);
    let remote =
        loc.remote().ok_or_else(|| Error::InvalidArgument(format!("hyperspectral(tanager): '{url}' is not a valid remote URL")))?;
    let bytes = crate::http::get_capped(&remote, crate::http::json_max_size())?;
    let item: Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::InvalidData(format!("hyperspectral(tanager): invalid STAC JSON from '{url}': {e}")))?;
    parse_stac_eo_bands(&item, asset_key, expected_bands)
}

#[cfg(not(remote))]
fn fetch_stac_eo_bands(_url: &str, _asset_key: &str, _expected_bands: usize) -> Result<(Vec<f64>, Option<Vec<f64>>)> {
    Err(Error::disabled("remote"))
}
