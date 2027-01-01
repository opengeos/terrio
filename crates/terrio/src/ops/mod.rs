// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdal_priv.h
//     alg/gdalwarpkernel.cpp
//     ogr/ogr_srs_api / ogrct.cpp
// No code is translated from these sources.

//! GDAL-style processing operations: [`translate`] (`gdal_translate`), [`warp`] (`gdalwarp`),
//! [`mosaic`] (`gdalbuildvrt` and `gdal_merge.py`), [`vrt`] (GDAL's virtual raster format),
//! [`rasterize`] (`gdal_rasterize`), [`polygonize`] (`gdal_polygonize`), [`dem`] (`gdaldem`),
//! [`calc`] (`gdal_calc.py`), [`proximity`] (`gdal_proximity.py`), [`sieve`] (`gdal_sieve.py`),
//! [`geometry`] (centroids, singleparts and vertices), [`footprint`], [`sample`], and the vector
//! filtering of `ogr2ogr` ([`vector_filter`], [`sql`]).
//! [`topology`] provides planar buffers, polygon overlay/dissolve, validity, repair and cleanup.
//! [`vector_geom`] simplifies, segmentizes, builds hulls, swaps axes, changes geometry types,
//! combines and spatially sorts vector features (GDAL's `gdal vector` commands of those names),
//! with the algorithms of [`simplify`], [`simplify_dp`] (Douglas-Peucker, also directly on WKB) and
//! [`hull`].
//! [`neighbors`] computes focal statistics (`gdal raster neighbors`), [`nearblack`] cleans image
//! collars (`nearblack`, `gdal raster clean-collar`) and [`enhance`] applies lookup-table
//! contrast enhancement (`gdalenhance`).
//! [`contour`] generates elevation lines and [`zonal`] summarizes raster bands within polygons.
//!
//! ```no_run
//! use terrio::ops::{calc, dem};
//!
//! let dem = terrio::open_raster("dem.tif")?;
//! let slope = dem::slope_map(&dem, &dem::DemOptions { scale: Some(111_120.0), ..Default::default() })?;
//! // gdal_calc.py's `--calc="A * (A > 1500)"`.
//! let inputs = [calc::CalcInput { name: "A".into(), ds: &dem, band: 1 }];
//! let high = calc::calc(&inputs, &calc::CalcOptions { calc: vec!["A * (A > 1500)".into()], ..Default::default() })?;
//! terrio::write_raster_dataset(&high, "high.tif", &Default::default())?;
//! # Ok::<(), terrio::Error>(())
//! ```
//!
//! Pixel coordinates follow GDAL's convention: pixel `(col, row)` covers `[col, col + 1)` ×
//! `[row, row + 1)` and its centre is at `(col + 0.5, row + 0.5)`. Geotransforms are GDAL's
//! `[x_origin, pixel_width, 0, y_origin, 0, -pixel_height]`.

pub mod as_features;
pub mod blend;
pub mod calc;
pub mod compare;
pub mod concat;
pub mod contour;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod coverage;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod coverage_clean;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod coverage_simplify;
pub mod create;
pub mod dem;
pub mod edit;
pub mod enhance;
pub mod fill_nodata;
pub mod footprint;
pub mod gcp;
pub mod geolocation;
pub mod geometry;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod hull;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod interpolate_na;
#[cfg(feature = "vector-ops")]
pub(crate) mod jts_cdt;
#[cfg(feature = "vector-ops")]
pub(crate) mod jts_delaunay;
pub mod lineref;
pub mod make_point;
pub mod mosaic;
pub mod nearblack;
pub mod neighbors;
pub mod overview;
pub(crate) mod overview_kernel;
pub mod palette;
pub mod pansharpen;
pub mod partition;

pub mod pixel;
pub mod pixel_info;
pub mod polygonize;
pub mod proximity;
pub mod raster_clip;
pub mod raster_publication;
pub mod raster_retile;
pub mod raster_tile;
pub mod rasterio;
pub mod rasterize;
pub mod render;
pub(crate) mod rle_ccl;
pub mod rpc;
pub mod sample;
pub mod sieve;
pub mod simplify;
pub mod simplify_dp;
pub mod sql;
pub(crate) mod strips;
pub(crate) mod strtree;
pub mod tile_index;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod topology;
pub mod translate;
pub mod update;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod vector_clip;
pub mod vector_edit;
pub mod vector_filter;
pub mod vector_geom;
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod vector_grid;
pub mod vector_schema;
pub mod viewshed;
pub mod vrt;
pub mod warp;
pub(crate) mod window;
pub mod xyz;
pub mod zonal;
pub mod zonal_cube;

use crate::crs::SpatialRef;
use crate::raster::RasterData;
use crate::raster::{CrsInfo, DataType, Raster, RasterConfig};
use crate::{Error, RasterDataset, Result};

/// A resampling method, named as GDAL names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Resampling {
    /// Nearest neighbour.
    #[default]
    Nearest,
    /// Bilinear interpolation (2×2 kernel).
    Bilinear,
    /// Cubic convolution (Keys, a = -0.5; 4×4 kernel).
    Cubic,
    /// Cubic B-spline (4×4 kernel).
    CubicSpline,
    /// Lanczos windowed sinc (6×6 kernel).
    Lanczos,
    /// Average of the contributing pixels, weighted by their coverage.
    Average,
    /// Root mean square of the contributing pixels.
    Rms,
    /// Most frequent value of the contributing pixels.
    Mode,
    /// Minimum of the contributing pixels.
    Min,
    /// Maximum of the contributing pixels.
    Max,
    /// Median of the contributing pixels.
    Med,
    /// First quartile of the contributing pixels.
    Q1,
    /// Third quartile of the contributing pixels.
    Q3,
    /// Sum of the contributing pixels, each weighted by the share of its area inside the output
    /// pixel.
    Sum,
}

impl Resampling {
    /// Parses a method name: `near`/`nearest`, `bilinear`, `cubic`, `cubicspline`, `lanczos`,
    /// `average`, `rms`, `mode`, `min`, `max`, `med`, `q1`, `q3`, `sum`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "near" | "nearest" => Self::Nearest,
            "bilinear" => Self::Bilinear,
            "cubic" => Self::Cubic,
            "cubicspline" => Self::CubicSpline,
            "lanczos" => Self::Lanczos,
            "average" => Self::Average,
            "rms" => Self::Rms,
            "mode" => Self::Mode,
            "min" => Self::Min,
            "max" => Self::Max,
            "med" => Self::Med,
            "q1" => Self::Q1,
            "q3" => Self::Q3,
            "sum" => Self::Sum,
            other => return Err(Error::InvalidArgument(format!("unknown resampling method '{other}'"))),
        })
    }

    /// GDAL's name for the method.
    pub fn name(self) -> &'static str {
        match self {
            Self::Nearest => "near",
            Self::Bilinear => "bilinear",
            Self::Cubic => "cubic",
            Self::CubicSpline => "cubicspline",
            Self::Lanczos => "lanczos",
            Self::Average => "average",
            Self::Rms => "rms",
            Self::Mode => "mode",
            Self::Min => "min",
            Self::Max => "max",
            Self::Med => "med",
            Self::Q1 => "q1",
            Self::Q3 => "q3",
            Self::Sum => "sum",
        }
    }

    /// The radius of the interpolation kernel, in pixels (0 for the area-based methods).
    pub(crate) fn radius(self) -> i32 {
        match self {
            Self::Bilinear => 1,
            Self::Cubic | Self::CubicSpline => 2,
            Self::Lanczos => 3,
            _ => 0,
        }
    }

    /// Whether the method combines all the source pixels a destination pixel covers.
    pub(crate) fn is_area_based(self) -> bool {
        matches!(self, Self::Average | Self::Rms | Self::Mode | Self::Min | Self::Max | Self::Med | Self::Q1 | Self::Q3 | Self::Sum)
    }

    /// The interpolation kernel's weight at distance `x` (in pixels), as GDAL computes it. Weights
    /// are normalized by their sum, so the B-spline's constant factor is left out.
    #[inline]
    pub(crate) fn weight(self, x: f64) -> f64 {
        match self {
            Self::Bilinear => {
                let a = x.abs();
                if a <= 1.0 { 1.0 - a } else { 0.0 }
            }
            Self::Cubic => {
                let a = x.abs();
                let x2 = x * x;
                if a <= 1.0 {
                    x2 * (1.5 * a - 2.5) + 1.0
                } else if a <= 2.0 {
                    x2 * (-0.5 * a + 2.5) - 4.0 * a + 2.0
                } else {
                    0.0
                }
            }
            Self::CubicSpline => {
                let (xp2, xp1, xm1) = (x + 2.0, x + 1.0, x - 1.0);
                if xp2 <= 0.0 {
                    return 0.0;
                }
                let mut v = xp2 * xp2 * xp2;
                if xp1 > 0.0 {
                    v += -4.0 * xp1 * xp1 * xp1;
                    if x > 0.0 {
                        v += 6.0 * x * x * x;
                        if xm1 > 0.0 {
                            v += -4.0 * xm1 * xm1 * xm1;
                        }
                    }
                }
                v
            }
            Self::Lanczos => {
                if x == 0.0 {
                    return 1.0;
                }
                if x.abs() > 3.0 {
                    return 0.0;
                }
                let pix = std::f64::consts::PI * x;
                let pix_over_r = pix / 3.0;
                let s = pix_over_r.sin();
                let s2 = s * s;
                (3.0 - 4.0 * s2) * s2 / (pix * pix_over_r)
            }
            _ => {
                if x.abs() < 0.5 {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

/// The file that a subdataset is in, by its name, when it names one.
pub(crate) fn subdataset_file(path: &std::path::Path) -> Option<&std::path::Path> {
    let (_, file, _) = vrt::subdataset_parts(path.to_str()?).ok()??;
    Some(std::path::Path::new(file))
}

/// [`same_file`], of the paths as they are: no name is taken for a subdataset's.
pub(crate) fn same_literal_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        return x.dev() == y.dev() && x.ino() == y.ino();
    }
    #[cfg(windows)]
    if ::same_file::is_same_file(a, b).unwrap_or(false) {
        return true;
    }
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Whether two paths are the same existing file, under any name: a symbolic link or a hard link
/// to it too (the same device and inode on Unix, the same volume and file index on Windows;
/// elsewhere, the same canonical path). The name of a subdataset (`HDF4_SDS:UNKNOWN:"a.hdf":0`,
/// `NETCDF:"a.nc":v`) stands for the file it is in as well as any literal file of that name. A
/// path that does not exist is not the same file as any.
pub fn same_file(a: impl AsRef<std::path::Path>, b: impl AsRef<std::path::Path>) -> bool {
    let (a, b) = (a.as_ref(), b.as_ref());
    let (fa, fb) = (subdataset_file(a), subdataset_file(b));
    same_literal_file(a, b)
        || fa.is_some_and(|fa| same_literal_file(fa, b))
        || fb.is_some_and(|fb| same_literal_file(a, fb))
        || matches!((fa, fb), (Some(fa), Some(fb)) if same_literal_file(fa, fb))
}

/// Whether writing `output` would overwrite any of `inputs` (the same file, a symlink or hard
/// link to it, or a path inside a directory input). Subdataset names (`HDF4_*`, `NETCDF`, `HDF5`,
/// `ZARR`, `GPKG`) are resolved to their containing file.
pub fn overwrites(output: &str, inputs: &[String]) -> bool {
    strips::overwrites(output, inputs)
}

/// Parses a GDAL data type name (`Byte`, `Int8`, `UInt16`, `Int16`, `UInt32`, `Int32`, `UInt64`,
/// `Int64`, `Float32`, `Float64`), also accepting terrio's names (`uint8`, `f32`...).
pub fn parse_data_type(s: &str) -> Result<DataType> {
    let dt = match s.to_ascii_lowercase().as_str() {
        "byte" | "uint8" => Some(DataType::U8),
        other => DataType::from_str(other),
    };
    dt.ok_or_else(|| Error::InvalidArgument(format!("unknown data type '{s}'")))
}

/// GDAL's name for a data type.
pub fn data_type_name(dt: DataType) -> &'static str {
    match dt {
        DataType::U8 => "Byte",
        DataType::I8 => "Int8",
        DataType::U16 => "UInt16",
        DataType::I16 => "Int16",
        DataType::U32 => "UInt32",
        DataType::I32 => "Int32",
        DataType::U64 => "UInt64",
        DataType::I64 => "Int64",
        DataType::F32 => "Float32",
        DataType::F64 => "Float64",
    }
}

/// The smallest and largest values of an integer type (infinite for floating-point types).
pub(crate) fn type_range(dt: DataType) -> (f64, f64) {
    match dt {
        DataType::U8 => (0.0, 255.0),
        DataType::I8 => (-128.0, 127.0),
        DataType::U16 => (0.0, 65535.0),
        DataType::I16 => (-32768.0, 32767.0),
        DataType::U32 => (0.0, 4294967295.0),
        DataType::I32 => (-2147483648.0, 2147483647.0),
        DataType::U64 => (0.0, 18446744073709551615.0),
        DataType::I64 => (-9223372036854775808.0, 9223372036854775807.0),
        DataType::F32 | DataType::F64 => (f64::NEG_INFINITY, f64::INFINITY),
    }
}

pub(crate) fn is_integer(dt: DataType) -> bool {
    !matches!(dt, DataType::F32 | DataType::F64)
}

/// GDALDataTypeUnion-style common buffer type for bands with different native types.
/// Float64 is required when Float32 cannot cover an integer type's precision/range.
pub(crate) fn common_type(types: impl IntoIterator<Item = DataType>) -> DataType {
    fn union(a: DataType, b: DataType) -> DataType {
        use DataType::*;
        if a == b {
            return a;
        }
        if a == F64 || b == F64 {
            return F64;
        }
        if a == F32 || b == F32 {
            let integer = if a == F32 { b } else { a };
            return if integer.size_bytes() > 2 { F64 } else { F32 };
        }
        fn range(t: DataType) -> (i128, i128) {
            match t {
                U8 => (0, u8::MAX as i128),
                I8 => (i8::MIN as i128, i8::MAX as i128),
                U16 => (0, u16::MAX as i128),
                I16 => (i16::MIN as i128, i16::MAX as i128),
                U32 => (0, u32::MAX as i128),
                I32 => (i32::MIN as i128, i32::MAX as i128),
                U64 => (0, u64::MAX as i128),
                I64 => (i64::MIN as i128, i64::MAX as i128),
                F32 | F64 => unreachable!("integer types only"),
            }
        }
        let (amin, amax) = range(a);
        let (bmin, bmax) = range(b);
        [U8, I8, U16, I16, U32, I32, U64, I64]
            .into_iter()
            .find(|&t| {
                let (min, max) = range(t);
                min <= amin.min(bmin) && max >= amax.max(bmax)
            })
            .unwrap_or(F64)
    }
    types.into_iter().reduce(union).unwrap_or(DataType::U8)
}

/// Converts a value to a data type as GDAL's `GDALCopyWords` does: integers are rounded half away
/// from zero and clamped to the type's range, NaN becomes 0, and `Float32` keeps single precision.
#[inline]
pub(crate) fn convert_value(v: f64, dt: DataType) -> f64 {
    match dt {
        DataType::F64 => v,
        DataType::F32 => v as f32 as f64,
        _ => {
            if v.is_nan() {
                return 0.0;
            }
            let (lo, hi) = type_range(dt);
            crate::pixel::fast_round(v).clamp(lo, hi)
        }
    }
}

pub(crate) use crate::pixel::TWO_52;

/// `x.floor() as i64` for finite `x` within `i64` range, avoiding an out-of-line libm `floor`
/// call on baseline x86-64 builds.
#[inline]
pub(crate) fn floor_to_i64(x: f64) -> i64 {
    let t = x as i64;
    if (t as f64) > x { t - 1 } else { t }
}

/// `x.floor()` via [`floor_to_i64`]. Exact for every finite `x` and preserves NaN/infinities.
#[inline]
fn fast_floor(x: f64) -> f64 {
    if x.is_nan() || x.abs() >= TWO_52 {
        return x;
    }
    floor_to_i64(x) as f64
}

/// Rounds `v` half-up and clamps to `[0, hi]` (with NaN → 0), returning the integer directly for
/// `U8`, `U16`, and `U32` (`hi < 2^32`).
#[inline]
pub(crate) fn warp_round_unsigned(v: f64, hi: f64) -> i64 {
    if v >= 0.0 { if v >= hi { hi as i64 } else { (v + 0.5) as i64 } } else { 0 }
}

/// Rounds `v` half-up and clamps to `[lo, hi]` (with NaN → 0), returning the integer directly for
/// `I8`, `I16`, and `I32`.
#[inline]
pub(crate) fn warp_round_signed(v: f64, lo: f64, hi: f64) -> i64 {
    if v.is_nan() {
        0
    } else if v <= lo {
        lo as i64
    } else if v >= hi {
        hi as i64
    } else {
        floor_to_i64(v + 0.5)
    }
}

/// Converts a value as GDAL's warp kernel does: integers are rounded half up (`floor(v + 0.5)`) and
/// clamped.
#[inline]
pub(crate) fn warp_round(v: f64, dt: DataType) -> f64 {
    match dt {
        DataType::F64 => v,
        DataType::F32 => v as f32 as f64,
        DataType::U8 | DataType::U16 | DataType::U32 => {
            let hi = match dt {
                DataType::U8 => 255.0,
                DataType::U16 => 65535.0,
                _ => 4294967295.0,
            };
            warp_round_unsigned(v, hi) as f64
        }
        DataType::I8 | DataType::I16 | DataType::I32 => {
            let (lo, hi) = type_range(dt);
            warp_round_signed(v, lo, hi) as f64
        }
        DataType::U64 | DataType::I64 => {
            if v.is_nan() {
                return 0.0;
            }
            let (lo, hi) = type_range(dt);
            if v < lo {
                lo
            } else if v > hi {
                hi
            } else {
                fast_floor(v + 0.5)
            }
        }
    }
}

/// GDAL's ARE_REAL_EQUAL comparison at single precision.
#[inline]
pub(crate) fn gdal_real_equal32(a: f32, b: f32) -> bool {
    a == b || (a - b).abs() < f32::EPSILON * (a + b).abs() * 2.0
}

/// GDAL's ARE_REAL_EQUAL comparison at double precision (with float epsilon).
#[inline]
pub(crate) fn gdal_real_equal64(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() < f32::EPSILON as f64 * (a + b).abs() * 2.0
}

/// Whether a sample is valid under GDAL's typed nodata-mask comparison.
#[inline]
pub(crate) fn gdal_nodata_valid(value: f64, nodata: f64, dt: DataType) -> bool {
    match dt {
        DataType::F32 => !(nodata.is_nan() && value.is_nan() || gdal_real_equal32(value as f32, nodata as f32)),
        DataType::F64 => !(nodata.is_nan() && value.is_nan() || gdal_real_equal64(value, nodata)),
        _ => {
            let (lo, hi) = type_range(dt);
            nodata.is_nan() || nodata < lo || nodata > hi || nodata.fract() != 0.0 || value != nodata
        }
    }
}

/// Whether `v` is the nodata value `nodata` (NaN matches NaN).
#[inline]
pub(crate) fn is_nodata(v: f64, nodata: f64) -> bool {
    if nodata.is_nan() { v.is_nan() } else { v == nodata }
}

/// The north-up geotransform of a `w` x `h` grid over `b` (`[xmin, ymin, xmax, ymax]`), refusing
/// a box that is not ordered, has non-finite coordinates or gives a non-finite or zero pixel size.
pub(crate) fn bbox_geo_transform(b: [f64; 4], w: f64, h: f64) -> Result<[f64; 6]> {
    if !b.iter().all(|v| v.is_finite()) {
        return Err(Error::InvalidArgument("the bounding box has non-finite coordinates".into()));
    }
    if !(b[0] < b[2] && b[1] < b[3]) {
        return Err(Error::InvalidArgument("the bounding box is not xmin,ymin,xmax,ymax".into()));
    }
    let (dx, dy) = ((b[2] - b[0]) / w, (b[3] - b[1]) / h);
    if !(dx.is_finite() && dx > 0.0 && dy.is_finite() && dy > 0.0) {
        return Err(Error::InvalidArgument("the bounding box gives an invalid pixel size".into()));
    }
    Ok([b[0], dx, 0.0, b[3], 0.0, -dy])
}

/// Inverts a north-up or rotated geotransform.
pub(crate) fn invert_gt(gt: &[f64; 6]) -> Option<[f64; 6]> {
    if gt[2] == 0.0 && gt[4] == 0.0 {
        if gt[1] == 0.0 || gt[5] == 0.0 {
            return None;
        }
        return Some([-gt[0] / gt[1], 1.0 / gt[1], 0.0, -gt[3] / gt[5], 0.0, 1.0 / gt[5]]);
    }
    let det = gt[1] * gt[5] - gt[2] * gt[4];
    if det.abs() < 1e-15 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        (gt[2] * gt[3] - gt[0] * gt[5]) * inv,
        gt[5] * inv,
        -gt[2] * inv,
        (-gt[1] * gt[3] + gt[0] * gt[4]) * inv,
        -gt[4] * inv,
        gt[1] * inv,
    ])
}

/// Applies a geotransform to pixel/line coordinates.
#[inline]
pub(crate) fn apply_gt(gt: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (gt[0] + x * gt[1] + y * gt[2], gt[3] + x * gt[4] + y * gt[5])
}

/// The raster's CRS in the form rasters store it.
pub(crate) fn crs_info(srs: &SpatialRef) -> CrsInfo {
    match srs.epsg {
        Some(code) => {
            let mut c = crate::raster::CrsInfo::from_epsg(code);
            c.wkt = crate::crs::raster_crs_wkt(&srs.to_crs_info()).or(c.wkt);
            c
        }
        None => CrsInfo { epsg: None, wkt: srs.to_file_wkt(), proj4: srs.proj4.clone() },
    }
}

/// One band of pixels as `f64`.
pub(crate) fn band_f64(r: &Raster, band: usize) -> Vec<f64> {
    let n = r.rows * r.cols;
    let start = band * n;
    let mut out = vec![0.0; n];
    let len = crate::par::chunk_len(n, 1 << 16);
    crate::pixel::with_data!(&r.data, v => {
        let src = &v[start..start + n];
        crate::par::chunks_mut(&mut out, len, |i, o| {
            for (o, x) in o.iter_mut().zip(&src[i * len..]) {
                *o = crate::pixel::Pixel::to_f64(*x);
            }
        });
    });
    out
}

/// A band's values in their type, read as `f64` where they are used (no `f64` copy of the band).
#[derive(Clone, Copy)]
pub(crate) enum BandView<'a> {
    U8(&'a [u8]),
    I8(&'a [i8]),
    U16(&'a [u16]),
    I16(&'a [i16]),
    U32(&'a [u32]),
    I32(&'a [i32]),
    U64(&'a [u64]),
    I64(&'a [i64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
}

impl<'a> BandView<'a> {
    /// Sub-slice of this band view.
    #[inline]
    pub(crate) fn slice(self, range: std::ops::Range<usize>) -> Self {
        match self {
            Self::U8(v) => Self::U8(&v[range]),
            Self::I8(v) => Self::I8(&v[range]),
            Self::U16(v) => Self::U16(&v[range]),
            Self::I16(v) => Self::I16(&v[range]),
            Self::U32(v) => Self::U32(&v[range]),
            Self::I32(v) => Self::I32(&v[range]),
            Self::U64(v) => Self::U64(&v[range]),
            Self::I64(v) => Self::I64(&v[range]),
            Self::F32(v) => Self::F32(&v[range]),
            Self::F64(v) => Self::F64(&v[range]),
        }
    }

    /// Band `band` (from 0) of a raster.
    pub(crate) fn of(r: &'a Raster, band: usize) -> Self {
        let n = r.rows * r.cols;
        Self::of_samples(&r.data, band * n..(band + 1) * n)
    }

    pub(crate) fn of_samples(data: &'a RasterData, s: std::ops::Range<usize>) -> Self {
        match data {
            crate::raster::RasterData::U8(v) => Self::U8(&v[s]),
            crate::raster::RasterData::I8(v) => Self::I8(&v[s]),
            crate::raster::RasterData::U16(v) => Self::U16(&v[s]),
            crate::raster::RasterData::I16(v) => Self::I16(&v[s]),
            crate::raster::RasterData::U32(v) => Self::U32(&v[s]),
            crate::raster::RasterData::I32(v) => Self::I32(&v[s]),
            crate::raster::RasterData::U64(v) => Self::U64(&v[s]),
            crate::raster::RasterData::I64(v) => Self::I64(&v[s]),
            crate::raster::RasterData::F32(v) => Self::F32(&v[s]),
            crate::raster::RasterData::F64(v) => Self::F64(&v[s]),
        }
    }

    /// Value `i`, as `f64`.
    #[inline]
    pub(crate) fn get(self, i: usize) -> f64 {
        use crate::pixel::Pixel;
        match self {
            Self::U8(v) => v[i].to_f64(),
            Self::I8(v) => v[i].to_f64(),
            Self::U16(v) => v[i].to_f64(),
            Self::I16(v) => v[i].to_f64(),
            Self::U32(v) => v[i].to_f64(),
            Self::I32(v) => v[i].to_f64(),
            Self::U64(v) => v[i].to_f64(),
            Self::I64(v) => v[i].to_f64(),
            Self::F32(v) => v[i].to_f64(),
            Self::F64(v) => v[i],
        }
    }

    /// Which values are not `nodata` (see [`is_nodata`]).
    pub(crate) fn valid(self, nodata: f64) -> Vec<bool> {
        // One typed loop per piece, over a zeroed buffer each thread fills: a call per value, through
        // `get`, took four times as long.
        fn of<T: crate::pixel::Pixel + Sync>(v: &[T], nodata: f64) -> Vec<bool> {
            let mut out = vec![false; v.len()];
            let len = crate::par::chunk_len(v.len(), 1 << 16);
            crate::par::chunks_mut(&mut out, len, |i, o| {
                for (o, x) in o.iter_mut().zip(&v[i * len..]) {
                    *o = !is_nodata(x.to_f64(), nodata);
                }
            });
            out
        }
        match self {
            Self::U8(v) => of(v, nodata),
            Self::I8(v) => of(v, nodata),
            Self::U16(v) => of(v, nodata),
            Self::I16(v) => of(v, nodata),
            Self::U32(v) => of(v, nodata),
            Self::I32(v) => of(v, nodata),
            Self::U64(v) => of(v, nodata),
            Self::I64(v) => of(v, nodata),
            Self::F32(v) => of(v, nodata),
            Self::F64(v) => of(v, nodata),
        }
    }

    /// The storage occupied by the borrowed samples, independent of working precision.
    pub(crate) fn byte_len(self) -> usize {
        match self {
            Self::U8(v) => std::mem::size_of_val(v),
            Self::I8(v) => std::mem::size_of_val(v),
            Self::U16(v) => std::mem::size_of_val(v),
            Self::I16(v) => std::mem::size_of_val(v),
            Self::U32(v) => std::mem::size_of_val(v),
            Self::I32(v) => std::mem::size_of_val(v),
            Self::U64(v) => std::mem::size_of_val(v),
            Self::I64(v) => std::mem::size_of_val(v),
            Self::F32(v) => std::mem::size_of_val(v),
            Self::F64(v) => std::mem::size_of_val(v),
        }
    }

    /// The number of values.
    pub(crate) fn len(self) -> usize {
        match self {
            Self::U8(v) => v.len(),
            Self::I8(v) => v.len(),
            Self::U16(v) => v.len(),
            Self::I16(v) => v.len(),
            Self::U32(v) => v.len(),
            Self::I32(v) => v.len(),
            Self::U64(v) => v.len(),
            Self::I64(v) => v.len(),
            Self::F32(v) => v.len(),
            Self::F64(v) => v.len(),
        }
    }
}

/// A raster grid: size and geotransform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// GDAL-style geotransform (north-up: `gt[2] == gt[4] == 0`, `gt[5] < 0`).
    pub geo_transform: [f64; 6],
}

impl Grid {
    /// The grid of a raster.
    pub fn of(r: &Raster) -> Self {
        Self { width: r.cols, height: r.rows, geo_transform: crate::geo_transform(r) }
    }

    /// The extent `(min_x, min_y, max_x, max_y)`.
    pub fn bounds(&self) -> (f64, f64, f64, f64) {
        let gt = &self.geo_transform;
        let x1 = gt[0] + gt[1] * self.width as f64;
        let y1 = gt[3] + gt[5] * self.height as f64;
        (gt[0].min(x1), gt[3].min(y1), gt[0].max(x1), gt[3].max(y1))
    }
}

/// Builds a raster dataset from bands of `f64` values, converting them with `convert`.
pub(crate) fn build_raster(
    grid: Grid,
    bands: Vec<Vec<f64>>,
    data_type: DataType,
    nodata: Option<f64>,
    srs: &SpatialRef,
    convert: fn(f64, DataType) -> f64,
) -> Result<RasterDataset> {
    north_up(&grid)?;
    let nbands = bands.len().max(1);
    let data = bands_data(&bands, grid.width * grid.height, data_type, convert);
    build_raster_data(grid, data, nbands, nodata, srs)
}

/// The values of bands of `n` pixels (at least one band), converted to `data_type` with `convert`.
pub(crate) fn bands_data(bands: &[Vec<f64>], n: usize, data_type: DataType, convert: fn(f64, DataType) -> f64) -> RasterData {
    let nbands = bands.len().max(1);
    let mut data = RasterData::new_filled(data_type, n * nbands, 0.0);
    let len = crate::par::chunk_len(n, 1 << 16);
    for (b, band) in bands.iter().enumerate() {
        macro_rules! fill {
            ($v:expr, $t:ty) => {
                crate::par::chunks_mut(&mut $v[b * n..(b + 1) * n], len, |i, o| {
                    for (o, x) in o.iter_mut().zip(&band[i * len..]) {
                        *o = convert(*x, data_type) as $t;
                    }
                })
            };
        }
        match &mut data {
            RasterData::U8(v) => fill!(v, u8),
            RasterData::I8(v) => fill!(v, i8),
            RasterData::U16(v) => fill!(v, u16),
            RasterData::I16(v) => fill!(v, i16),
            RasterData::U32(v) => fill!(v, u32),
            RasterData::I32(v) => fill!(v, i32),
            RasterData::U64(v) => fill!(v, u64),
            RasterData::I64(v) => fill!(v, i64),
            RasterData::F32(v) => fill!(v, f32),
            RasterData::F64(v) => fill!(v, f64),
        }
    }
    data
}

/// A raster with the size, georeferencing (rotated geotransforms, an absent one, GCPs and geolocation
/// arrays included), CRS and dataset metadata of `ds`, and new bands: `data` holds `nbands` bands of
/// `ds`'s size. Band properties and nodata values are left for the caller to set.
pub(crate) fn derived(ds: &RasterDataset, data: RasterData, nbands: usize) -> Result<RasterDataset> {
    let r = &ds.raster;
    if data.len() != r.cols * r.rows * nbands {
        return Err(Error::InvalidData(format!("{} values for {nbands} band(s) of {}x{} pixels", data.len(), r.cols, r.rows)));
    }
    let raster = Raster {
        cols: r.cols,
        rows: r.rows,
        bands: nbands,
        x_min: r.x_min,
        y_min: r.y_min,
        cell_size_x: r.cell_size_x,
        cell_size_y: r.cell_size_y,
        nodata: r.nodata,
        data_type: data.data_type(),
        crs: r.crs.clone(),
        metadata: r.metadata.clone(),
        data,
    };
    let mut out = RasterDataset::with_driver(raster, ds.driver, false);
    out.affine = ds.affine;
    out.gcps = ds.gcps.clone();
    out.geolocation = ds.geolocation.clone();
    Ok(out.unreferenced_as(ds))
}

/// [`build_raster_data`] on a grid of any geotransform: south-up, mirrored and rotated ones too.
pub(crate) fn build_affine_raster_data(
    grid: Grid,
    data: RasterData,
    nbands: usize,
    nodata: Option<f64>,
    srs: &SpatialRef,
) -> Result<RasterDataset> {
    let (stored, gt) = stored_grid(grid);
    let mut ds = build_raster_data(stored, data, nbands, nodata, srs)?;
    if let Some(gt) = gt {
        ds.set_geo_transform(gt);
    }
    Ok(ds)
}

/// `grid` with a north-up geotransform, as rasters are built, and its own geotransform when it
/// is not north-up, to set on the raster after.
pub(crate) fn stored_grid(grid: Grid) -> (Grid, Option<[f64; 6]>) {
    if crate::is_north_up(&grid.geo_transform) {
        (grid, None)
    } else {
        (Grid { geo_transform: [0.0, 1.0, 0.0, grid.height as f64, 0.0, -1.0], ..grid }, Some(grid.geo_transform))
    }
}

/// Builds a raster dataset from its values (`nbands` bands, band after band), of their type.
pub(crate) fn build_raster_data(
    grid: Grid,
    data: RasterData,
    nbands: usize,
    nodata: Option<f64>,
    srs: &SpatialRef,
) -> Result<RasterDataset> {
    if data.len() != grid.width * grid.height * nbands {
        return Err(Error::InvalidData(format!("{} values for {nbands} band(s) of {}x{} pixels", data.len(), grid.width, grid.height)));
    }
    let cfg = raster_config(grid, data.data_type(), nbands, nodata, srs)?;
    let raster = crate::pixel::raster_from_data(cfg, data)?;
    Ok(RasterDataset::new(raster, nodata.is_some()))
}

/// The metadata of a raster dataset (size, bands, data type, georeferencing, nodata), without
/// its pixels: its data is empty. For outputs written a strip at a time ([`strips`]).
pub(crate) fn raster_header(
    grid: Grid,
    data_type: DataType,
    nbands: usize,
    nodata: Option<f64>,
    srs: &SpatialRef,
) -> Result<RasterDataset> {
    let cfg = raster_config(grid, data_type, nbands, nodata, srs)?;
    let raster = Raster {
        cols: cfg.cols,
        rows: cfg.rows,
        bands: cfg.bands,
        x_min: cfg.x_min,
        y_min: cfg.y_min,
        cell_size_x: cfg.cell_size,
        cell_size_y: cfg.cell_size_y.unwrap_or(cfg.cell_size),
        nodata: cfg.nodata,
        data_type,
        crs: cfg.crs,
        metadata: cfg.metadata,
        data: RasterData::new_filled(data_type, 0, 0.0),
    };
    Ok(RasterDataset::new(raster, nodata.is_some()))
}

fn raster_config(grid: Grid, data_type: DataType, nbands: usize, nodata: Option<f64>, srs: &SpatialRef) -> Result<RasterConfig> {
    north_up(&grid)?;
    let gt = grid.geo_transform;
    Ok(RasterConfig {
        cols: grid.width,
        rows: grid.height,
        bands: nbands,
        x_min: gt[0],
        y_min: gt[3] + gt[5] * grid.height as f64,
        cell_size: gt[1],
        cell_size_y: Some(-gt[5]),
        nodata: nodata.unwrap_or(default_nodata(data_type)),
        data_type,
        crs: crs_info(srs),
        metadata: Vec::new(),
    })
}

/// Rasters are built north-up only.
fn north_up(grid: &Grid) -> Result<()> {
    let gt = grid.geo_transform;
    if gt[2] != 0.0 || gt[4] != 0.0 || gt[1] <= 0.0 || gt[5] >= 0.0 {
        return Err(Error::Unsupported("only north-up rasters are supported".into()));
    }
    Ok(())
}

/// The nodata value stored in rasters that declare none (rasters always carry one).
pub(crate) fn default_nodata(dt: DataType) -> f64 {
    match dt {
        DataType::U8 | DataType::U16 | DataType::U32 | DataType::U64 => 0.0,
        _ => -9999.0,
    }
}

/// The coordinate transformation the operations use (datum choices as GDAL makes them).
pub(crate) use crate::crs::Transformer as Ct;

/// Transforms a bounding box between two CRSs, as GDAL's `OGRCoordinateTransformation::TransformBounds`
/// does with `densify` extra points per edge.
pub(crate) fn transform_bounds(t: &Ct, b: (f64, f64, f64, f64), densify: usize) -> Result<(f64, f64, f64, f64)> {
    t.transform_bounds_densified(b, densify)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file is the same under another path, a symbolic link or a hard link; another file with the
    /// same content, and a path that does not exist, are not.
    #[test]
    fn same_file_follows_links_and_never_matches_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (file, copy, missing) = (d.join("a.txt"), d.join("copy.txt"), d.join("missing.txt"));
        std::fs::write(&file, "x").unwrap();
        std::fs::copy(&file, &copy).unwrap();
        assert!(same_file(&file, &file));
        assert!(same_file(&file, d.join(".").join("a.txt")));
        assert!(!same_file(&file, &copy));
        assert!(!same_file(&missing, &missing));
        assert!(!same_file(&file, &missing));
        let hard = d.join("hard.txt");
        std::fs::hard_link(&file, &hard).unwrap();
        assert!(same_file(&file, &hard));
        let text = file.to_str().unwrap();
        for name in [
            format!("HDF4_SDS:UNKNOWN:\"{text}\":0"),
            format!("NETCDF:\"{text}\":v"),
            format!("HDF5:\"{text}\"://v"),
            format!("ZARR:\"{text}\":/v"),
            format!("ZARR:{text}:/v"),
            format!("GPKG:{text}:tiles"),
        ] {
            assert!(same_file(&name, &hard) && same_file(&hard, &name), "{name}");
            assert!(!same_file(&name, &copy) && !same_file(&name, &missing), "{name}");
        }
        #[cfg(unix)]
        {
            let soft = d.join("soft.txt");
            std::os::unix::fs::symlink(&file, &soft).unwrap();
            assert!(same_file(&soft, &hard));
        }
    }

    /// The values `valid` marks are those that are not nodata, whatever the type, for a number and for NaN, over
    /// several threads' pieces.
    #[test]
    fn valid_marks_the_values_that_are_not_nodata() {
        let n = (1 << 18) + 12_345;
        let u: Vec<u16> = (0..n).map(|i| (i % 7) as u16).collect();
        let f: Vec<f32> = (0..n).map(|i| if i % 5 == 0 { f32::NAN } else { (i % 3) as f32 }).collect();
        let want = |nodata: f64, get: &dyn Fn(usize) -> f64| (0..n).map(|i| !is_nodata(get(i), nodata)).collect::<Vec<_>>();
        assert_eq!(BandView::U16(&u).valid(3.0), want(3.0, &|i| u[i] as f64));
        assert_eq!(BandView::U16(&u).valid(-1.0), vec![true; n]);
        assert_eq!(BandView::F32(&f).valid(f64::NAN), want(f64::NAN, &|i| f[i] as f64));
        assert_eq!(BandView::F32(&f).valid(1.0), want(1.0, &|i| f[i] as f64));
    }

    #[test]
    fn transform_bounds_includes_polar_caps() {
        let t = Ct::new(&SpatialRef::from_epsg(3976).unwrap(), &SpatialRef::from_epsg(4326).unwrap()).unwrap();
        let bounds = transform_bounds(&t, (-3_950_000.0, -3_950_000.0, 3_950_000.0, 4_350_000.0), 21).unwrap();
        assert_eq!((bounds.0, bounds.1, bounds.2), (-180.0, -90.0, 180.0));
        assert!(bounds.3 > -40.0 && bounds.3 < -39.0, "{bounds:?}");
    }

    #[test]
    fn rounds_like_gdal() {
        assert_eq!(convert_value(2.5, DataType::U8), 3.0);
        assert_eq!(convert_value(-2.5, DataType::I16), -3.0);
        assert_eq!(convert_value(300.0, DataType::U8), 255.0);
        assert_eq!(convert_value(-1.0, DataType::U8), 0.0);
        assert_eq!(convert_value(f64::NAN, DataType::I32), 0.0);
        assert_eq!(warp_round(-2.5, DataType::I16), -2.0);
    }

    #[test]
    fn warp_round_matches_floor_half_up_across_all_types() {
        let reference = |v: f64, dt: DataType| match dt {
            DataType::F64 => v,
            DataType::F32 => v as f32 as f64,
            _ => {
                if v.is_nan() {
                    return 0.0;
                }
                let (lo, hi) = type_range(dt);
                if v < lo {
                    lo
                } else if v > hi {
                    hi
                } else {
                    (v + 0.5).floor()
                }
            }
        };
        let two_52 = (1u64 << 52) as f64;
        let all_types = [
            DataType::U8,
            DataType::I8,
            DataType::U16,
            DataType::I16,
            DataType::U32,
            DataType::I32,
            DataType::U64,
            DataType::I64,
            DataType::F32,
            DataType::F64,
        ];
        for dt in all_types {
            let (lo, hi) = type_range(dt);
            let mut values = vec![
                f64::NAN,
                f64::NEG_INFINITY,
                f64::INFINITY,
                -0.0,
                0.0,
                -2.6,
                -2.5,
                -2.4,
                -1.5,
                -0.500001,
                -0.5,
                -0.499999,
                f64::from_bits(0.5f64.to_bits() - 1),
                0.5,
                f64::from_bits(0.5f64.to_bits() + 1),
                1.5,
                2.5,
                two_52 - 1.5,
                two_52 - 1.0,
                two_52 - 0.5,
                two_52,
                two_52 + 1.0,
                -(two_52 - 1.5),
                -(two_52 - 1.0),
                -two_52,
                -two_52 - 1.0,
            ];
            if lo.is_finite() {
                values.extend([lo - 1.0, lo, lo + 0.4, lo + 0.5, lo + 0.6]);
            }
            if hi.is_finite() {
                values.extend([hi - 1.0, hi - 0.6, hi - 0.5, hi - 0.4, hi, hi + 1.0]);
            }
            for v in values {
                let got = warp_round(v, dt);
                let want = reference(v, dt);
                if want.is_nan() {
                    assert!(got.is_nan(), "{dt:?} {v}: got {got}, want NaN");
                } else {
                    assert_eq!(got.to_bits(), want.to_bits(), "{dt:?} {v}: got {got}, want {want}");
                }
            }
        }
    }

    #[test]
    fn kernels_are_normalizable() {
        for r in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            assert!((r.weight(0.0) - if r == Resampling::CubicSpline { 4.0 } else { 1.0 }).abs() < 1e-12, "{r:?}");
            let sum: f64 = (-3..=3).map(|i| r.weight(i as f64 + 0.3)).sum();
            assert!(sum > 0.0);
        }
        assert_eq!(Resampling::parse("near").unwrap(), Resampling::Nearest);
    }

    #[test]
    fn inverts_geotransforms() {
        let gt = [100.0, 2.0, 0.0, 50.0, 0.0, -3.0];
        let inv = invert_gt(&gt).unwrap();
        let (x, y) = apply_gt(&gt, 3.0, 4.0);
        let (c, r) = apply_gt(&inv, x, y);
        assert!((c - 3.0).abs() < 1e-12 && (r - 4.0).abs() < 1e-12);
    }

    /// The writers that stage their output beside it or create its directory, and those that write a
    /// VRT file or an RPF table of contents themselves, refuse an output that is not a local file
    /// before creating anything, and name it without its credentials: an `s3://`, `gs://` or
    /// `https://` name is not written under the working directory, which would read it as
    /// `s3:/bucket/...`, `gs:/...` or `https:/...`.
    #[cfg(all(feature = "netcdf-hdf5", feature = "zarr"))]
    #[test]
    fn writers_refuse_remote_outputs_before_creating_anything() {
        use std::path::Path;
        const ROOTS: [&str; 4] = ["s3:", "gs:", "az:", "https:"];
        for root in ROOTS {
            assert!(!Path::new(root).exists(), "'{root}' exists in the working directory");
        }
        // Removes what a writer that reads such a name as a local path creates.
        struct RemoveRoots;
        impl Drop for RemoveRoots {
            fn drop(&mut self) {
                for root in ROOTS {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
        let _remove = RemoveRoots;
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("in.tif");
        let tif = tif.to_str().unwrap();
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![1; 4]),
        )
        .unwrap();
        crate::write_raster(&raster, tif, &Default::default()).unwrap();
        // A dataset with values, which `main` writes as a Zarr store under the working directory.
        let x = crate::multidim::Dimension { name: "x".into(), path: "/x".into(), size: 2, unlimited: false, indexing_variable: None };
        let info = crate::multidim::ArrayInfo {
            name: "value".into(),
            path: "/value".into(),
            data_type: DataType::U8,
            dimensions: vec![x.clone()],
            chunks: None,
            attributes: serde_json::json!({}),
            coordinates: Vec::new(),
        };
        let mut root = crate::multidim::Group::new("/");
        root.dimensions.push(x);
        root.arrays.push(crate::multidim::Array::from_bytes(info, vec![1, 2]).unwrap());
        let cube = crate::multidim::Dataset { driver: "Memory".into(), root };
        let mut lazy = crate::open_raster_lazy(tif).unwrap();
        let index = tile_index::raster_index(&[tile_index::RasterIndexSource::open_path(tif, tif).unwrap()], &Default::default()).unwrap();
        let geojson = crate::VectorWriteOptions { driver: Some(crate::formats::VectorDriver::GeoJSON), ..Default::default() };
        let parts = partition::PartitionOptions { feature_limit: Some(10), ..Default::default() };
        let zarr = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Zarr), ..Default::default() };
        // The snapshot and index names end with their extension, which a query would hide, so that
        // the writers reach their Zarr, netCDF and GeoPackage branches.
        let https_zarr = "https://user:FAKE-TOKEN@example.com/dir/out.zarr";
        let https_nc = "https://user:FAKE-TOKEN@example.com/dir/out.nc";
        let https_new = "https://example.com/dir/new.nc?sig=FAKE-TOKEN";
        let vsis3_xyz = "/vsis3/bucket/dir/out.xyz?X-Amz-Signature=FAKE-TOKEN";
        let gs_index = "gs://bucket/dir/index.gpkg";
        let https_tiles = "https://user:FAKE-TOKEN@example.com/dir/tiles";
        let s3_parts = "s3://bucket/dir/parts?X-Amz-Signature=FAKE-TOKEN";
        // A member of an archive or a byte range of a file, which these writers would take as a
        // literal path (an `out.zip!store.zarr` directory, a `/vsizip/out.zip` one).
        let zip_member = format!("{}/out.zip!store.zarr", dir.path().display());
        let parts_member = format!("{}/parts.zip!parts", dir.path().display());
        let (vsizip_nc, vsisubfile_xyz) = ("/vsizip/out.zip/new.nc", "/vsisubfile/0_100,in.xyz");
        // Locations whose bucket or account is not valid, which `Location::parse` reads as local
        // paths (`s3:/user:FAKE-TOKEN@bucket/...` under the working directory), and GDAL `/vsi*`
        // network prefixes or subdataset wrappers outside `Location::parse`.
        let s3_userinfo_tif = "s3://user:FAKE-TOKEN@bucket/dir/out.tif";
        let az_userinfo_zarr = "az://user:FAKE-TOKEN@account/container/out.zarr";
        let s3_userinfo_zip = "s3://user:FAKE-TOKEN@bucket/dir/parts.zip";
        let vsi_userinfo = ["s3", "gs", "az", "s3_streaming"]
            .map(|s| (format!("/vsi{s}/user:FAKE-TOKEN@bucket/out.tif"), format!("/vsi{s}/bucket/out.tif")));
        let vsis3_streaming_tif = "/vsis3_streaming/bucket/dir/out.tif?X-Amz-Signature=FAKE-TOKEN";
        let subdataset_https_nc = "NETCDF:\"https://user:FAKE-TOKEN@example.com/x.nc\":var";
        let upper_https_zarr = "HTTPS://user:FAKE-TOKEN@example.com/dir/out.zarr";
        // A remote destination with options a plan refuses: the destination is refused first.
        let no_tiles = raster_tile::TileOptions { max_tiles: 0, ..Default::default() };
        let https_retiled = "https://user:FAKE-TOKEN@example.com/dir/retiled";
        // The writers of VRT files and of an RPF table of contents, which write the file itself rather
        // than through a raster writer. A copy without bands, which its XML would refuse, is refused
        // as an output first.
        let header = lazy.header();
        let mosaic_vrt = mosaic::build_vrt(&[mosaic::MosaicSource { path: tif.into(), ds: &header }], &Default::default(), None).unwrap();
        let copy_vrt = vrt::VrtCopySpec {
            source: tif.into(),
            source_base_dir: None,
            width: 2,
            height: 2,
            srs: None,
            geo_transform: None,
            metadata: Vec::new(),
            metadata_domains: Vec::new(),
            gcps: Vec::new(),
            gcp_srs: None,
            bands: Vec::new(),
            has_mask: false,
            mask_block_size: (2, 2),
        };
        let pansharpen_vrt = pansharpen::vrt::PansharpenVrt::from_paths(tif, &[(tif.into(), 1)], &Default::default()).unwrap();
        let https_vrt = "https://user:FAKE-TOKEN@example.com/dir/out.vrt";
        let https_toc = "https://user:FAKE-TOKEN@example.com/dir/A.TOC";
        let errors = [
            ("Dataset::write(.zarr)", "https://example.com/dir/out.zarr", cube.write(https_zarr).err()),
            ("Dataset::write(.nc)", "https://example.com/dir/out.nc", cube.write(https_nc).err()),
            (
                "NetcdfWriter::create",
                "https://example.com/dir/new.nc?<redacted>",
                crate::multidim::NetcdfWriter::create(https_new, &cube).err(),
            ),
            (
                "write_xyz_file",
                "/vsis3/bucket/dir/out.xyz?<redacted>",
                xyz::write_xyz_file(&mut lazy, Path::new(vsis3_xyz), &Default::default()).err(),
            ),
            ("DatasetIndex::write", "gs://bucket/dir/index.gpkg", index.write(gs_index, &Default::default(), false).err()),
            (
                "DirectorySink::new",
                "https://example.com/dir/tiles",
                raster_tile::folder::DirectorySink::new(Path::new(https_tiles), false).err(),
            ),
            (
                "partition_to_dir",
                "s3://bucket/dir/parts?<redacted>",
                partition::partition_to_dir(&[], s3_parts, &parts, &geojson, Default::default()).err(),
            ),
            ("Dataset::write(zip member)", zip_member.as_str(), cube.write(&zip_member).err()),
            ("NetcdfWriter::create(/vsizip/)", vsizip_nc, crate::multidim::NetcdfWriter::create(vsizip_nc, &cube).err()),
            (
                "write_xyz_file(/vsisubfile/)",
                vsisubfile_xyz,
                xyz::write_xyz_file(&mut lazy, Path::new(vsisubfile_xyz), &Default::default()).err(),
            ),
            (
                "partition_to_dir(zip member)",
                parts_member.as_str(),
                partition::partition_to_dir(&[], &parts_member, &parts, &geojson, Default::default()).err(),
            ),
            (
                "raster_tile::to_directory",
                "https://example.com/dir/tiles",
                raster_tile::to_directory(&mut lazy, &no_tiles, Path::new(https_tiles), false).err(),
            ),
            (
                "raster_retile::to_directory",
                "https://example.com/dir/retiled",
                raster_retile::to_directory(&mut [], &Default::default(), Path::new(https_retiled), false).err(),
            ),
            (
                "write_raster(s3 userinfo)",
                "s3://bucket/dir/out.tif",
                crate::write_raster(&raster, s3_userinfo_tif, &Default::default()).err(),
            ),
            // Zarr stores are written to S3 and Azure, not to a location terrio only reads nor under a signed name.
            ("write_raster(gs .zarr)", "gs://bucket/dir/out.zarr", crate::write_raster(&raster, "gs://bucket/dir/out.zarr", &zarr).err()),
            ("write_raster(https .zarr)", "https://example.com/dir/out.zarr", crate::write_raster(&raster, https_zarr, &zarr).err()),
            (
                "ZarrWriter::create(signed s3)",
                "s3://bucket/dir/parts?<redacted>",
                crate::ZarrWriter::create(s3_parts, &crate::RasterDataset::new(raster.clone(), false), &zarr).err(),
            ),
            (
                "write_raster(s3 .zip .zarr)",
                "s3://bucket/a.zip!out.zarr",
                crate::write_raster(&raster, "s3://bucket/a.zip!out.zarr", &zarr).err(),
            ),
            ("Dataset::write(s3 .zarr)", "s3://bucket/out.zarr", cube.write("s3://bucket/out.zarr").err()),
            ("Dataset::write(az userinfo)", "az://account/container/out.zarr", cube.write(az_userinfo_zarr).err()),
            (
                "partition_to_dir(/vsizip/ archive)",
                "/vsizip/parts.zip",
                partition::partition_to_dir(&[], "/vsizip/parts.zip", &parts, &geojson, Default::default()).err(),
            ),
            (
                "partition_to_dir(s3 userinfo .zip)",
                "s3://bucket/dir/parts.zip",
                partition::partition_to_dir(&[], s3_userinfo_zip, &parts, &geojson, Default::default()).err(),
            ),
            (
                "write_raster(/vsis3_streaming/)",
                "/vsis3_streaming/bucket/dir/out.tif?<redacted>",
                crate::write_raster(&raster, vsis3_streaming_tif, &Default::default()).err(),
            ),
            ("Dataset::write(subdataset https)", "NETCDF:\"https://example.com/x.nc\":var", cube.write(subdataset_https_nc).err()),
            ("Dataset::write(uppercase HTTPS)", "HTTPS://example.com/dir/out.zarr", cube.write(upper_https_zarr).err()),
            (
                "warp_to_path(.vrt)",
                "https://example.com/dir/out.vrt",
                warp::warp_to_path(&[tif.into()], &Default::default(), https_vrt, &Default::default()).err(),
            ),
            ("VrtDataset::write", "s3://bucket/dir/out.vrt", mosaic_vrt.write("s3://bucket/dir/out.vrt").err()),
            ("VrtCopySpec::write", "gs://bucket/dir/out.vrt", copy_vrt.write("gs://bucket/dir/out.vrt").err()),
            ("PansharpenVrt::write", "az://account/container/out.vrt", pansharpen_vrt.write("az://account/container/out.vrt").err()),
            (
                "rpftoc::create",
                "https://example.com/dir/A.TOC",
                rpftoc::create(dir.path(), Some(Path::new(https_toc)), &Default::default(), false).err(),
            ),
        ];
        let vsi_errors = vsi_userinfo
            .iter()
            .map(|(name, shown)| (name.as_str(), shown.as_str(), crate::write_raster(&raster, name, &Default::default()).err()));
        for (writer, shown, error) in errors.into_iter().chain(vsi_errors) {
            let error = error.unwrap_or_else(|| panic!("{writer} wrote an output that is not local"));
            assert!(matches!(error, crate::Error::Unsupported(_)), "{writer}: {error}");
            assert_eq!(error.to_string(), format!("cannot write to '{shown}': only local outputs are supported"), "{writer}");
        }
        // The frames of an RPF table of contents are read from a local directory, not from a location.
        let inputs =
            [("s3://bucket/frames", "s3://bucket/frames"), ("https://user:FAKE-TOKEN@example.com/frames", "https://example.com/frames")];
        for (input, shown) in inputs {
            let error = rpftoc::create(Path::new(input), None, &Default::default(), false).unwrap_err();
            assert!(matches!(error, crate::Error::Unsupported(_)), "{input}: {error}");
            assert_eq!(error.to_string(), format!("cannot index '{shown}': RPF frames are read from local directories only"));
        }
        for root in ROOTS {
            assert!(!Path::new(root).exists(), "a writer created '{root}' in the working directory");
        }
        // A name that is not UTF-8 keeps its prefix.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let name = Path::new(std::ffi::OsStr::from_bytes(b"s3://bucket/dir/\xffout.zarr"));
            assert!(matches!(crate::dataset::ensure_local_output_path(name), Err(crate::Error::Unsupported(_))));
        }
        // A scheme terrio does not read names a local path, as before; `/vsimem/` stays writable.
        assert!(crate::dataset::ensure_writable_location("ftp://user:FAKE-TOKEN@example.com/out.tif").is_ok());
        assert!(crate::dataset::ensure_local_output("/vsimem/out.zarr").is_ok());
        // A local output named as an archive is written.
        let mut layer = crate::Layer::new("points");
        layer.push(crate::Feature { fid: 0, geometry: Some(crate::Geometry::point(0.0, 0.0)), attributes: vec![] });
        let local = dir.path().join("parts.zip");
        partition::partition_to_dir(&[layer], local.to_str().unwrap(), &parts, &geojson, Default::default()).unwrap();
        assert!(local.join(".terrio-partition").is_file());
        // Bare local archive-named VRT outputs stay writable across the VRT writers.
        let mosaic_zip = dir.path().join("mosaic.zip");
        mosaic_vrt.write(mosaic_zip.to_str().unwrap()).unwrap();
        assert!(std::fs::read_to_string(&mosaic_zip).unwrap().contains("<VRTDataset"));
        let pansharpen_zip = dir.path().join("pansharpen.zip");
        pansharpen_vrt.write(pansharpen_zip.to_str().unwrap()).unwrap();
        assert!(std::fs::read_to_string(&pansharpen_zip).unwrap().contains("<VRTDataset"));
        let warp_zip = dir.path().join("warp.zip");
        let vrt_opts = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::VRT), ..Default::default() };
        warp::warp_to_path(&[tif.into()], &Default::default(), warp_zip.to_str().unwrap(), &vrt_opts).unwrap();
        assert!(std::fs::read_to_string(&warp_zip).unwrap().contains("<VRTDataset"));
        // Query-suffixed remote `.vrt` destinations are refused before reading a missing source.
        let missing = dir.path().join("does-not-exist.tif").to_string_lossy().into_owned();
        let query_vrt = "https://user:FAKE-TOKEN@example.com/dir/out.vrt?sig=SECRET";
        let err = warp::warp_to_path(&[missing], &Default::default(), query_vrt, &Default::default()).unwrap_err();
        assert!(matches!(err, crate::Error::Unsupported(_)), "{err}");
        assert_eq!(err.to_string(), "cannot write to 'https://example.com/dir/out.vrt?<redacted>': only local outputs are supported");
    }

    /// A name terrio reads as a local path but written as a location (`ftp://...`, a scheme it does
    /// not read) is staged in its directory as any local output is. When that directory is missing,
    /// the error names it as terrio names locations, without its userinfo, rather than by the
    /// absolute staging path, which repeats the name as given; a local directory keeps that path.
    #[cfg(all(feature = "netcdf-hdf5", not(target_family = "wasm")))]
    #[test]
    fn staging_errors_name_a_directory_written_as_a_location_without_its_userinfo() {
        use std::path::Path;
        let dir = tempfile::tempdir().unwrap();
        let x = crate::multidim::Dimension { name: "x".into(), path: "/x".into(), size: 2, unlimited: false, indexing_variable: None };
        let info = crate::multidim::ArrayInfo {
            name: "value".into(),
            path: "/value".into(),
            data_type: DataType::U8,
            dimensions: vec![x.clone()],
            chunks: None,
            attributes: serde_json::json!({}),
            coordinates: Vec::new(),
        };
        let mut root = crate::multidim::Group::new("/");
        root.dimensions.push(x);
        root.arrays.push(crate::multidim::Array::from_bytes(info, vec![1, 2]).unwrap());
        let cube = crate::multidim::Dataset { driver: "Memory".into(), root };
        // On Windows, `:` in `ftp://...` triggers an invalid-name error before staging.
        #[cfg(unix)]
        {
            let tif = dir.path().join("in.tif");
            let tif = tif.to_str().unwrap();
            let raster = crate::raster::Raster::from_data_native(
                crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U8, ..Default::default() },
                crate::raster::RasterData::U8(vec![1; 4]),
            )
            .unwrap();
            crate::write_raster(&raster, tif, &Default::default()).unwrap();
            let mut lazy = crate::open_raster_lazy(tif).unwrap();
            let index =
                tile_index::raster_index(&[tile_index::RasterIndexSource::open_path(tif, tif).unwrap()], &Default::default()).unwrap();
            for ftp in ["ftp://user:FAKE-TOKEN@example.com/dir", "ftp://example.com/dir"] {
                #[cfg_attr(not(feature = "sqlite"), allow(unused_mut))]
                let mut errors = vec![
                    ("Dataset::write(.nc)", cube.write(&format!("{ftp}/out.nc")).err()),
                    ("NetcdfWriter::create", crate::multidim::NetcdfWriter::create(format!("{ftp}/new.nc"), &cube).err()),
                    ("write_xyz_file", xyz::write_xyz_file(&mut lazy, Path::new(&format!("{ftp}/out.xyz")), &Default::default()).err()),
                    ("DatasetIndex::write(.shp)", index.write(&format!("{ftp}/index.shp"), &Default::default(), false).err()),
                ];
                #[cfg(feature = "sqlite")]
                errors.push(("DatasetIndex::write(.gpkg)", index.write(&format!("{ftp}/index.gpkg"), &Default::default(), false).err()));
                for (writer, error) in errors {
                    let error = error.unwrap_or_else(|| panic!("{writer} wrote in a directory that does not exist"));
                    assert!(matches!(&error, crate::Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{writer}: {error}");
                    let message = error.to_string();
                    assert!(
                        message.starts_with("'ftp://example.com/dir': ")
                            && !message.contains("FAKE-TOKEN")
                            && !message.contains(" at path "),
                        "{writer}: {message}"
                    );
                }
            }
        }
        let denied = crate::dataset::staging_error(
            Path::new("ftp://user:FAKE-TOKEN@example.com/dir"),
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13) at path \"/tmp/ftp://user:FAKE-TOKEN@example.com/dir/.terrio-nc-abc\"",
            ),
        );
        assert!(matches!(&denied, crate::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied));
        assert_eq!(denied.to_string(), "'ftp://example.com/dir': Permission denied (os error 13)");
        let plain_location = crate::dataset::staging_error(
            Path::new("ftp://example.com/dir"),
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No such file or directory (os error 2) at path \"/tmp/ftp://example.com/dir/.terrio-nc-abc\"",
            ),
        );
        assert_eq!(plain_location.to_string(), "'ftp://example.com/dir': No such file or directory (os error 2)");
        let fallback = crate::dataset::staging_error(
            Path::new("ftp://user:FAKE-TOKEN@example.com/dir"),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unexpected format mentioning ftp://user:FAKE-TOKEN@example.com/dir"),
        );
        assert!(matches!(&fallback, crate::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied));
        assert!(!fallback.to_string().contains("FAKE-TOKEN"), "{fallback}");
        let missing = dir.path().join("missing").join("out.nc");
        let message = cube.write(missing.to_str().unwrap()).unwrap_err().to_string();
        assert!(message.contains(" at path ") && message.contains(".terrio-nc-"), "{message}");
    }
}

/// The number at the start of a string, as C's `atof`; 0 when there is none.
pub(crate) fn leading_number(s: &str) -> f64 {
    let s = s.trim_start();
    let ends: Vec<usize> = s.char_indices().map(|(i, _)| i).skip(1).chain(std::iter::once(s.len())).collect();
    ends.into_iter().rev().find_map(|end| s[..end].parse::<f64>().ok()).unwrap_or(0.0)
}

/// Attribute-preserving polygon, line and point layer algebra.
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod layer_algebra;

/// Joining the fields of two layers by the location of their features.
#[cfg(feature = "vector-ops")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector-ops")))]
pub mod spatial_join;

/// In-memory raster/vector pipelines and GDALG saved definitions.
pub mod pipeline;

/// CADRG frame metadata and RPF table-of-contents support.
pub mod rpftoc;
