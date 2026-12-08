// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Sensor auto-detection and dispatch for hyperspectral readers.

pub(crate) mod aviris;
pub(crate) mod desis;
pub(crate) mod emit;
pub(crate) mod enmap;
pub(crate) mod neon;
pub(crate) mod pace;
pub(crate) mod prisma;
pub(crate) mod tanager;
pub(crate) mod wyvern;

use super::{OpenOptions, Sensor, SpectralCube, buffer_to_f64};
use crate::multidim;
use crate::raster::CrsInfo;
use crate::{Error, Result};
use serde_json::Value;
use std::path::Path;

/// Checks whether a path or URL looks like a NetCDF or HDF5 file by extension.
pub(crate) fn is_hdf_or_netcdf_name(path: &str) -> bool {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let ext = clean.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("nc" | "nc4" | "cdf" | "h5" | "hdf5" | "he5" | "hdf"))
}

/// Checks whether raw bytes begin with an HDF5 or classic NetCDF signature (allowing a userblock).
pub(crate) fn is_hdf_or_netcdf_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(b"CDF") || crate::drivers::hdf5::signature_offset_in(bytes).is_some()
}

/// Detects the sensor from an opened [`multidim::Dataset`] and its filename.
pub(crate) fn detect_from_multidim(ds: &multidim::Dataset, filename: &str) -> Result<Sensor> {
    let paths = ds.root.array_paths_recursive();
    let has = |needle: &str| paths.iter().any(|p| p.eq_ignore_ascii_case(needle));
    let any_contains = |frag: &str| paths.iter().any(|p| p.to_ascii_lowercase().contains(frag));

    if ds.group("/HDFEOS/SWATHS/PRS_L2D_HCO").is_some() || any_contains("prs_l2d_hco") {
        return Ok(Sensor::Prisma);
    }
    if ds.group("/HDFEOS/SWATHS/HYP").is_some()
        || ds.group("/HDFEOS/GRIDS/HYP").is_some()
        || any_contains("toa_radiance")
        || any_contains("ortho_surface_reflectance")
    {
        return Ok(Sensor::Tanager);
    }
    if ds.group("/location").is_some() && (has("/location/glt_x") || has("/location/glt_y")) {
        return Ok(Sensor::Emit);
    }
    if ds.group("/navigation_data").is_some() && ds.group("/geophysical_data").is_some() {
        return Ok(Sensor::Pace);
    }
    if ds.root.groups.iter().any(|g| g.groups.iter().any(|c| c.name == "Reflectance")) {
        return Ok(Sensor::Neon);
    }
    if ds.group("/reflectance").is_some() || has("/reflectance/reflectance") {
        return Ok(Sensor::Aviris);
    }
    if let Some(sensor) = detect_from_filename(filename) {
        return Ok(sensor);
    }
    // Check root attribute string values for whole-token sensor names (avoiding substring
    // false positives such as "space" matching "pace" or "associated" matching "oci").
    if let Some(map) = ds.root.attributes.as_object() {
        let has_token = |needle: &str| {
            map.values().any(|v| {
                v.as_str().is_some_and(|s| s.split(|c: char| !c.is_ascii_alphanumeric()).any(|tok| tok.eq_ignore_ascii_case(needle)))
            })
        };
        if has_token("emit") {
            return Ok(Sensor::Emit);
        }
        if has_token("pace") || has_token("oci") {
            return Ok(Sensor::Pace);
        }
        if has_token("aviris") {
            return Ok(Sensor::Aviris);
        }
        if has_token("tanager") {
            return Ok(Sensor::Tanager);
        }
    }
    Err(Error::InvalidData(format!(
        "hyperspectral: could not auto-detect sensor for '{}'; specify OpenOptions::sensor explicitly",
        crate::vsi::redact_diagnostic_location(filename)
    )))
}

/// Best-effort filename-based sensor heuristic used for GeoTIFF/ENVI scenes and fallback detection.
pub(crate) fn detect_from_filename(path: &str) -> Option<Sensor> {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    let leaf = clean.rsplit(['/', '\\']).next().unwrap_or(clean).to_ascii_lowercase();
    if leaf.starts_with("emit_") || leaf.contains("_emit_") {
        return Some(Sensor::Emit);
    }
    if leaf.contains("pace_oci") || leaf.starts_with("pace.") || leaf.contains("_pace.") {
        return Some(Sensor::Pace);
    }
    if leaf.starts_with("neon_") || leaf.contains("_neon_") {
        return Some(Sensor::Neon);
    }
    if leaf.contains("prs_l2") || leaf.ends_with(".he5") {
        return Some(Sensor::Prisma);
    }
    if leaf.contains("tanager") {
        return Some(Sensor::Tanager);
    }
    if leaf.contains("enmap") {
        return Some(Sensor::Enmap);
    }
    if leaf.contains("desis") {
        return Some(Sensor::Desis);
    }
    if leaf.contains("wyvern") || leaf.contains("dragonette") {
        return Some(Sensor::Wyvern);
    }
    if leaf.contains("aviris")
        || leaf.starts_with("ang19")
        || leaf.starts_with("ang20")
        || leaf.starts_with("av3_")
        || leaf.starts_with("av320")
        || leaf.starts_with("av5_")
        || leaf.starts_with("av520")
        || leaf.ends_with(".hdr")
    {
        return Some(Sensor::Aviris);
    }
    None
}

pub(crate) fn detect_sensor(path: &str) -> Result<Sensor> {
    if is_hdf_or_netcdf_name(path) {
        let md = multidim::open(path)?;
        return detect_from_multidim(&md, path);
    }
    let p = Path::new(path);
    if p.is_file() && crate::drivers::envi::is_envi(p) {
        return Ok(Sensor::Aviris);
    }
    if let Some(sensor) = detect_from_filename(path) {
        return Ok(sensor);
    }
    // Inspect raster metadata for explicit sensor-specific band names (Wyvern Band_<nm>)
    // before falling back to a companion EnMAP *METADATA.xml check. Avoid guessing from
    // bare band count alone so arbitrary 23/31/235-band GeoTIFFs are not mislabeled.
    if let Ok(lazy) = crate::LazyRaster::open(path) {
        let meta = lazy.metadata();
        if meta.iter().any(|(k, v)| k.starts_with("band_") && k.ends_with("_name") && v.starts_with("Band_")) {
            return Ok(Sensor::Wyvern);
        }
    }
    if let Some(parent) = p.parent()
        && enmap::find_enmap_metadata_xml(parent).is_some()
    {
        return Ok(Sensor::Enmap);
    }
    Err(Error::InvalidData(format!(
        "hyperspectral: could not auto-detect sensor for '{}'; specify OpenOptions::sensor explicitly",
        crate::vsi::redact_diagnostic_location(path)
    )))
}

pub(crate) fn open(path: &str, options: &OpenOptions) -> Result<SpectralCube> {
    if is_hdf_or_netcdf_name(path)
        || matches!(options.sensor, Some(Sensor::Emit | Sensor::Pace | Sensor::Neon | Sensor::Prisma | Sensor::Tanager))
    {
        let md = multidim::open(path)?;
        let sensor = match options.sensor {
            Some(s) => s,
            None => detect_from_multidim(&md, path)?,
        };
        return open_multidim_sensor(md, path, Some(path), sensor, options);
    }
    let sensor = match options.sensor {
        Some(s) => s,
        None => detect_sensor(path)?,
    };
    match sensor {
        Sensor::Aviris => aviris::open_path(path, options),
        Sensor::Enmap => enmap::open_path(path, options),
        Sensor::Desis => desis::open_path(path, options),
        Sensor::Wyvern => wyvern::open_path(path, options),
        Sensor::Emit | Sensor::Pace | Sensor::Neon | Sensor::Prisma | Sensor::Tanager => {
            let md = multidim::open(path)?;
            open_multidim_sensor(md, path, Some(path), sensor, options)
        }
    }
}

pub(crate) fn open_bytes(bytes: Vec<u8>, filename: &str, options: &OpenOptions) -> Result<SpectralCube> {
    if is_hdf_or_netcdf_bytes(&bytes) {
        let md = multidim::open_bytes_owned(bytes)?;
        let sensor = match options.sensor {
            Some(s) => s,
            None => detect_from_multidim(&md, filename)?,
        };
        return open_multidim_sensor(md, filename, None, sensor, options);
    }
    let sensor = options
        .sensor
        .or_else(|| detect_from_filename(filename))
        .ok_or_else(|| Error::InvalidArgument(format!("hyperspectral: cannot detect sensor for in-memory '{filename}'; specify sensor")))?;
    let ds = crate::memory::open_raster_bytes(bytes, filename)?;
    match sensor {
        Sensor::Enmap => enmap::open_raster_dataset(ds, None, options),
        Sensor::Desis => desis::open_raster_dataset(ds, options),
        Sensor::Wyvern => wyvern::open_raster_dataset(ds, options),
        Sensor::Aviris => aviris::open_raster_dataset(ds, options),
        other => Err(Error::InvalidData(format!("hyperspectral: in-memory '{filename}' is not a valid {other} HDF5/NetCDF file"))),
    }
}

fn open_multidim_sensor(
    md: multidim::Dataset,
    source_name: &str,
    disk_path: Option<&str>,
    sensor: Sensor,
    options: &OpenOptions,
) -> Result<SpectralCube> {
    match sensor {
        Sensor::Emit => emit::open_multidim(md, source_name, options),
        Sensor::Pace => pace::open_multidim(md, options),
        Sensor::Neon => neon::open_multidim(md, options),
        Sensor::Prisma => prisma::open_multidim(md, options),
        Sensor::Tanager => tanager::open_multidim(md, disk_path, options),
        Sensor::Aviris => aviris::open_multidim(md, options),
        other => Err(Error::InvalidArgument(format!("hyperspectral: sensor '{other}' is a raster format, not HDF5/NetCDF"))),
    }
}

/// Extracts a finite `f64` from a JSON attribute value (supporting scalars and single-element arrays).
pub(crate) fn attr_f64(attrs: &Value, keys: &[&str]) -> Option<f64> {
    for &k in keys {
        let Some(v) = attrs.get(k) else { continue };
        if let Some(n) = v.as_f64().filter(|n| n.is_finite()) {
            return Some(n);
        }
        if let Some(s) = v.as_str()
            && let Ok(n) = s.trim().parse::<f64>()
            && n.is_finite()
        {
            return Some(n);
        }
        if let Some(arr) = v.as_array()
            && arr.len() == 1
            && let Some(n) = arr[0].as_f64().filter(|n| n.is_finite())
        {
            return Some(n);
        }
    }
    None
}

/// Extracts a vector of `f64` from a JSON attribute array.
pub(crate) fn attr_f64_vec(attrs: &Value, keys: &[&str]) -> Option<Vec<f64>> {
    for &k in keys {
        let Some(v) = attrs.get(k) else { continue };
        if let Some(arr) = v.as_array() {
            let nums: Vec<f64> = arr.iter().filter_map(Value::as_f64).collect();
            if !nums.is_empty() && nums.len() == arr.len() {
                return Some(nums);
            }
        }
    }
    None
}

/// Extracts a string from a JSON attribute value.
pub(crate) fn attr_str<'a>(attrs: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for &k in keys {
        if let Some(s) = attrs.get(k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

/// Reads a 1-D or N-D numeric `multidim::Array` into `Vec<f64>`.
pub(crate) fn read_array_f64(arr: &multidim::Array) -> Result<Vec<f64>> {
    buffer_to_f64(&arr.read()?)
}

/// Validates an optional caller-supplied FWHM override against the cube's band count.
pub(crate) fn validate_fwhm(sensor: &str, fwhm: Option<&[f64]>, n_bands: usize) -> Result<Option<Vec<f64>>> {
    match fwhm {
        Some(f) if f.len() != n_bands => {
            Err(Error::InvalidArgument(format!("hyperspectral({sensor}): supplied {} FWHM values for a {n_bands}-band cube", f.len())))
        }
        Some(f) => Ok(Some(f.to_vec())),
        None => Ok(None),
    }
}

/// Parses CRS text (WKT, PROJ, or EPSG code) into [`CrsInfo`].
pub(crate) fn crs_from_text(text: &str) -> CrsInfo {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return CrsInfo::default();
    }
    if let Ok(code) = trimmed.parse::<u32>() {
        return CrsInfo::from_epsg(code);
    }
    if let Some(rest) = trimmed.strip_prefix("EPSG:").or_else(|| trimmed.strip_prefix("epsg:"))
        && let Ok(code) = rest.trim().parse::<u32>()
    {
        return CrsInfo::from_epsg(code);
    }
    crate::drivers::common::crs_from_text(trimmed).unwrap_or_else(|| CrsInfo { wkt: Some(trimmed.to_string()), ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::hdf5_write::{self, Attr, Dataset as H5Ds, File as H5File, H5Type};
    use crate::hyperspectral::{WavelengthMethod, open, open_bytes};
    use crate::raster::RasterData;

    fn f32_bytes(vals: &[f32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn f64_bytes(vals: &[f64]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn i32_bytes(vals: &[i32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn u16_bytes(vals: &[u16]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn i16_bytes(vals: &[i16]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn reads_emit_ortho_and_raw_with_lazy_band_selection_and_crop() {
        // 2x2x3 swath (downtrack, crosstrack, bands)
        let refl: Vec<f32> = vec![
            0.1, 0.2, 0.3, // (0,0)
            0.4, -9999.0, 0.6, // (0,1)
            0.7, 0.8, 0.9, // (1,0)
            1.0, 1.1, 1.2, // (1,1)
        ];
        // Ortho 2x3 GLT: row 0 = [0, (0,0), (0,1)], row 1 = [(1,0), (1,1), 0]
        let glt_x = vec![0i32, 1, 2, 1, 2, 0];
        let glt_y = vec![0i32, 1, 1, 2, 2, 0];
        let lat = vec![34.1f64, 34.1, 34.0, 34.0];
        let lon = vec![-118.2f64, -118.1, -118.2, -118.1];
        let elev = vec![10.0f32, 20.0, 30.0, 40.0];
        let gt = [-118.2f64, 0.1, 0.0, 34.2, 0.0, -0.1];

        let raw = hdf5_write::encode(&H5File {
            attrs: vec![
                Attr::numbers("geotransform", H5Type::Float { size: 8 }, 6, f64_bytes(&gt)),
                Attr::text("spatial_ref", "EPSG:4326"),
            ],
            datasets: vec![
                H5Ds {
                    name: "reflectance".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2, 3]),
                    max_shape: None,
                    data: f32_bytes(&refl),
                    fill: (-9999.0f32).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![Attr::numbers("_FillValue", H5Type::Float { size: 4 }, 1, f32_bytes(&[-9999.0]))],
                },
                H5Ds {
                    name: "sensor_band_parameters/wavelengths".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![3]),
                    max_shape: None,
                    data: f64_bytes(&[450.0, 550.0, 650.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![Attr::text("units", "nanometers")],
                },
                H5Ds {
                    name: "sensor_band_parameters/fwhm".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![3]),
                    max_shape: None,
                    data: f64_bytes(&[7.0, 7.1, 7.2]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![Attr::text("units", "nanometers")],
                },
                H5Ds {
                    name: "sensor_band_parameters/good_wavelengths".into(),
                    dtype: H5Type::Int { size: 4, signed: true },
                    shape: Some(vec![3]),
                    max_shape: None,
                    data: i32_bytes(&[1, 0, 1]),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "location/glt_x".into(),
                    dtype: H5Type::Int { size: 4, signed: true },
                    shape: Some(vec![2, 3]),
                    max_shape: None,
                    data: i32_bytes(&glt_x),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "location/glt_y".into(),
                    dtype: H5Type::Int { size: 4, signed: true },
                    shape: Some(vec![2, 3]),
                    max_shape: None,
                    data: i32_bytes(&glt_y),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "location/lat".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&lat),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "location/lon".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&lon),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "location/elev".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f32_bytes(&elev),
                    fill: (-9999.0f32).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });

        // Auto-detects EMIT and orthorectifies lazily.
        let cube = open_bytes(raw.clone(), "EMIT_L2A_RFL_001_test.nc", &OpenOptions::default()).unwrap();
        assert_eq!(cube.sensor(), Sensor::Emit);
        assert!(cube.orthorectified());
        assert_eq!(cube.shape(), (3, 2, 3));
        assert_eq!(cube.wavelengths_nm(), &[450.0, 550.0, 650.0]);
        assert_eq!(cube.good_wavelengths(), Some(&[true, false, true][..]));

        // Select two wavelengths and verify orthorectified values.
        let sub = cube.select_wavelengths(&[648.0, 452.0], WavelengthMethod::Nearest).unwrap();
        assert_eq!(sub.wavelengths_nm(), &[650.0, 450.0]);
        let vals = sub.read_f32().unwrap();
        assert!(vals[0].is_nan());
        assert!((vals[1] - 0.3).abs() < 1e-6);
        assert!((vals[2] - 0.6).abs() < 1e-6);
        assert!((vals[6 + 1] - 0.1).abs() < 1e-6);

        // Extract point at (-118.05, 34.15) -> ortho (row 0, col 1) -> swath (0,0) = [0.1, 0.2, 0.3].
        let prof = cube.extract_point(34.15, -118.05).unwrap();
        assert_eq!((prof.row, prof.col), (0, 1));
        assert!((prof.values[0] - 0.1).abs() < 1e-6);
        assert!((prof.values[2] - 0.3).abs() < 1e-6);

        // Crop GLT before orthorectification.
        let cropped = cube.crop_bbox(-118.1, 34.1, -117.9, 34.2).unwrap();
        assert_eq!((cropped.rows(), cropped.cols()), (1, 2));
        let cvals = cropped.select_wavelengths(&[550.0], WavelengthMethod::Exact).unwrap().read_f32().unwrap();
        assert!((cvals[0] - 0.2).abs() < 1e-6);
        assert!(cvals[1].is_nan()); // -9999 fill masked

        // Elevation orthorectification.
        let ortho_elev = cube.elevation().unwrap().unwrap();
        assert!(ortho_elev[0].is_nan());
        assert_eq!(ortho_elev[1], 10.0);

        // Non-orthorectified mode exposes 2-D swath coords.
        let raw_cube = open_bytes(raw, "EMIT_L2A_RFL_001_test.nc", &OpenOptions { ortho: false, ..Default::default() }).unwrap();
        assert!(!raw_cube.orthorectified());
        assert_eq!(raw_cube.shape(), (3, 2, 2));
        assert!(raw_cube.swath_coords().is_some());
    }

    #[test]
    fn reads_pace_swath_3d_and_2d() {
        let rrs = vec![0.01f32, 0.02, 0.03, 0.04, 0.05, 0.06, -32767.0, 0.08];
        let chlor_a = vec![1.5f32, 2.5, 3.5, 4.5];
        let raw = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "geophysical_data/Rrs".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: f32_bytes(&rrs),
                    fill: (-32767.0f32).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![Attr::numbers("_FillValue", H5Type::Float { size: 4 }, 1, f32_bytes(&[-32767.0]))],
                },
                H5Ds {
                    name: "geophysical_data/chlor_a".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f32_bytes(&chlor_a),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/latitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[30.0, 30.0, 29.0, 29.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/longitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[-90.0, -89.0, -90.0, -89.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "sensor_band_parameters/wavelength_3d".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[443.0, 555.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![Attr::text("units", "nm")],
                },
            ],
            ..Default::default()
        });

        let cube = open_bytes(raw.clone(), "PACE_OCI_test.nc", &OpenOptions::default()).unwrap();
        assert_eq!(cube.sensor(), Sensor::Pace);
        assert_eq!(cube.variable(), "Rrs");
        assert_eq!(cube.wavelengths_nm(), &[443.0, 555.0]);
        let prof = cube.extract_point(29.05, -89.05).unwrap();
        assert_eq!((prof.row, prof.col), (1, 1));
        assert!(prof.values[0].is_nan());
        assert!((prof.values[1] - 0.08).abs() < 1e-6);

        // Curvilinear swath cubes refuse direct GeoTIFF/raster export.
        assert!(matches!(cube.to_raster(), Err(Error::Unsupported(_))));

        let bgc = open_bytes(raw, "PACE_OCI_test.nc", &OpenOptions { variable: Some("chlor_a".into()), ..Default::default() }).unwrap();
        assert_eq!(bgc.shape(), (1, 2, 2));
        assert!(bgc.wavelengths_nm().is_empty());
        assert_eq!(bgc.read_f32().unwrap(), vec![1.5, 2.5, 3.5, 4.5]);
        let bgc_md = bgc.to_multidim().unwrap();
        assert!(bgc_md.array("/wavelength").is_err());
        assert_eq!(bgc_md.array("/chlor_a").unwrap().shape(), vec![2, 2]);

        // Tightened filename heuristics do not misfire on unrelated names.
        assert_eq!(detect_from_filename("space.tif"), None);
        assert_eq!(detect_from_filename("workspace.tif"), None);
        assert_eq!(detect_from_filename("angola_scene.tif"), None);
        assert_eq!(detect_from_filename("PACE_OCI.20240501.nc"), Some(Sensor::Pace));
        assert_eq!(detect_from_filename("ang20240101t120000_rfl"), Some(Sensor::Aviris));
    }

    #[test]
    fn reads_neon_hdf5_with_string_crs_and_map_info() {
        let map_info = b"UTM, 1.0, 1.0, 368000.0, 4306000.0, 1.0, 1.0, 18, North, WGS-84\0";
        let epsg = b"32618\0\0\0";
        let refl: Vec<i16> = vec![1000, 2000, -9999, 5000, 12000, 3000, 4000, 8000];
        let raw = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "SERC/Reflectance/Reflectance_Data".into(),
                    dtype: H5Type::Int { size: 2, signed: true },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: i16_bytes(&refl),
                    fill: (-9999i16).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![
                        Attr::numbers("Scale_Factor", H5Type::Float { size: 8 }, 1, f64_bytes(&[10000.0])),
                        Attr::numbers("Data_Ignore_Value", H5Type::Int { size: 4, signed: true }, 1, i32_bytes(&[-9999])),
                    ],
                },
                H5Ds {
                    name: "SERC/Reflectance/Metadata/Spectral_Data/Wavelength".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[480.126, 660.454]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "SERC/Reflectance/Metadata/Coordinate_System/EPSG Code".into(),
                    dtype: H5Type::Str { len: epsg.len() as u32 },
                    shape: None,
                    max_shape: None,
                    data: epsg.to_vec(),
                    fill: vec![0; epsg.len()],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "SERC/Reflectance/Metadata/Coordinate_System/Map_Info".into(),
                    dtype: H5Type::Str { len: map_info.len() as u32 },
                    shape: None,
                    max_shape: None,
                    data: map_info.to_vec(),
                    fill: vec![0; map_info.len()],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });

        let cube = open_bytes(raw, "NEON_SERC.h5", &OpenOptions::default()).unwrap();
        assert_eq!(cube.sensor(), Sensor::Neon);
        assert_eq!(cube.wavelengths_nm(), &[480.13, 660.45]);
        assert_eq!(cube.crs().and_then(|c| c.epsg), Some(32618));
        assert_eq!(cube.geo_transform(), Some([368000.0, 1.0, 0.0, 4306000.0, 0.0, -1.0]));
        let vals = cube.read_f32().unwrap();
        assert!((vals[0] - 0.1).abs() < 1e-6);
        assert!(vals[1].is_nan()); // -9999 ignore value
        assert!(vals[2].is_nan()); // 12000 > 10000 out of valid range
        assert!((vals[3] - 0.4).abs() < 1e-6);
        assert!((vals[4] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn reads_prisma_merges_and_sorts_vnir_swir() {
        // VNIR shape (2, 2, 2): band 0 = 0 nm (dropped), band 1 = 650 nm
        // SWIR shape (2, 2, 2): band 0 = 1000 nm, band 1 = 500 nm (tests sorting across cubes!)
        let vnir = vec![0u16, 0, 65535, 32768, 0, 0, 0, 65535];
        let swir = vec![65535u16, 0, 32768, 65535, 0, 65535, 65535, 0];
        let raw = hdf5_write::encode(&H5File {
            attrs: vec![
                Attr::numbers("List_Cw_Vnir", H5Type::Float { size: 8 }, 2, f64_bytes(&[0.0, 650.0])),
                Attr::numbers("List_Cw_Swir", H5Type::Float { size: 8 }, 2, f64_bytes(&[1000.0, 500.0])),
                Attr::numbers("L2ScaleVnirMin", H5Type::Float { size: 8 }, 1, f64_bytes(&[0.0])),
                Attr::numbers("L2ScaleVnirMax", H5Type::Float { size: 8 }, 1, f64_bytes(&[1.0])),
                Attr::numbers("L2ScaleSwirMin", H5Type::Float { size: 8 }, 1, f64_bytes(&[0.0])),
                Attr::numbers("L2ScaleSwirMax", H5Type::Float { size: 8 }, 1, f64_bytes(&[2.0])),
                Attr::numbers("Epsg_Code", H5Type::Int { size: 4, signed: true }, 1, i32_bytes(&[32632])),
                Attr::numbers("Product_ULcorner_easting", H5Type::Float { size: 8 }, 1, f64_bytes(&[500000.0])),
                Attr::numbers("Product_ULcorner_northing", H5Type::Float { size: 8 }, 1, f64_bytes(&[5000060.0])),
                Attr::numbers("Product_LRcorner_easting", H5Type::Float { size: 8 }, 1, f64_bytes(&[500060.0])),
                Attr::numbers("Product_LRcorner_northing", H5Type::Float { size: 8 }, 1, f64_bytes(&[5000000.0])),
            ],
            datasets: vec![
                H5Ds {
                    name: "HDFEOS/SWATHS/PRS_L2D_HCO/Data Fields/VNIR_Cube".into(),
                    dtype: H5Type::Int { size: 2, signed: false },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: u16_bytes(&vnir),
                    fill: vec![0; 2],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "HDFEOS/SWATHS/PRS_L2D_HCO/Data Fields/SWIR_Cube".into(),
                    dtype: H5Type::Int { size: 2, signed: false },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: u16_bytes(&swir),
                    fill: vec![0; 2],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });

        let cube = open_bytes(raw, "PRS_L2D_test.he5", &OpenOptions::default()).unwrap();
        assert_eq!(cube.sensor(), Sensor::Prisma);
        assert_eq!(cube.wavelengths_nm(), &[500.0, 650.0, 1000.0]);
        assert_eq!(cube.crs().and_then(|c| c.epsg), Some(32632));
        assert_eq!(cube.geo_transform(), Some([500000.0, 30.0, 0.0, 5000060.0, 0.0, -30.0]));
        let b0 = cube.read_band_f32(0).unwrap(); // 500 nm (SWIR band 1, scaled 0..2)
        assert!((b0[0] - 1.0).abs() < 1e-3);
        let b1 = cube.read_band_f32(1).unwrap(); // 650 nm (VNIR band 1, scaled 0..1)
        assert!((b1[0] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn reads_tanager_hdf5_and_stac_eo_bands() {
        let cube_data = vec![1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let raw = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "HDFEOS/SWATHS/HYP/Data Fields/surface_reflectance".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: f32_bytes(&cube_data),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![Attr::numbers("scale_factor", H5Type::Float { size: 8 }, 1, f64_bytes(&[0.5]))],
                },
                H5Ds {
                    name: "HDFEOS/SWATHS/HYP/Geolocation Fields/Latitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[10.0, 10.0, 9.0, 9.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "HDFEOS/SWATHS/HYP/Geolocation Fields/Longitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[20.0, 21.0, 20.0, 21.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });
        let stac = serde_json::json!({
            "assets": {
                "basic_sr_hdf5": {
                    "eo:bands": [
                        {"center_wavelength": 0.45, "full_width_half_max": 0.005},
                        {"center_wavelength": 0.55, "full_width_half_max": 0.006}
                    ]
                }
            }
        })
        .to_string();

        let cube = open_bytes(raw, "tanager_sr.h5", &OpenOptions { stac_item_json: Some(stac), ..Default::default() }).unwrap();
        assert_eq!(cube.sensor(), Sensor::Tanager);
        assert_eq!(cube.variable(), "surface_reflectance");
        assert_eq!(cube.wavelengths_nm(), &[450.0, 550.0]);
        assert_eq!(cube.fwhm_nm(), Some(&[5.0, 6.0][..]));
        assert_eq!(cube.read_f32().unwrap(), vec![0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0]);
    }

    #[test]
    fn reads_aviris_envi_and_netcdf_and_enmap_desis_wyvern() {
        let dir = tempfile::tempdir().unwrap();

        // 1. AVIRIS ENVI (.hdr + .dat)
        let av_dat = dir.path().join("ang_test.dat");
        let av_hdr = dir.path().join("ang_test.hdr");
        std::fs::write(&av_dat, f32_bytes(&[100.0, 200.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0])).unwrap();
        std::fs::write(
            &av_hdr,
            "ENVI\nsamples = 2\nlines = 2\nbands = 2\ndata type = 4\ninterleave = bsq\nbyte order = 0\nmap info = {UTM, 1.0, 1.0, 500000.0, 4000000.0, 5.0, 5.0, 11, North, WGS-84}\nwavelength units = Nanometers\nwavelength = {400.123, 850.678}\nbbl = {1, 1}\nreflectance scale factor = 1000.0\n",
        )
        .unwrap();
        let av = open(av_dat.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(av.sensor(), Sensor::Aviris);
        assert_eq!(av.wavelengths_nm(), &[400.12, 850.68]);
        assert_eq!(av.crs().and_then(|c| c.epsg), Some(32611));
        assert!((av.read_f32().unwrap()[0] - 0.1).abs() < 1e-6);

        // 2. AVIRIS-3/5 NetCDF-4
        let av_nc = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "reflectance/reflectance".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: f32_bytes(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]),
                    fill: (-9999.0f32).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "reflectance/wavelength".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[410.0, 720.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![Attr::text("units", "nm")],
                },
                H5Ds {
                    name: "easting".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[500002.5, 500007.5]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "northing".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[3999997.5, 3999992.5]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });
        let av3 = open_bytes(av_nc, "AV3_RFL_ORT.nc", &OpenOptions::default()).unwrap();
        assert_eq!(av3.sensor(), Sensor::Aviris);
        assert_eq!(av3.wavelengths_nm(), &[410.0, 720.0]);
        assert_eq!(av3.geo_transform(), Some([500000.0, 5.0, 0.0, 4000000.0, 0.0, -5.0]));

        // 3. EnMAP GeoTIFF + companion *METADATA.xml
        let enmap_dir = dir.path().join("enmap");
        std::fs::create_dir(&enmap_dir).unwrap();
        let enmap_tif = enmap_dir.join("ENMAP01_SPECTRAL_IMAGE.TIF");
        let enmap_xml = enmap_dir.join("ENMAP01_METADATA.XML");
        let r2 = crate::drivers::common::make_raster(
            2,
            2,
            2,
            RasterData::F32(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]),
            [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0],
            CrsInfo::from_epsg(32632),
            Some(0.0),
        )
        .unwrap();
        crate::write_raster_dataset(
            &crate::RasterDataset::with_driver(r2, crate::formats::RasterDriver::GTiff, true),
            enmap_tif.to_str().unwrap(),
            &Default::default(),
        )
        .unwrap();
        std::fs::write(
            &enmap_xml,
            "<level_X><bandCharacterisation><bandID number=\"1\"><wavelengthCenterOfBand>420.5</wavelengthCenterOfBand></bandID><bandID number=\"2\"><wavelengthCenterOfBand>665.25</wavelengthCenterOfBand></bandID></bandCharacterisation></level_X>",
        )
        .unwrap();
        let em = open(enmap_tif.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(em.sensor(), Sensor::Enmap);
        assert_eq!(em.wavelengths_nm(), &[420.5, 665.25]);

        // 4. DESIS 235-band GeoTIFF (embedded wavelength table, offline!)
        let desis_tif = dir.path().join("DESIS_test.tif");
        let r_desis = crate::drivers::common::make_raster(
            1,
            1,
            235,
            RasterData::F32((0..235).map(|i| i as f32).collect()),
            [0.0, 30.0, 0.0, 30.0, 0.0, -30.0],
            CrsInfo::from_epsg(32618),
            None,
        )
        .unwrap();
        crate::write_raster_dataset(
            &crate::RasterDataset::with_driver(r_desis, crate::formats::RasterDriver::GTiff, false),
            desis_tif.to_str().unwrap(),
            &Default::default(),
        )
        .unwrap();
        let de = open(desis_tif.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(de.sensor(), Sensor::Desis);
        assert_eq!(de.bands(), 235);
        assert_eq!(de.wavelengths_nm()[0], 401.43);
        assert_eq!(de.wavelengths_nm()[234], 999.98);

        // 5. Wyvern 23-band Dragonette-1 GeoTIFF (embedded table) + export to GeoTIFF & NetCDF-4!
        let wyv_tif = dir.path().join("wyvern_dragonette.tif");
        let r_wyv = crate::drivers::common::make_raster(
            2,
            2,
            23,
            RasterData::F32(vec![0.25; 23 * 4]),
            [10.0, 1.0, 0.0, 20.0, 0.0, -1.0],
            CrsInfo::from_epsg(4326),
            None,
        )
        .unwrap();
        crate::write_raster_dataset(
            &crate::RasterDataset::with_driver(r_wyv, crate::formats::RasterDriver::GTiff, false),
            wyv_tif.to_str().unwrap(),
            &Default::default(),
        )
        .unwrap();
        let wy = open(wyv_tif.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(wy.sensor(), Sensor::Wyvern);
        assert_eq!(wy.bands(), 23);
        assert_eq!(wy.wavelengths_nm()[0], 503.0);

        let rgb = wy.select_wavelengths(&[660.0, 550.0, 503.0], WavelengthMethod::Nearest).unwrap();
        let out_tif = dir.path().join("wyv_rgb.tif");
        let out_nc = dir.path().join("wyv_rgb.nc");
        rgb.write_raster(out_tif.to_str().unwrap(), &Default::default()).unwrap();
        rgb.write_netcdf(out_nc.to_str().unwrap()).unwrap();
        let reopened_tif = crate::open_raster(out_tif.to_str().unwrap()).unwrap();
        assert_eq!(reopened_tif.raster.bands, 3);
        let reopened_nc = crate::multidim::open(out_nc.to_str().unwrap()).unwrap();
        assert_eq!(reopened_nc.array("/reflectance").unwrap().shape(), vec![3, 2, 2]);
        assert_eq!(reopened_nc.array("/wavelength").unwrap().shape(), vec![3]);
    }

    #[test]
    fn rejects_mismatched_fwhm_override_and_scales_swath_distance() {
        // High-latitude & antimeridian swath lookup (2x2 PACE swath):
        // (0,0) = (80.0, 179.9)   (0,1) = (80.0, -179.9)  <- 0.2 deg lon at 80N ~= 0.035 deg scaled
        // (1,0) = (79.9, 179.9)   (1,1) = (79.9, -179.9)  <- 0.1 deg lat
        let raw = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "geophysical_data/Rrs".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![2, 2, 2]),
                    max_shape: None,
                    data: f32_bytes(&[1.0, 10.0, 2.0, 20.0, 3.0, 30.0, 4.0, 40.0]),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/latitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[80.0, 80.0, 79.9, 79.9]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/longitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2, 2]),
                    max_shape: None,
                    data: f64_bytes(&[179.0, -179.9, 179.0, -179.9]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "sensor_band_parameters/wavelength_3d".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![2]),
                    max_shape: None,
                    data: f64_bytes(&[443.0, 555.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![Attr::text("units", "nm")],
                },
            ],
            ..Default::default()
        });

        // Mismatched FWHM override must be rejected with InvalidArgument (not panic later).
        let bad_fwhm = OpenOptions { fwhm: Some(vec![5.0]), ..Default::default() };
        assert!(matches!(open_bytes(raw.clone(), "PACE_OCI_test.nc", &bad_fwhm), Err(Error::InvalidArgument(_))));

        // Valid FWHM override succeeds and slices cleanly.
        let good_fwhm = OpenOptions { fwhm: Some(vec![5.0, 6.0]), ..Default::default() };
        let cube = open_bytes(raw, "PACE_OCI_test.nc", &good_fwhm).unwrap();
        let sub = cube.select_band_indices(&[1]).unwrap();
        assert_eq!(sub.fwhm_nm(), Some(&[6.0][..]));

        // Query at (80.0, 179.9): wraps across antimeridian to (0,1) at (80.0, -179.9)
        // (dlon = 0.2 deg * cos(80 deg) ~= 0.035 deg, much closer than 179.0 at 0.9 deg away).
        let prof = cube.extract_point(80.0, 179.9).unwrap();
        assert_eq!((prof.row, prof.col), (0, 1));
        assert_eq!(prof.values, vec![2.0, 20.0]);

        // High-latitude cos(lat) test: query at (79.95, 179.9) is 0.05 deg in lat from (0,1) and (1,1),
        // and (80.0, -179.8) vs (79.92, -179.9): verify cos(lat) scaling prefers the longitude-offset pixel.
        let raw_hi = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "geophysical_data/Rrs".into(),
                    dtype: H5Type::Float { size: 4 },
                    shape: Some(vec![1, 2, 1]),
                    max_shape: None,
                    data: f32_bytes(&[10.0, 20.0]),
                    fill: vec![0; 4],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/latitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![1, 2]),
                    max_shape: None,
                    data: f64_bytes(&[80.1, 80.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "navigation_data/longitude".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![1, 2]),
                    max_shape: None,
                    data: f64_bytes(&[0.0, 0.2]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "sensor_band_parameters/wavelength_3d".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![1]),
                    max_shape: None,
                    data: f64_bytes(&[500.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });
        let hi_cube = open_bytes(raw_hi, "PACE_OCI_hi.nc", &OpenOptions::default()).unwrap();
        // Query (80.0, 0.0): pixel 0 is 0.1 deg N; pixel 1 is 0.2 deg E -> 0.2 * cos(80 deg) ~= 0.035 deg!
        let hi_prof = hi_cube.extract_point(80.0, 0.0).unwrap();
        assert_eq!((hi_prof.row, hi_prof.col), (0, 1));
    }

    #[test]
    fn avoids_fake_wavelengths_and_unrelated_metadata_xml_and_offsets_neon_tie_point() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Unrelated *METADATA.xml next to a plain 23-band GeoTIFF must NOT misdetect as EnMAP or Wyvern.
        std::fs::write(dir.path().join("OTHER_METADATA.xml"), "<other><note>not enmap</note></other>").unwrap();
        let tif = dir.path().join("scene_23band.tif");
        let r = crate::drivers::common::make_raster(
            1,
            1,
            23,
            RasterData::F32(vec![0.5; 23]),
            [0.0, 1.0, 0.0, 1.0, 0.0, -1.0],
            CrsInfo::from_epsg(4326),
            None,
        )
        .unwrap();
        crate::write_raster_dataset(
            &crate::RasterDataset::with_driver(r, crate::formats::RasterDriver::GTiff, false),
            tif.to_str().unwrap(),
            &Default::default(),
        )
        .unwrap();
        assert!(matches!(detect_sensor(tif.to_str().unwrap()), Err(Error::InvalidData(_))));

        // 2. Missing wavelengths stay empty instead of fabricating 1..=N nm.
        let raw_no_wl = hdf5_write::encode(&H5File {
            datasets: vec![H5Ds {
                name: "HDFEOS/SWATHS/HYP/Data Fields/toa_radiance".into(),
                dtype: H5Type::Float { size: 4 },
                shape: Some(vec![3, 1, 1]),
                max_shape: None,
                data: f32_bytes(&[1.0, 2.0, 3.0]),
                fill: vec![0; 4],
                storage: Default::default(),
                attrs: vec![],
            }],
            ..Default::default()
        });
        let tan = open_bytes(raw_no_wl, "tanager_no_wl.h5", &OpenOptions::default()).unwrap();
        assert!(tan.wavelengths_nm().is_empty());
        assert!(matches!(tan.select_wavelengths(&[550.0], WavelengthMethod::Nearest), Err(Error::InvalidData(_))));
        assert!(matches!(tan.select_wavelength_range(400.0, 700.0), Err(Error::InvalidData(_))));

        // 3. NEON Map_Info tie point (2.0, 3.0) shifts origin by (-1*res_x, +2*res_y).
        let map_info = b"UTM, 2.0, 3.0, 368010.0, 4305980.0, 10.0, 10.0, 18, North, WGS-84\0";
        let raw_neon = hdf5_write::encode(&H5File {
            datasets: vec![
                H5Ds {
                    name: "SERC/Reflectance/Reflectance_Data".into(),
                    dtype: H5Type::Int { size: 2, signed: true },
                    shape: Some(vec![1, 1, 1]),
                    max_shape: None,
                    data: i16_bytes(&[1000]),
                    fill: (-9999i16).to_le_bytes().to_vec(),
                    storage: Default::default(),
                    attrs: vec![Attr::numbers("Scale_Factor", H5Type::Float { size: 8 }, 1, f64_bytes(&[10000.0]))],
                },
                H5Ds {
                    name: "SERC/Reflectance/Metadata/Spectral_Data/Wavelength".into(),
                    dtype: H5Type::Float { size: 8 },
                    shape: Some(vec![1]),
                    max_shape: None,
                    data: f64_bytes(&[500.0]),
                    fill: vec![0; 8],
                    storage: Default::default(),
                    attrs: vec![],
                },
                H5Ds {
                    name: "SERC/Reflectance/Metadata/Coordinate_System/Map_Info".into(),
                    dtype: H5Type::Str { len: map_info.len() as u32 },
                    shape: None,
                    max_shape: None,
                    data: map_info.to_vec(),
                    fill: vec![0; map_info.len()],
                    storage: Default::default(),
                    attrs: vec![],
                },
            ],
            ..Default::default()
        });
        let neon = open_bytes(raw_neon, "NEON_tie.h5", &OpenOptions::default()).unwrap();
        assert_eq!(neon.geo_transform(), Some([368000.0, 10.0, 0.0, 4306000.0, 0.0, -10.0]));
    }
}
