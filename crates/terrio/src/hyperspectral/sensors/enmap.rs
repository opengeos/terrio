// SPDX-FileCopyrightText: Copyright (c) 2025 Advait Dhamorikar
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// EnMAP GeoTIFF + companion *METADATA.xml wavelength extraction adapted from
// opengeos/HyperCoast (enmap.py).

//! DLR EnMAP hyperspectral GeoTIFF/COG reader with companion `*METADATA.xml` support.

use crate::hyperspectral::tables::{ensure_nm, round2};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, RasterBacking, Sensor, SpectralCube};
use crate::{Error, RasterDataset, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Finds a companion `*METADATA.xml` or `*METADATA.XML` file for `scene_path` (preferring one
/// sharing the same scene prefix before falling back to a single XML in the directory).
pub(crate) fn find_metadata_xml_for(scene_path: &Path) -> Option<PathBuf> {
    let dir = scene_path.parent()?;
    let stem = scene_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let prefix = stem
        .strip_suffix("-SPECTRAL_IMAGE")
        .or_else(|| stem.strip_suffix("_SPECTRAL_IMAGE"))
        .or_else(|| stem.strip_suffix("-spectral_image"))
        .or_else(|| stem.strip_suffix("_spectral_image"));
    let entries = std::fs::read_dir(dir).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("METADATA.xml") || n.ends_with("METADATA.XML"))
        })
        .collect();
    matches.sort();
    if let Some(pref) = prefix
        && let Some(exact) = matches.iter().find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(pref)))
    {
        return Some(exact.clone());
    }
    if matches.len() == 1 { matches.into_iter().next() } else { None }
}

/// Finds a sibling `*METADATA.xml` or `*METADATA.XML` file in `dir` that actually contains
/// EnMAP `<wavelengthCenterOfBand>` metadata.
pub(crate) fn find_enmap_metadata_xml(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("METADATA.xml") || n.ends_with("METADATA.XML"))
                && std::fs::read_to_string(p).is_ok_and(|txt| txt.contains("<wavelengthCenterOfBand>"))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

/// Extracts numeric text inside `<tag>...</tag>` elements in document order.
fn extract_xml_f64_tag(xml: &str, tag: &str) -> Vec<f64> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        if let Ok(v) = after[..end].trim().parse::<f64>()
            && v.is_finite()
        {
            out.push(round2(v));
        }
        rest = &after[end + close.len()..];
    }
    out
}

/// Extracts `<wavelengthCenterOfBand>` values (in nm) from an EnMAP metadata XML document.
pub(crate) fn extract_enmap_wavelengths_xml(xml: &str) -> Result<Vec<f64>> {
    let out = extract_xml_f64_tag(xml, "wavelengthCenterOfBand");
    if out.is_empty() {
        return Err(Error::InvalidData("hyperspectral(enmap): no <wavelengthCenterOfBand> elements found in EnMAP metadata XML".into()));
    }
    Ok(out)
}

/// Extracts `<FWHMOfBand>` or `<fwhmOfBand>` values (in nm) from an EnMAP metadata XML document.
fn extract_enmap_fwhm_xml(xml: &str) -> Option<Vec<f64>> {
    let vals = extract_xml_f64_tag(xml, "FWHMOfBand");
    if !vals.is_empty() {
        return Some(vals);
    }
    let vals = extract_xml_f64_tag(xml, "fwhmOfBand");
    (!vals.is_empty()).then_some(vals)
}

/// Parses a comma- or whitespace-separated `wavelength` metadata value from raster metadata.
pub(crate) fn parse_wavelength_metadata(metadata: &[(String, String)]) -> Option<Vec<f64>> {
    let raw = metadata.iter().find(|(k, _)| k.eq_ignore_ascii_case("wavelength")).map(|(_, v)| v.as_str())?;
    let vals: Vec<f64> = raw.replace(',', " ").split_whitespace().filter_map(|t| t.parse::<f64>().ok().filter(|v| v.is_finite())).collect();
    (!vals.is_empty()).then_some(vals)
}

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
        Some(path),
        options,
    )
}

pub(crate) fn open_raster_dataset(ds: RasterDataset, path: Option<&str>, options: &OpenOptions) -> Result<SpectralCube> {
    let rows = ds.raster.rows;
    let cols = ds.raster.cols;
    let n_bands = ds.raster.bands;
    let gt = ds.geo_transform();
    let crs = ds.crs().to_crs_info();
    let nodata = ds.nodata();
    let metadata = ds.raster.metadata.clone();
    open_raster_meta(rows, cols, n_bands, gt, crs, nodata, &metadata, RasterBacking::Dataset(Arc::new(ds)), path, options)
}

#[allow(clippy::too_many_arguments)]
fn open_raster_meta(
    rows: usize,
    cols: usize,
    n_bands: usize,
    gt: [f64; 6],
    crs: crate::raster::CrsInfo,
    nodata: Option<f64>,
    metadata: &[(String, String)],
    backing: RasterBacking,
    path: Option<&str>,
    options: &OpenOptions,
) -> Result<SpectralCube> {
    let mut xml_fwhm: Option<Vec<f64>> = None;
    let wavelengths_nm = if let Some(ref wl) = options.wavelengths {
        if wl.len() != n_bands {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(enmap): supplied {} wavelengths for a {n_bands}-band cube",
                wl.len()
            )));
        }
        wl.iter().copied().map(round2).collect()
    } else if let Some(vals) = parse_wavelength_metadata(metadata)
        && vals.len() == n_bands
    {
        ensure_nm(&vals, None).into_iter().map(round2).collect()
    } else if let Some(ref xml_opt) = options.metadata_xml {
        let xml_text = if xml_opt.trim_start().starts_with('<') { xml_opt.clone() } else { std::fs::read_to_string(xml_opt)? };
        let vals = extract_enmap_wavelengths_xml(&xml_text)?;
        if vals.len() != n_bands {
            return Err(Error::InvalidData(format!(
                "hyperspectral(enmap): metadata XML lists {} wavelengths but GeoTIFF has {n_bands} bands",
                vals.len()
            )));
        }
        xml_fwhm = extract_enmap_fwhm_xml(&xml_text).filter(|f| f.len() == n_bands);
        vals
    } else if let Some(p) = path
        && let Some(xml_path) = find_metadata_xml_for(Path::new(p))
    {
        let xml_text = std::fs::read_to_string(&xml_path)?;
        let vals = extract_enmap_wavelengths_xml(&xml_text)?;
        if vals.len() != n_bands {
            return Err(Error::InvalidData(format!(
                "hyperspectral(enmap): '{}' lists {} wavelengths but GeoTIFF has {n_bands} bands",
                xml_path.display(),
                vals.len()
            )));
        }
        xml_fwhm = extract_enmap_fwhm_xml(&xml_text).filter(|f| f.len() == n_bands);
        vals
    } else {
        return Err(Error::InvalidData(
            "hyperspectral(enmap): no wavelength metadata in GeoTIFF and no companion *METADATA.xml found".into(),
        ));
    };

    let fwhm_nm = super::validate_fwhm("enmap", options.fwhm.as_deref(), n_bands)?.or(xml_fwhm);

    Ok(SpectralCube {
        sensor: Sensor::Enmap,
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
        attributes: serde_json::json!({"Conventions": "CF-1.6", "standard_name": "reflectance"}),
        source: CubeSource::Raster { backing, scale: 1.0, offset: 0.0, fill_value: nodata, window: None },
    })
}
