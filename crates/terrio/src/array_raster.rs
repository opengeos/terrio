// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Rasters built from arrays in memory, as the language bindings build them.

use crate::cog::nodata_for_data_type;
use crate::crs::SpatialRef;
use crate::raster::{DataType, RasterConfig, RasterData};
use crate::{Error, RasterDataset, Result};

/// The value halfway from the largest Float32 to 2^128, which GDAL 3.13.3 takes as that Float32.
const PAST_F32_MAX: f64 = 3.402_823_567_797_336_6e38;

/// The nodata value to declare for pixels of `dt`: `nodata` as the type holds it (the nearest
/// Float32), else `None`, with a warning (the policy of [`dataset_from_array`]).
pub fn declared_nodata(nodata: Option<f64>, dt: DataType) -> Option<f64> {
    let value = nodata?;
    let held = match dt {
        // `PAST_F32_MAX` itself would round to infinity.
        DataType::F32 if value.abs() <= PAST_F32_MAX => Some(f64::from((value as f32).clamp(f32::MIN, f32::MAX))),
        // 2^64 and 2^63 stand for the largest integers, which they are cast to: no `f64` is nearer.
        DataType::U64 if value == u64::MAX as f64 => Some(value),
        DataType::I64 if value == i64::MAX as f64 => Some(value),
        _ => nodata_for_data_type(value, dt),
    };
    if held.is_none() {
        crate::warnings::warn(format!("nodata value {value} cannot be held by {} pixels; the raster has no nodata value", dt.as_str()));
    }
    held
}

/// A raster of `data`, `bands` bands of `rows` by `cols` pixels (band after band, row after row),
/// with the GDAL-style geotransform `geo_transform`.
///
/// The nodata policy of rasters built from arrays in memory:
///
/// - Nodata is declared only when `nodata` is given. No default value is declared. (The R package
///   gives one itself when an array has missing cells, which are `NA` and NaN there.)
/// - NaN in float data is a pixel value. It is nodata only when `nodata` is NaN.
/// - A nodata value the data type cannot hold gives a warning (see [`crate::warnings::take`]), and
///   the raster has no nodata value: integers are not clamped, wrapped or rounded. The largest
///   UInt64 and Int64 are given as 2^64 and 2^63, the nearest `f64`, and match only that integer.
/// - On Float32 the nearest Float32 is declared, since that is what the pixels hold: 0.1 becomes
///   0.10000000149011612. A value just past the largest Float32, up to `3.4028235677973366e38` (or
///   past the lowest), becomes that Float32. GeoTIFFs written by GDAL 3.13.3 store the same values.
///
/// `gdal_translate -a_nodata` of GDAL 3.13.3 likewise warns and declares nothing, but it
/// turns a Float32 nodata of `1e40` into infinity, takes -1 on UInt64 as the largest UInt64, and
/// stores 64-bit integer nodata exactly, where terrio's is an `f64`.
///
/// ```
/// use terrio::{crs::SpatialRef, dataset_from_array, raster::RasterData};
///
/// let transform = [500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0];
/// let srs = SpatialRef::from_epsg(32610)?;
/// let pixels = RasterData::F32(vec![f32::NAN, -9999.0]);
/// let raster = dataset_from_array(pixels, 1, 1, 2, transform, &srs, Some(-9999.0))?;
/// assert_eq!(raster.nodata(), Some(-9999.0));
///
/// // Byte pixels cannot be -9999: a warning, and no nodata value.
/// let raster = dataset_from_array(RasterData::U8(vec![1, 2]), 1, 1, 2, transform, &srs, Some(-9999.0))?;
/// assert_eq!(raster.nodata(), None);
/// assert_eq!(terrio::warnings::take().len(), 1);
/// # Ok::<(), terrio::Error>(())
/// ```
///
/// # Errors
///
/// When a size is zero, the length of `data` is not `bands × rows × cols` or that overflows, or
/// `geo_transform` is not finite and invertible.
pub fn dataset_from_array(
    data: RasterData,
    bands: usize,
    rows: usize,
    cols: usize,
    geo_transform: [f64; 6],
    srs: &SpatialRef,
    nodata: Option<f64>,
) -> Result<RasterDataset> {
    if bands == 0 || rows == 0 || cols == 0 {
        return Err(Error::InvalidArgument("the array is empty".into()));
    }
    let len = bands.checked_mul(rows).and_then(|n| n.checked_mul(cols));
    let len = len.ok_or_else(|| Error::InvalidArgument(format!("{bands} x {rows} x {cols} pixels overflow")))?;
    if data.len() != len {
        let message = format!("the array has {} values, not the {len} of {bands} x {rows} x {cols}", data.len());
        return Err(Error::InvalidArgument(message));
    }
    let g = &geo_transform;
    if !g.iter().all(|v| v.is_finite()) || g[1] * g[5] - g[2] * g[4] == 0.0 {
        return Err(Error::InvalidArgument("the transform is not invertible".into()));
    }
    let nodata = declared_nodata(nodata, data.data_type());
    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        // Every raster carries a value: a placeholder when `RasterDataset::has_nodata` is false.
        nodata: nodata.unwrap_or(-9999.0),
        data_type: data.data_type(),
        crs: srs.to_crs_info(),
        ..Default::default()
    };
    let mut ds = RasterDataset::new(crate::raster_from_data(cfg, data)?, nodata.is_some());
    ds.set_geo_transform(geo_transform);
    Ok(ds)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GT: [f64; 6] = [10.0, 2.0, 0.0, 50.0, 0.0, -2.0];

    fn build(data: RasterData, gt: [f64; 6], nodata: Option<f64>) -> RasterDataset {
        let n = data.len();
        dataset_from_array(data, 1, 1, n, gt, &SpatialRef::default(), nodata).unwrap()
    }

    /// `value` is kept, as the type holds it, without a warning, or dropped with one naming it and the type.
    fn check(value: f64, dt: DataType, kept: bool) {
        let _ = crate::warnings::take();
        let got = declared_nodata(Some(value), dt);
        let warnings = crate::warnings::take();
        if kept {
            let held = if dt == DataType::F32 { f64::from(value as f32) } else { value };
            assert_eq!(got.map(f64::to_bits), Some(held.to_bits()), "{value} on {dt:?}");
            assert!(warnings.is_empty(), "{value} on {dt:?}: {warnings:?}");
        } else {
            assert_eq!(got, None, "{value} on {dt:?}");
            let expected = format!("nodata value {value} cannot be held by {} pixels; the raster has no nodata value", dt.as_str());
            assert_eq!(warnings, [expected]);
        }
    }

    #[test]
    fn integer_types_take_only_the_integers_they_hold() {
        use DataType::*;
        let limits = [
            (U8, 0.0, 255.0),
            (I8, -128.0, 127.0),
            (U16, 0.0, 65_535.0),
            (I16, -32_768.0, 32_767.0),
            (U32, 0.0, 4_294_967_295.0),
            (I32, -2_147_483_648.0, 2_147_483_647.0),
        ];
        for (dt, min, max) in limits {
            for (value, kept) in [(min, true), (max, true), (min - 1.0, false), (max + 1.0, false)] {
                check(value, dt, kept);
            }
        }
        // 64-bit: 2^64 and 2^63 stand for u64::MAX and i64::MAX; the next f64 up is rejected.
        let (two63, two64) = (9_223_372_036_854_775_808.0, 18_446_744_073_709_551_616.0);
        check(0.0, U64, true);
        check(-1.0, U64, false);
        check(f64::next_down(two64), U64, true);
        check(two64, U64, true);
        check(f64::next_up(two64), U64, false);
        check(-two63, I64, true);
        check(f64::next_down(-two63), I64, false);
        check(f64::next_down(two63), I64, true);
        check(two63, I64, true);
        check(f64::next_up(two63), I64, false);
        for dt in [U8, I8, U16, I16, U32, I32, U64, I64] {
            for value in [1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                check(value, dt, false);
            }
        }
    }

    #[test]
    fn float_types_take_what_rounds_to_a_value_they_hold() {
        for value in [0.1, -9999.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            check(value, DataType::F32, true);
        }
        check(1e40, DataType::F32, false);
        check(-1e40, DataType::F32, false);
        check(1e40, DataType::F64, true);
        check(3.4028235677973366e38, DataType::F64, true);
        check(3.4028236e38, DataType::F32, false);
        check(f64::NAN, DataType::F64, true);
        assert_eq!(declared_nodata(None, DataType::U8), None);
    }

    /// As GDAL 3.13.3 stores these values in a Float32 GeoTIFF.
    #[test]
    fn a_float32_nodata_value_is_the_nearest_float32_and_masks_it() {
        let _ = crate::warnings::take();
        for (value, held) in [(0.1, 0.1), (9999.9, 9999.9), (3.4028235e38, f32::MAX), (3.4028235677973366e38, f32::MAX)] {
            for (value, held) in [(value, held), (-value, -held)] {
                let ds = build(RasterData::F32(vec![held, 1.0]), GT, Some(value));
                assert_eq!(ds.nodata(), Some(f64::from(held)), "{value}");
                let read = ds.read_window_f64(crate::Window::full(2, 1), &Default::default()).unwrap();
                assert!(read[0].is_nan() && read[1] == 1.0, "{value}: {read:?}");
            }
        }
        assert!(crate::warnings::take().is_empty());
    }

    #[test]
    fn unset_nodata_is_not_declared_and_pixels_are_kept() {
        let ds = build(RasterData::F32(vec![f32::NAN, -9999.0]), GT, None);
        assert_eq!(ds.nodata(), None);
        assert_eq!(ds.raster.nodata, -9999.0);
        assert!(ds.raster.data.get_f64(0).is_nan());
        assert_eq!(ds.raster.data.get_f64(1), -9999.0);
    }

    #[test]
    fn nodata_is_declared_or_left_out() {
        assert_eq!(build(RasterData::F64(vec![0.0]), GT, Some(0.1)).nodata(), Some(0.1));
        assert!(build(RasterData::F32(vec![0.0]), GT, Some(f64::NAN)).nodata().is_some_and(f64::is_nan));
        let _ = crate::warnings::take();
        let ds = build(RasterData::U8(vec![1]), GT, Some(1.5));
        assert_eq!(crate::warnings::take().len(), 1);
        assert_eq!(ds.nodata(), None);
        assert_eq!(ds.raster.nodata, -9999.0);
    }

    #[test]
    fn the_largest_64_bit_integers_are_nodata_values() {
        let _ = crate::warnings::take();
        let unsigned = build(RasterData::U64(vec![u64::MAX, u64::MAX - 1]), GT, Some(u64::MAX as f64));
        let signed = build(RasterData::I64(vec![i64::MAX, i64::MAX - 1]), GT, Some(i64::MAX as f64));
        for ds in [unsigned, signed] {
            let read = ds.read_window_f64(crate::Window::full(2, 1), &Default::default()).unwrap();
            assert!(read[0].is_nan() && !read[1].is_nan(), "{read:?}");
        }
        assert!(crate::warnings::take().is_empty());
        assert_eq!(declared_nodata(Some(u64::MAX as f64), DataType::I64), None);
    }

    #[test]
    fn bands_and_transforms_are_kept() {
        let srs = SpatialRef::default();
        let south_up = [10.0, 2.0, 0.0, 50.0, 0.0, 2.0];
        let rotated = [10.0, 2.0, 0.5, 50.0, 0.5, -2.0];
        // Rotated with pixels of 1e-8 degrees: the determinant is far below any absolute limit.
        let tiny = [10.0, 1e-8, 1e-9, 50.0, 1e-9, -1e-8];
        // Nearly singular, which GDAL would not invert: `terrio.rio` writes such a transform.
        let sheared = [0.0, 1.0, 1.0, 0.0, 1.0, 1.0 + 1e-11];
        for gt in [GT, south_up, rotated, tiny, sheared] {
            let ds = dataset_from_array(RasterData::I16(vec![0; 12]), 2, 2, 3, gt, &srs, None).unwrap();
            assert_eq!((ds.raster.bands, ds.raster.rows, ds.raster.cols), (2, 2, 3));
            assert_eq!(ds.geo_transform(), gt);
            assert_eq!(ds.geotransform_present, Some(true));
        }
    }

    #[test]
    fn bad_shapes_and_transforms_are_refused() {
        let refusal = |bands, rows, cols, gt| {
            let data = RasterData::U8(vec![0; 4]);
            dataset_from_array(data, bands, rows, cols, gt, &SpatialRef::default(), None).map(|_| ()).unwrap_err().to_string()
        };
        for (bands, rows, cols) in [(0, 2, 2), (1, 0, 2), (1, 2, 0)] {
            assert!(refusal(bands, rows, cols, GT).contains("the array is empty"));
        }
        assert!(refusal(1, 2, 3, GT).contains("4 values"));
        assert!(refusal(2, usize::MAX, 2, GT).contains("overflow"));
        let mut bad = vec![[0.0, 0.0, 0.0, 0.0, 0.0, -1.0], [0.0, 1.0, 0.0, 0.0, 0.0, 0.0], [0.0, 1.0, 1.0, 0.0, 1.0, 1.0]];
        for i in 0..6 {
            for value in [f64::NAN, f64::INFINITY] {
                let mut gt = GT;
                gt[i] = value;
                bad.push(gt);
            }
        }
        for gt in bad {
            assert!(refusal(1, 2, 2, gt).contains("the transform is not invertible"), "{gt:?}");
        }
    }
}
