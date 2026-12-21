// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Internal adapter isolating `terrio` types from `savvy` FFI wrappers.

use savvy::{OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRealSexp, OwnedStringSexp, Sexp};
use terrio::{
    BandMetadata, DataType, Raster, RasterConfig, RasterDataset,
    crs::{AxisInfo, SpatialRef},
    formats::{RasterDriver, VectorDriver},
    raster::{CrsInfo, RasterData},
};

pub fn to_err(e: impl std::fmt::Display) -> savvy::Error {
    savvy::Error::new(redact_diagnostic_text(&e.to_string()))
}

pub(crate) fn redact_diagnostic_text(text: &str) -> String {
    let vsi_redacted = redact_embedded_vsi_tokens(text);
    terrio::vsi::redact_diagnostic_location(&vsi_redacted).into_owned()
}

fn redact_embedded_vsi_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(rel) = text[i..].find("/vsi") {
        let start = i + rel;
        // Require `/vsi<driver>/` where `<driver>` is non-empty `[a-z0-9_]+`.
        let after_vsi = &text[start + 4..];
        let driver_len = after_vsi.bytes().take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_').count();
        if driver_len == 0 || !after_vsi[driver_len..].starts_with('/') {
            out.push_str(&text[i..start + 4]);
            i = start + 4;
            continue;
        }
        out.push_str(&text[i..start]);
        let token_end_rel = text[start..].find(|c: char| c == '"' || c == '\'' || c.is_whitespace()).unwrap_or(text.len() - start);
        let token = &text[start..start + token_end_rel];
        if let Some(q_pos) = token.find(['?', '#']) {
            let sep = &token[q_pos..q_pos + 1];
            out.push_str(&token[..q_pos]);
            out.push_str(sep);
            out.push_str("<redacted>");
        } else {
            out.push_str(token);
        }
        i = start + token_end_rel;
    }
    out.push_str(&text[i..]);
    out
}

// Driver names are resolved by core, which accepts GDAL's names and aliases; an empty name
// lets the writer choose from the path.
pub fn parse_raster_driver(name: &str) -> savvy::Result<Option<RasterDriver>> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(None);
    }
    RasterDriver::from_name(name).map(Some).ok_or_else(|| savvy::Error::new(format!("Unsupported raster driver: '{name}'")))
}

pub fn parse_vector_driver(name: &str) -> savvy::Result<Option<VectorDriver>> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(None);
    }
    VectorDriver::from_name(name).map(Some).ok_or_else(|| savvy::Error::new(format!("Unsupported vector driver: '{name}'")))
}

// Convert core `(min_x, min_y, max_x, max_y)` bounds to R's `[xmin, xmax, ymin, ymax]` order.
pub(crate) fn extent_to_r(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> [f64; 4] {
    [min_x, max_x, min_y, max_y]
}

// An R character scalar; a missing value is `""`, the convention for empty strings in the CRS list.
fn str_scalar(v: Option<&str>) -> savvy::Result<OwnedStringSexp> {
    let mut s = OwnedStringSexp::new(1)?;
    s.set_elt(0, v.unwrap_or(""))?;
    Ok(s)
}

fn int_scalar(v: Option<u32>) -> savvy::Result<OwnedIntegerSexp> {
    let mut s = OwnedIntegerSexp::new(1)?;
    match v {
        Some(code) => s.set_elt(0, code as i32)?,
        None => s.set_na(0)?,
    }
    Ok(s)
}

fn bool_scalar(v: bool) -> savvy::Result<OwnedLogicalSexp> {
    let mut s = OwnedLogicalSexp::new(1)?;
    s.set_elt(0, v)?;
    Ok(s)
}

// The axes as a `data.frame` with one row per axis.
fn axes_to_data_frame(axes: &[AxisInfo]) -> savvy::Result<OwnedListSexp> {
    let n = axes.len();
    let mut df = OwnedListSexp::new(5, true)?;
    let text_column = |get: fn(&AxisInfo) -> &str| -> savvy::Result<OwnedStringSexp> {
        let mut col = OwnedStringSexp::new(n)?;
        for (j, a) in axes.iter().enumerate() {
            col.set_elt(j, get(a))?;
        }
        Ok(col)
    };
    df.set_name_and_value(0, "name", text_column(|a| &a.name)?)?;
    df.set_name_and_value(1, "abbrev", text_column(|a| &a.abbrev)?)?;
    df.set_name_and_value(2, "direction", text_column(|a| &a.direction)?)?;
    df.set_name_and_value(3, "unit_name", text_column(|a| &a.unit_name)?)?;
    let mut factor = OwnedRealSexp::new(n)?;
    for (j, a) in axes.iter().enumerate() {
        factor.set_elt(j, a.unit_conversion_factor)?;
    }
    df.set_name_and_value(4, "unit_conversion_factor", factor)?;
    let mut rows = OwnedIntegerSexp::new(n)?;
    for j in 0..n {
        rows.set_elt(j, j as i32 + 1)?;
    }
    df.set_attrib("row.names", rows.into())?;
    df.set_class(["data.frame"])?;
    Ok(df)
}

pub fn srs_to_sexp(srs: &SpatialRef, definition: Option<&str>) -> savvy::Result<Sexp> {
    let c = srs.summary(definition);
    let mut out = OwnedListSexp::new(10, true)?;
    out.set_name_and_value(0, "name", str_scalar(c.name.as_deref())?)?;
    out.set_name_and_value(1, "wkt", str_scalar(c.wkt.as_deref())?)?;
    // R reports the computed PROJ string, unlike `crs_info`, which reports only the stored one.
    out.set_name_and_value(2, "proj4", str_scalar(srs.to_proj4().as_deref())?)?;
    out.set_name_and_value(3, "projjson", str_scalar(c.projjson.as_deref())?)?;
    out.set_name_and_value(4, "epsg", int_scalar(c.epsg)?)?;
    out.set_name_and_value(5, "esri", int_scalar(c.esri)?)?;
    let mut authority = OwnedStringSexp::new(if c.authority.is_some() { 2 } else { 1 })?;
    match c.authority {
        Some((name, code)) => {
            authority.set_elt(0, name)?;
            authority.set_elt(1, &code.to_string())?;
        }
        None => authority.set_na(0)?,
    }
    out.set_name_and_value(6, "authority", authority)?;
    out.set_name_and_value(7, "is_geographic", bool_scalar(c.is_geographic)?)?;
    out.set_name_and_value(8, "axes", axes_to_data_frame(&c.axes)?)?;
    out.set_name_and_value(9, "is_empty", bool_scalar(c.is_unknown)?)?;
    Ok(out.into())
}

pub fn parse_srs_opt(crs: &str) -> savvy::Result<Option<SpatialRef>> {
    let trimmed = crs.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    SpatialRef::parse(trimmed).map(Some).map_err(to_err)
}

// Representable per-DataType default nodata value (`NaN` for float, type extrema for integer).
pub fn default_nodata_for(dt: DataType) -> f64 {
    match dt {
        DataType::F32 | DataType::F64 => f64::NAN,
        DataType::U8 => f64::from(u8::MAX),
        DataType::U16 => f64::from(u16::MAX),
        DataType::U32 => f64::from(u32::MAX),
        DataType::U64 => (1u64 << 53) as f64,
        DataType::I8 => f64::from(i8::MIN),
        DataType::I16 => f64::from(i16::MIN),
        DataType::I32 => f64::from(i32::MIN),
        DataType::I64 => -((1i64 << 53) as f64),
    }
}

pub fn is_float_dtype(dt: DataType) -> bool {
    matches!(dt, DataType::F32 | DataType::F64)
}

pub fn int_dtype_bounds(dt: DataType) -> Option<(f64, f64)> {
    match dt {
        DataType::U8 => Some((0.0, f64::from(u8::MAX))),
        DataType::I8 => Some((f64::from(i8::MIN), f64::from(i8::MAX))),
        DataType::U16 => Some((0.0, f64::from(u16::MAX))),
        DataType::I16 => Some((f64::from(i16::MIN), f64::from(i16::MAX))),
        DataType::U32 => Some((0.0, f64::from(u32::MAX))),
        DataType::I32 => Some((f64::from(i32::MIN), f64::from(i32::MAX))),
        DataType::U64 => Some((0.0, u64::MAX as f64)),
        DataType::I64 => Some((i64::MIN as f64, i64::MAX as f64)),
        _ => None,
    }
}

pub fn int_value_in_range(dt: DataType, v: f64) -> bool {
    if !v.is_finite() {
        return false;
    }
    match dt {
        // 2^64 and 2^63 round up in IEEE-754 binary64; upper bound MUST be exclusive.
        DataType::U64 => (0.0..18_446_744_073_709_551_616.0).contains(&v),
        DataType::I64 => ((i64::MIN as f64)..9_223_372_036_854_775_808.0).contains(&v),
        _ => int_dtype_bounds(dt).is_some_and(|(lo, hi)| v >= lo && v <= hi),
    }
}

pub fn validate_nodata_for(dt: DataType, nd: f64) -> savvy::Result<()> {
    if is_float_dtype(dt) {
        if dt == DataType::F32 && nd.is_finite() && !(nd as f32).is_finite() {
            return Err(savvy::Error::new(format!("`nodata` ({nd}) exceeds finite Float32 range")));
        }
        return Ok(());
    }
    if !nd.is_finite() || nd.fract() != 0.0 {
        return Err(savvy::Error::new(format!(
            "Integer raster type '{}' requires a finite integral `nodata` sentinel (got {nd})",
            dt.as_str()
        )));
    }
    if !int_value_in_range(dt, nd) {
        let (lo, hi) = int_dtype_bounds(dt).unwrap_or((0.0, 0.0));
        return Err(savvy::Error::new(format!("`nodata` ({nd}) is outside the representable range [{lo}, {hi}] of '{}'", dt.as_str())));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn dataset_from_values(
    values: &[f64],
    rows: usize,
    cols: usize,
    bands: usize,
    gt: [f64; 6],
    crs: &str,
    nodata: Option<f64>,
    names: &[String],
    data_type_str: &str,
) -> savvy::Result<RasterDataset> {
    if rows == 0 || cols == 0 || bands == 0 {
        return Err(savvy::Error::new("Raster dimensions (rows, cols, bands) must all be >= 1"));
    }
    let expected =
        rows.checked_mul(cols).and_then(|rc| rc.checked_mul(bands)).ok_or_else(|| savvy::Error::new("Raster dimensions overflow usize"))?;
    if values.len() != expected {
        return Err(savvy::Error::new(format!("Expected {expected} pixel values for ({rows} x {cols} x {bands}), got {}", values.len())));
    }

    let dt =
        if data_type_str.trim().is_empty() { DataType::F64 } else { terrio::ops::parse_data_type(data_type_str.trim()).map_err(to_err)? };

    let has_missing = values.iter().any(|v| v.is_nan());
    let has_nodata = nodata.is_some() || has_missing;
    let nd_val = match nodata {
        Some(nd) => {
            validate_nodata_for(dt, nd)?;
            nd
        }
        None if has_missing => default_nodata_for(dt),
        None => 0.0,
    };

    let int_bounds = int_dtype_bounds(dt);
    let auto_int_sentinel = nodata.is_none() && has_missing && int_bounds.is_some();

    let mut clean_vals = Vec::with_capacity(values.len());
    for &v in values {
        if v.is_nan() {
            clean_vals.push(nd_val);
        } else if let Some((lo, hi)) = int_bounds {
            let rv = v.round();
            if !int_value_in_range(dt, rv) {
                return Err(savvy::Error::new(format!(
                    "Pixel value {v} is outside the representable range [{lo}, {hi}] of '{}'",
                    dt.as_str()
                )));
            }
            if auto_int_sentinel && rv == nd_val {
                return Err(savvy::Error::new(format!(
                    "Raster of type '{}' contains both missing (`NA`) cells and valid value {nd_val}; supply an explicit unused `nodata` value",
                    dt.as_str()
                )));
            }
            clean_vals.push(rv);
        } else {
            if dt == DataType::F32 && v.is_finite() && !(v as f32).is_finite() {
                return Err(savvy::Error::new(format!("Pixel value {v} is outside the finite range of 'float32'")));
            }
            clean_vals.push(v);
        }
    }

    let crs_info = match parse_srs_opt(crs)? {
        Some(srs) => srs.to_crs_info(),
        None => CrsInfo::new(),
    };

    let x_min = gt[0].min(gt[0] + cols as f64 * gt[1] + rows as f64 * gt[2]);
    let y_min = gt[3].min(gt[3] + cols as f64 * gt[4] + rows as f64 * gt[5]);

    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        x_min,
        y_min,
        cell_size: gt[1].hypot(gt[4]),
        cell_size_y: Some(gt[2].hypot(gt[5])),
        nodata: nd_val,
        data_type: dt,
        crs: crs_info,
        metadata: Vec::new(),
    };

    let rdata = RasterData::from_f64_vec(dt, clean_vals);
    let raster = Raster::from_data_native(cfg, rdata).map_err(to_err)?;
    let mut ds = RasterDataset::new(raster, has_nodata);
    ds.set_geo_transform(gt);
    ds.band_nodata = vec![if has_nodata { Some(nd_val) } else { None }; bands];
    ds.band_metadata = (0..bands)
        .map(|i| BandMetadata {
            description: names.get(i).cloned().filter(|s| !s.is_empty()),
            scale: None,
            offset: None,
            unit: None,
            color_interp: None,
            color_association: None,
            items: Vec::new(),
            color_table: Vec::new(),
            categories: Vec::new(),
            rat: None,
        })
        .collect();
    Ok(ds)
}

// Convert `f64` pixels from `terrio::read_window_f64` (which already classifies per-band
// nodata and dataset masks to `NaN`) into an R `REALSXP` with `NA_real_`.
pub fn nan_vec_to_real_sxp(vals: &[f64]) -> savvy::Result<Sexp> {
    let mut out = OwnedRealSexp::new(vals.len())?;
    for (i, &v) in vals.iter().enumerate() {
        if v.is_nan() {
            out.set_na(i)?;
        } else {
            out.set_elt(i, v)?;
        }
    }
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::redact_diagnostic_text;

    #[test]
    fn redacts_urls_and_embedded_vsi_selectors() {
        let url = "https://alice:SECRET@example.com/a.tif?token=XYZ#frag";
        let redacted_url = redact_diagnostic_text(url);
        assert!(!redacted_url.contains("SECRET"));
        assert!(!redacted_url.contains("XYZ"));
        assert!(!redacted_url.contains("frag"));

        let zarr_sig = r#"ZARR:"/vsiaz/container/cube.zarr?sig=SECRET_ZARR_XYZ":/arr"#;
        assert_eq!(redact_diagnostic_text(zarr_sig), r#"ZARR:"/vsiaz/container/cube.zarr?<redacted>":/arr"#);

        let zarr_custom = r#"ZARR:"/vsiaz/container/cube.zarr?custom=SECRET_ZARR_XYZ":/arr"#;
        assert_eq!(redact_diagnostic_text(zarr_custom), r#"ZARR:"/vsiaz/container/cube.zarr?<redacted>":/arr"#);

        assert_eq!(redact_diagnostic_text("/tmp/what?design.tif"), "/tmp/what?design.tif");
    }
}
