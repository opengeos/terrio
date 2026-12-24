// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Internal adapter isolating `terrio` types from `savvy` FFI wrappers.

use savvy::{OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRealSexp, OwnedStringSexp, Sexp};
use terrio::{
    BandMetadata, DataType, RasterDataset,
    crs::{AxisInfo, SpatialRef},
    formats::{RasterDriver, VectorDriver},
    raster::RasterData,
};

pub fn to_err(e: impl std::fmt::Display) -> savvy::Error {
    savvy::Error::new(e.to_string())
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

/// A raster of `values` (band after band, row after row). NaN, which R's `NA` is too, marks a missing
/// cell. These take `nodata`, or without one the default of the type.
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
    let dt =
        if data_type_str.trim().is_empty() { DataType::F64 } else { terrio::ops::parse_data_type(data_type_str.trim()).map_err(to_err)? };
    let int_bounds = int_dtype_bounds(dt);
    let has_missing = values.iter().any(|v| v.is_nan());
    let default = (nodata.is_none() && has_missing).then(|| default_nodata_for(dt));
    let declared = default.or_else(|| terrio::declared_nodata(nodata, dt));
    if let (true, None, Some(nd)) = (has_missing, declared, nodata) {
        return Err(savvy::Error::new(format!(
            "Missing (`NA`) cells need a nodata value, and '{}' cannot hold `nodata = {nd}`: pass a value it holds",
            dt.as_str()
        )));
    }

    let mut clean_vals = Vec::with_capacity(values.len());
    for &v in values {
        if v.is_nan() {
            clean_vals.push(declared.unwrap_or(v));
        } else if let Some((lo, hi)) = int_bounds {
            let rv = v.round();
            if !int_value_in_range(dt, rv) {
                return Err(savvy::Error::new(format!(
                    "Pixel value {v} is outside the representable range [{lo}, {hi}] of '{}'",
                    dt.as_str()
                )));
            }
            if default == Some(rv) {
                return Err(savvy::Error::new(format!(
                    "Raster of type '{}' contains both missing (`NA`) cells and valid value {rv}; supply an explicit unused `nodata` value",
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

    let srs = parse_srs_opt(crs)?.unwrap_or_default();
    let data = RasterData::from_f64_vec(dt, clean_vals);
    let mut ds = terrio::dataset_from_array(data, bands, rows, cols, gt, &srs, declared).map_err(to_err)?;
    ds.band_metadata =
        (0..bands).map(|i| BandMetadata { description: names.get(i).cloned().filter(|s| !s.is_empty()), ..Default::default() }).collect();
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
