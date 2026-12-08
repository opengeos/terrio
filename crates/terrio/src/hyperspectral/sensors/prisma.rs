// SPDX-FileCopyrightText: Copyright (c) 2025 Advait Dhamorikar
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// PRISMA HDF-EOS5 (.he5) scaling and VNIR/SWIR merging adapted from opengeos/HyperCoast (prisma.py).

//! ASI PRISMA L2D HDF-EOS5 (`.he5`) hyperspectral reader.

use super::{attr_f64, attr_f64_vec};
use crate::hyperspectral::{CubeSource, Georeferencing, OpenOptions, Sensor, SpectralCube};
use crate::multidim;
use crate::raster::CrsInfo;
use crate::{Error, Result};

/// Opens a PRISMA L2D `.he5` dataset lazily, merging and sorting VNIR and SWIR wavelengths.
pub(crate) fn open_multidim(md: multidim::Dataset, options: &OpenOptions) -> Result<SpectralCube> {
    let vnir = md.array("/HDFEOS/SWATHS/PRS_L2D_HCO/Data Fields/VNIR_Cube")?;
    let swir = md.array("/HDFEOS/SWATHS/PRS_L2D_HCO/Data Fields/SWIR_Cube")?;
    let v_shape = vnir.shape();
    let s_shape = swir.shape();
    if v_shape.len() != 3 || s_shape.len() != 3 || v_shape[0] != s_shape[0] || v_shape[2] != s_shape[2] {
        return Err(Error::InvalidData(format!(
            "hyperspectral(prisma): VNIR {v_shape:?} and SWIR {s_shape:?} shapes must be 3-D with matching (rows, cols)"
        )));
    }
    let (rows, cols) = (v_shape[0], v_shape[2]);

    let root_attrs = &md.root.attributes;
    let vnir_wl = attr_f64_vec(root_attrs, &["List_Cw_Vnir"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing List_Cw_Vnir root attribute".into()))?;
    let swir_wl = attr_f64_vec(root_attrs, &["List_Cw_Swir"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing List_Cw_Swir root attribute".into()))?;
    if vnir_wl.len() != v_shape[1] || swir_wl.len() != s_shape[1] {
        return Err(Error::InvalidData("hyperspectral(prisma): wavelength attribute lengths do not match VNIR/SWIR cube bands".into()));
    }

    let vnir_min = attr_f64(root_attrs, &["L2ScaleVnirMin"]).unwrap_or(0.0);
    let vnir_max = attr_f64(root_attrs, &["L2ScaleVnirMax"]).unwrap_or(1.0);
    let swir_min = attr_f64(root_attrs, &["L2ScaleSwirMin"]).unwrap_or(0.0);
    let swir_max = attr_f64(root_attrs, &["L2ScaleSwirMax"]).unwrap_or(1.0);

    let ul_e = attr_f64(root_attrs, &["Product_ULcorner_easting"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing Product_ULcorner_easting".into()))?;
    let ul_n = attr_f64(root_attrs, &["Product_ULcorner_northing"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing Product_ULcorner_northing".into()))?;
    let lr_e = attr_f64(root_attrs, &["Product_LRcorner_easting"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing Product_LRcorner_easting".into()))?;
    let lr_n = attr_f64(root_attrs, &["Product_LRcorner_northing"])
        .ok_or_else(|| Error::InvalidData("hyperspectral(prisma): missing Product_LRcorner_northing".into()))?;

    let epsg = attr_f64(root_attrs, &["Epsg_Code"]).and_then(|v| (v > 0.0 && v <= u32::MAX as f64).then_some(v as u32));
    let crs = epsg.map(CrsInfo::from_epsg).unwrap_or_default();

    // Combine valid (> 0 nm) VNIR and SWIR bands and sort ascending by wavelength.
    let mut combined: Vec<(f64, bool, usize)> = Vec::with_capacity(vnir_wl.len() + swir_wl.len());
    for (i, &w) in vnir_wl.iter().enumerate() {
        if w > 0.0 && w.is_finite() {
            combined.push((w, false, i));
        }
    }
    for (i, &w) in swir_wl.iter().enumerate() {
        if w > 0.0 && w.is_finite() {
            combined.push((w, true, i));
        }
    }
    combined.sort_by(|a, b| a.0.total_cmp(&b.0));

    let wavelengths_nm: Vec<f64> = if let Some(ref wl) = options.wavelengths {
        if wl.len() != combined.len() {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral(prisma): supplied {} wavelengths for {} valid combined bands",
                wl.len(),
                combined.len()
            )));
        }
        wl.clone()
    } else {
        combined.iter().map(|(w, _, _)| *w).collect()
    };
    let band_map: Vec<(bool, usize)> = combined.iter().map(|&(_, is_swir, idx)| (is_swir, idx)).collect();
    let n_bands = band_map.len();
    let fwhm_nm = super::validate_fwhm("prisma", options.fwhm.as_deref(), n_bands)?;

    let x_res = (lr_e - ul_e) / (cols as f64);
    let y_res = (lr_n - ul_n) / (rows as f64);
    let geo_transform = [ul_e, x_res, 0.0, ul_n, 0.0, y_res];

    Ok(SpectralCube {
        sensor: Sensor::Prisma,
        variable: "reflectance".into(),
        rows,
        cols,
        wavelengths_nm,
        fwhm_nm,
        good_wavelengths: None,
        band_indices: (0..n_bands).collect(),
        georef: Georeferencing::Grid { crs, geo_transform },
        orthorectified: false,
        // Matches HyperCoast (prisma.py), which masks scaled reflectance == -9999.0 rather than
        // raw uint16 == 0 (so dark valid pixels when L2ScaleMin == 0 are preserved).
        nodata: Some(-9999.0),
        attributes: root_attrs.clone(),
        source: CubeSource::Prisma { vnir, swir, vnir_min, vnir_max, swir_min, swir_max, fill_value: -9999.0, band_map, window: None },
    })
}
