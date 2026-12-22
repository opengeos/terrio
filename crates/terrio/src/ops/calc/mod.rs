// SPDX-FileCopyrightText: Copyright (c) 2010, Chris Yesson <chris.yesson@ioz.ac.uk>
// SPDX-FileCopyrightText: Copyright (c) 2010-2011, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2016, Piers Titus van der Torren <pierstitus@gmail.com>
// SPDX-FileCopyrightText: Copyright (c) 2020, Idan Miara <idan@miara.com>
// SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     swig/python/gdal-utils/osgeo_utils/gdal_calc.py
//     swig/python/gdal-utils/osgeo_utils/auxiliary/rectangle.py
//     gcore/gdal_misc.cpp

//! Raster algebra: an equivalent of `gdal_calc.py`.
//!
//! Expressions are evaluated band by band over named inputs with NumPy's typing rules (see
//! [`eval`]), as `gdal_calc.py` evaluates them with NumPy, so that results match it pixel for
//! pixel:
//!
//! - an output pixel is nodata when any input pixel is its band's nodata value (unless
//!   `hide_nodata`), and the result is blended with the output nodata value as `gdal_calc.py`
//!   blends it;
//! - the output type defaults to the smallest GDAL type that holds all the inputs' types, and
//!   the output nodata value to `gdal_calc.py`'s default for that type;
//! - results are converted to the output type with GDAL's rounding and clamping;
//! - inputs with different extents (but the same resolution) are aligned on the union or the
//!   intersection of their extents, or on a window, through [`mosaic`](super::mosaic).
//!
//! The expression language is the subset of Python and NumPy that raster algebra uses:
//! arithmetic (`+ - * / // % **`), comparisons (chainable), `&`, `|`, `^`, `~`, `and`, `or`,
//! `not`, and functions: `where`, `clip`, `minimum`/`maximum` (also `min`/`max` of two or more
//! values), `abs`, `sqrt`, `exp`, `log`, `log10`, `log2`, the trigonometric and hyperbolic
//! functions (`sin`, `arcsin` or `asin`, `arctan2` or `atan2`...), `floor`, `ceil`, `trunc`,
//! `round`, `isnan`, `isinf`, `isfinite`, `logical_and`/`or`/`xor`/`not`, `fmod`, `hypot`, type
//! conversions (`A.astype(float32)`, `float32(A)`) and the constants `pi`, `e`, `nan`, `inf`.
//! Functions may be prefixed with `numpy.` or `np.`. Nothing else is evaluated.

mod compile;
#[cfg(test)]
mod engines;
pub mod eval;
pub mod expr;

pub use eval::DType;
pub use expr::Expr;

use super::mosaic::{MosaicOptions, MosaicSource, mosaic_allow_empty};
use super::{Grid, build_raster_data};
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Error, RasterDataset, Result};
use eval::{Arr, Data, Evaluator, Val};
use std::borrow::Cow;

/// An input of [`calc`]: a band of a raster, known by a name in the expressions.
#[derive(Debug, Clone)]
pub struct CalcInput<'a> {
    /// The name (`A`, `B`... or any identifier).
    pub name: String,
    /// The raster.
    pub ds: &'a RasterDataset,
    /// The band, from 1.
    pub band: usize,
}

/// How inputs with different extents are handled (`--extent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalcExtent {
    /// Inputs must have the same size; the output takes the georeferencing of the last input.
    #[default]
    Ignore,
    /// Inputs must have the same size and geotransform.
    Fail,
    /// The union of the inputs' extents, filled with nodata (or 0) outside each input.
    Union,
    /// The intersection of the inputs' extents.
    Intersect,
}

impl CalcExtent {
    /// Parses `ignore`, `fail`, `union` or `intersect`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "ignore" => Self::Ignore,
            "fail" => Self::Fail,
            "union" => Self::Union,
            "intersect" => Self::Intersect,
            other => return Err(Error::InvalidArgument(format!("unknown extent '{other}' (ignore, fail, union, intersect)"))),
        })
    }
}

/// The output nodata value (`--NoDataValue`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum CalcNodata {
    /// `gdal_calc.py`'s default for the output type (255 for Byte, -32768 for Int16, the
    /// largest value for floating-point types...), or none with `hide_nodata`.
    #[default]
    Default,
    /// No nodata value.
    None,
    /// This value.
    Value(f64),
}

/// Options for [`calc`], named after `gdal_calc.py`'s.
#[derive(Debug, Clone, Default)]
pub struct CalcOptions {
    /// The expressions (`--calc`), one per output band (or one for all bands with `all_bands`).
    pub calc: Vec<String>,
    /// The output type (`--type`). By default the smallest type holding all the inputs' types.
    pub output_type: Option<DataType>,
    /// The output nodata value (`--NoDataValue`).
    pub nodata: CalcNodata,
    /// Ignore the inputs' nodata values (`--hideNoData`).
    pub hide_nodata: bool,
    /// How inputs with different extents are handled (`--extent`).
    pub extent: CalcExtent,
    /// Compute over this window `(ulx, uly, lrx, lry)`, aligned on the first input's pixels
    /// (`--projwin`).
    pub projwin: Option<(f64, f64, f64, f64)>,
    /// Process every band of this input, giving one output band each (`--allBands`).
    pub all_bands: Option<String>,
    /// Fail when the inputs' CRSs differ (`--projectionCheck`).
    pub projection_check: bool,
}

/// GDAL's `GDALDataTypeUnion()`: the smallest type holding both types.
pub fn data_type_union(a: DataType, b: DataType) -> DataType {
    let info = |d: DataType| -> (u32, bool, bool) {
        match d {
            DataType::U8 => (8, false, false),
            DataType::I8 => (8, true, false),
            DataType::U16 => (16, false, false),
            DataType::I16 => (16, true, false),
            DataType::U32 => (32, false, false),
            DataType::I32 => (32, true, false),
            DataType::U64 => (64, false, false),
            DataType::I64 => (64, true, false),
            DataType::F32 => (32, true, true),
            DataType::F64 => (64, true, true),
        }
    };
    let ((b0, s0, f0), (b1, s1, f1)) = (info(a), info(b));
    let bits = if f0 != f1 {
        let (fb, ib) = if f0 { (b0, b1) } else { (b1, b0) };
        fb.max(2 * ib)
    } else if s0 != s1 {
        if !s0 && b0 < b1 {
            b1
        } else if !s1 && b1 < b0 {
            b0
        } else {
            let (sb, ub) = if s0 { (b0, b1) } else { (b1, b0) };
            sb.max(2 * ub)
        }
    } else {
        b0.max(b1)
    };
    let (signed, floating) = (s0 || s1, f0 || f1);
    if floating {
        return if bits <= 32 { DataType::F32 } else { DataType::F64 };
    }
    match (bits, signed) {
        (..=8, false) => DataType::U8,
        (..=16, false) => DataType::U16,
        (..=32, false) => DataType::U32,
        (..=64, false) => DataType::U64,
        (..=8, true) => DataType::I8,
        (..=16, true) => DataType::I16,
        (..=32, true) => DataType::I32,
        (..=64, true) => DataType::I64,
        _ => DataType::F64,
    }
}

/// `gdal_calc.py`'s default output nodata value of a type, as the Python number it uses.
fn default_nodata(dt: DataType) -> Option<Val> {
    Some(match dt {
        DataType::U8 => Val::Int(255),
        DataType::U16 => Val::Int(65535),
        DataType::I16 => Val::Int(-32768),
        DataType::U32 => Val::Int(4294967293),
        DataType::I32 => Val::Int(-2147483647),
        DataType::F32 => Val::Float(3.402823466e38),
        DataType::F64 => Val::Float(f64::MAX),
        DataType::I8 | DataType::U64 | DataType::I64 => return None,
    })
}

fn dtype_of(dt: DataType) -> DType {
    match dt {
        DataType::U8 => DType::U8,
        DataType::I8 => DType::I8,
        DataType::U16 => DType::U16,
        DataType::I16 => DType::I16,
        DataType::U32 => DType::U32,
        DataType::I32 => DType::I32,
        DataType::U64 => DType::U64,
        DataType::I64 => DType::I64,
        DataType::F32 => DType::F32,
        DataType::F64 => DType::F64,
    }
}

/// Reads pixels `start..end` of a band as an array.
fn read_chunk(r: &crate::raster::Raster, band: usize, start: usize, end: usize) -> Arr {
    let off = (band - 1) * r.rows * r.cols;
    let (s, e) = (off + start, off + end);
    macro_rules! ints {
        ($v:expr) => {
            Data::I($v[s..e].iter().map(|x| *x as i128).collect())
        };
    }
    let data = match &r.data {
        RasterData::U8(v) => ints!(v),
        RasterData::I8(v) => ints!(v),
        RasterData::U16(v) => ints!(v),
        RasterData::I16(v) => ints!(v),
        RasterData::U32(v) => ints!(v),
        RasterData::I32(v) => ints!(v),
        RasterData::U64(v) => ints!(v),
        RasterData::I64(v) => ints!(v),
        RasterData::F32(v) => Data::F(v[s..e].iter().map(|x| *x as f64).collect()),
        RasterData::F64(v) => Data::F(v[s..e].to_vec()),
    };
    Arr { dt: dtype_of(r.data_type), data }
}

/// GDAL's conversion (`GDALCopyWords()`) of one value to an output type, as `f64`: integers are
/// clamped to the type's range, floats rounded half away from zero (in `float32` for a `float32`
/// value) and clamped, NaN giving 0.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OutputConversion {
    /// The output type.
    pub(crate) out: DataType,
    /// The output type's range.
    pub(crate) lo: f64,
    pub(crate) hi: f64,
    /// Whether the output type is an integer type.
    pub(crate) int_out: bool,
    unsigned: bool,
}

impl OutputConversion {
    pub(crate) fn new(out: DataType) -> Self {
        let (lo, hi) = super::type_range(out);
        Self {
            out,
            lo,
            hi,
            int_out: !matches!(out, DataType::F32 | DataType::F64),
            unsigned: matches!(out, DataType::U8 | DataType::U16 | DataType::U32 | DataType::U64),
        }
    }

    /// An integer value: through `i64` where it fits, which converts without `i128`'s software
    /// routine and rounds alike (to nearest, ties to even).
    pub(crate) fn int(&self, x: i128) -> f64 {
        if self.int_out {
            let x = x.clamp(self.lo as i128, self.hi as i128);
            i64::try_from(x).map_or(x as f64, |x| x as f64)
        } else if self.out == DataType::F32 {
            i64::try_from(x).map_or(x as f32, |x| x as f32) as f64
        } else {
            i64::try_from(x).map_or(x as f64, |x| x as f64)
        }
    }

    /// A floating-point value, of type `float32` when `f32_src`.
    pub(crate) fn float(&self, x: f64, f32_src: bool) -> f64 {
        if !self.int_out {
            return if self.out == DataType::F32 { x as f32 as f64 } else { x };
        }
        if x.is_nan() {
            return 0.0;
        }
        let r = if f32_src {
            let x = x as f32;
            (if self.unsigned || x > 0.0 { x + 0.5 } else { x - 0.5 }) as f64
        } else if self.unsigned || x > 0.0 {
            x + 0.5
        } else {
            x - 0.5
        };
        r.clamp(self.lo, self.hi).trunc()
    }
}

/// Converts an array to an output type as GDAL's `GDALCopyWords()` does (NumPy booleans are
/// written as bytes), into `dst` through `put` (from the value as `f64`).
fn to_output<T>(a: &Arr, out: DataType, dst: &mut [T], put: impl Fn(f64) -> T) -> Result<()> {
    let conv = OutputConversion::new(out);
    let f32_src = a.dt == DType::F32;
    // A single value (a scalar result) fills the output.
    fn each<S: Copy, T>(v: &[S], dst: &mut [T], f: impl Fn(S) -> f64, put: impl Fn(f64) -> T) -> Result<()> {
        if v.len() != 1 && v.len() != dst.len() {
            return Err(Error::InvalidArgument(format!("the expression gives {} values for {} pixels", v.len(), dst.len())));
        }
        if v.len() == 1 {
            let x = f(v[0]);
            dst.iter_mut().for_each(|d| *d = put(x));
        } else {
            dst.iter_mut().zip(v).for_each(|(d, x)| *d = put(f(*x)));
        }
        Ok(())
    }
    match &a.data {
        Data::B(v) => each(v, dst, |x| x as u8 as f64, put),
        Data::I(v) => each(v, dst, |x| conv.int(x), put),
        Data::F(v) => each(v, dst, |x| conv.float(x, f32_src), put),
    }
}

/// Python's `%` on floats.
fn py_mod(a: f64, b: f64) -> f64 {
    let r = a % b;
    if r != 0.0 && ((r < 0.0) != (b < 0.0)) { r + b } else { r }
}

/// `osgeo_utils`' `GeoRectangle`: `(min_x, min_y, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn from_min_max(min_x: f64, max_x: f64, min_y: f64, max_y: f64) -> Self {
        let (w, h) = (max_x - min_x, max_y - min_y);
        Self { x: min_x, y: min_y, w: if w <= 0.0 { 0.0 } else { w }, h: if h <= 0.0 { 0.0 } else { h } }
    }

    fn of(gt: &[f64; 6], w: usize, h: usize) -> Self {
        let (mut x, mut y, mut rw, mut rh) = (gt[0], gt[3], w as f64 * gt[1], h as f64 * gt[5]);
        if rw <= 0.0 {
            x += rw;
            rw = -rw;
        }
        if rh <= 0.0 {
            y += rh;
            rh = -rh;
        }
        Self { x, y, w: rw, h: rh }
    }

    fn max_x(&self) -> f64 {
        self.x + self.w
    }

    fn max_y(&self) -> f64 {
        self.y + self.h
    }

    fn union(&self, o: &Rect) -> Rect {
        Self::from_min_max(self.x.min(o.x), self.max_x().max(o.max_x()), self.y.min(o.y), self.max_y().max(o.max_y()))
    }

    fn intersect(&self, o: &Rect) -> Rect {
        Self::from_min_max(self.x.max(o.x), self.max_x().min(o.max_x()), self.y.max(o.y), self.max_y().min(o.max_y()))
    }

    /// The pixel-aligned rectangle around this one (`GeoRectangle.align`).
    fn align(&self, gt: &[f64; 6]) -> Rect {
        let left = self.x - py_mod(self.x - gt[0], gt[1]);
        let right = self.max_x() + (gt[1] - py_mod(self.max_x() - gt[0], gt[1]));
        let bottom = self.y + (gt[5] - py_mod(self.y - gt[3], gt[5]));
        let top = self.max_y() - py_mod(self.max_y() - gt[3], gt[5]);
        let (w, h) = (right - left, top - bottom);
        Rect { x: left, y: bottom, w: if w <= 0.0 { 0.0 } else { w }, h: if h <= 0.0 { 0.0 } else { h } }
    }
}

/// Evaluates expressions over input bands, as `gdal_calc.py` does.
///
/// Each expression is compiled to a typed program over blocks of pixels, run in parallel (see
/// `compile`), whose results are those of the interpreter of [`eval`], bit for bit but for the sign
/// and payload of NaNs; the few expressions it does not compile are evaluated by the interpreter.
pub fn calc(inputs: &[CalcInput], o: &CalcOptions) -> Result<RasterDataset> {
    calc_with(inputs, o, true)
}

/// [`calc`] evaluating every expression with the interpreter of [`eval`]: the reference that
/// compiled expressions are tested against.
#[cfg(test)]
fn calc_interpreted(inputs: &[CalcInput], o: &CalcOptions) -> Result<RasterDataset> {
    calc_with(inputs, o, false)
}

fn calc_with(inputs: &[CalcInput], o: &CalcOptions, compiled: bool) -> Result<RasterDataset> {
    if o.calc.is_empty() {
        return Err(Error::InvalidArgument("no calculation provided".into()));
    }
    if inputs.is_empty() {
        return Err(Error::InvalidArgument("no input raster".into()));
    }
    let exprs = o.calc.iter().map(|c| Expr::parse(c)).collect::<Result<Vec<_>>>()?;
    for (i, a) in inputs.iter().enumerate() {
        if inputs[..i].iter().any(|b| b.name == a.name) {
            return Err(Error::InvalidArgument(format!("input '{}' is given twice", a.name)));
        }
        if a.band == 0 || a.band > a.ds.raster.bands {
            return Err(Error::InvalidArgument(format!("input '{}' has no band {}", a.name, a.band)));
        }
    }
    let names: Vec<&str> = inputs.iter().map(|i| i.name.as_str()).collect();
    for e in &exprs {
        for n in e.names() {
            if !names.contains(&n.as_str())
                && DType::parse(&n).is_none()
                && !matches!(
                    n.as_str(),
                    "pi" | "e" | "nan" | "NaN" | "NAN" | "inf" | "Inf" | "Infinity" | "PINF" | "NINF" | "infty" | "euler_gamma"
                )
            {
                return Err(Error::InvalidArgument(format!("name '{n}' is not defined (inputs: {})", names.join(", "))));
            }
        }
    }

    // Check the inputs' sizes and georeferencing.
    let ignore = o.extent == CalcExtent::Ignore && o.projwin.is_none();
    let first = inputs[0].ds;
    let dims = (first.raster.cols, first.raster.rows);
    let mut gt_check = first.geo_transform();
    let mut differ = false;
    for a in inputs {
        let d = (a.ds.raster.cols, a.ds.raster.rows);
        if d != dims {
            differ = true;
            if matches!(o.extent, CalcExtent::Ignore | CalcExtent::Fail) && o.projwin.is_none() {
                return Err(Error::InvalidArgument(format!(
                    "the size of input '{}' ({}x{}) differs from the other inputs' ({}x{}): use an extent mode",
                    a.name, d.0, d.1, dims.0, dims.1
                )));
            }
        }
        if o.projection_check && !a.ds.crs().same_as(&first.crs()) {
            return Err(Error::InvalidArgument(format!("the CRS of input '{}' differs from the other inputs'", a.name)));
        }
        let gt = a.ds.geo_transform();
        if ignore {
            gt_check = gt;
        } else if gt != gt_check {
            let g0 = &first.geo_transform();
            let eps = 0.000001;
            let offset = eps >= (g0[0] - gt[0]).abs() + (g0[3] - gt[3]).abs();
            let pixel = eps >= (g0[1] - gt[1]).abs() + (g0[5] - gt[5]).abs();
            let rotation = eps >= (g0[2] - gt[2]).abs() + (g0[4] - gt[4]).abs();
            if !(offset && pixel && rotation) {
                differ = true;
                let reason = if !offset && o.extent == CalcExtent::Fail {
                    Some("different offset")
                } else if !pixel {
                    Some("different pixel size")
                } else if !rotation {
                    Some("different rotation")
                } else if g0[2] != 0.0 || g0[4] != 0.0 || gt[2] != 0.0 || gt[4] != 0.0 {
                    Some("non zero rotation")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    return Err(Error::InvalidArgument(format!("the geotransform of input '{}' is incompatible ({reason})", a.name)));
                }
            }
        }
    }

    // All bands of one input.
    let mut all_bands_index = None;
    let band_count = match &o.all_bands {
        Some(name) => {
            if exprs.len() > 1 {
                return Err(Error::InvalidArgument("all_bands implies a single expression".into()));
            }
            let i = inputs
                .iter()
                .position(|a| &a.name == name)
                .ok_or_else(|| Error::InvalidArgument(format!("all_bands: no input named '{name}'")))?;
            let n = inputs[i].ds.raster.bands;
            if n > 1 {
                all_bands_index = Some(i);
            }
            n
        }
        None => exprs.len(),
    };

    // Align inputs with different extents.
    let mut sources: Vec<Cow<RasterDataset>> = inputs.iter().map(|a| Cow::Borrowed(a.ds)).collect();
    let (mut width, mut height) = dims;
    if !matches!(o.extent, CalcExtent::Fail) && !ignore && (differ || o.projwin.is_some()) {
        let rect = match o.projwin {
            Some((ulx, uly, lrx, lry)) => Rect::from_min_max(ulx, lrx, lry, uly).align(&first.geo_transform()),
            None => {
                let mut r: Option<Rect> = None;
                for a in inputs {
                    let e = Rect::of(&a.ds.geo_transform(), a.ds.raster.cols, a.ds.raster.rows);
                    r = Some(match r {
                        None => e,
                        Some(r) if o.extent == CalcExtent::Union => r.union(&e),
                        Some(r) => r.intersect(&e),
                    });
                }
                r.expect("inputs")
            }
        };
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return Err(Error::InvalidArgument("the requested extent is empty".into()));
        }
        let mo = MosaicOptions { extent: Some((rect.x, rect.y, rect.max_x(), rect.max_y())), ..Default::default() };
        for (s, a) in sources.iter_mut().zip(inputs) {
            let m = mosaic_allow_empty(&[MosaicSource { path: a.name.clone(), ds: a.ds }], &mo)?;
            *s = Cow::Owned(m);
        }
        gt_check = sources[0].geo_transform();
        (width, height) = (sources[0].raster.cols, sources[0].raster.rows);
    }

    // Aligned rasters can have different numbers of pixels, for example when their pixel sizes
    // differ within the tolerance above.
    if let Some(i) = sources.iter().position(|s| (s.raster.cols, s.raster.rows) != (width, height)) {
        let (s, name) = (&sources[i].raster, &inputs[i].name);
        return Err(Error::InvalidArgument(format!(
            "input '{name}' is {} x {} pixels, not {width} x {height} as the first input (their pixel sizes differ within the tolerance)",
            s.cols, s.rows
        )));
    }

    // The output type and nodata value.
    let out_type = match o.output_type {
        Some(t) => t,
        None => inputs.iter().map(|a| a.ds.raster.data_type).reduce(data_type_union).expect("inputs"),
    };
    let out_nodata: Option<Val> = match o.nodata {
        CalcNodata::Default if o.hide_nodata => None,
        CalcNodata::Default => default_nodata(out_type),
        CalcNodata::None => None,
        CalcNodata::Value(v) => Some(Val::Float(v)),
    };
    // Evaluate in chunks of rows of about 32,768 pixels: each operation of an expression makes a
    // temporary array of a chunk (256 KiB as float64, 512 KiB as integers), so that they stay in a
    // core's cache.
    let n = width * height;
    let chunk = (32_768 / width.max(1)).max(1) * width;
    // Each chunk is written to the output as it is computed.
    let mut data = RasterData::new_filled(out_type, n * band_count, 0.0);
    // A workaround for an inconsistency of the interpreter, which is the reference: it takes an
    // array of one pixel for a scalar in places (a power by an array of one pixel is a power by a
    // number, `x * x` for `x ** 2`), so its results can depend on the chunks. A band whose last
    // chunk has one pixel is left to it. Chunks are whole rows, so this is a single-column raster
    // whose height is one more than a multiple of the chunk's rows (32,768), or a raster of one
    // pixel.
    let one_pixel_chunk = n > 0 && (n - 1) % chunk == 0;
    // A raster whose declared type is not the type of its values (its fields are public) is left
    // to the interpreter, which reads the values it holds.
    let typed = sources.iter().all(|s| s.raster.data.data_type() == s.raster.data_type);
    for b in 0..band_count {
        let expr = &exprs[if exprs.len() > 1 { b } else { 0 }];
        let band_of = |i: usize| if all_bands_index == Some(i) { b + 1 } else { inputs[i].band };
        if compiled && n > 0 && !one_pixel_chunk && typed {
            let compile_inputs: Vec<compile::Input> = inputs
                .iter()
                .zip(&sources)
                .enumerate()
                .map(|(i, (a, s))| compile::Input {
                    name: a.name.clone(),
                    dt: dtype_of(s.raster.data_type),
                    nodata: if o.hide_nodata { None } else { s.band_nodata(band_of(i)) },
                })
                .collect();
            let slices = || sources.iter().enumerate().map(|(i, s)| band_slice(&s.raster, band_of(i))).collect();
            if try_run_compiled(expr, &compile_inputs, slices, out_nodata.as_ref(), &mut data, b * n..(b + 1) * n) {
                continue;
            }
        }
        let run = |c: usize| -> Result<Arr> {
            let (start, end) = (c * chunk, ((c + 1) * chunk).min(n));
            let len = end - start;
            let mut mask: Option<Vec<bool>> = None;
            let mut vars: Vec<(String, Val)> = Vec::with_capacity(inputs.len());
            for (i, (a, s)) in inputs.iter().zip(&sources).enumerate() {
                let band = band_of(i);
                let arr = read_chunk(&s.raster, band, start, end);
                if !o.hide_nodata
                    && let Some(nd) = s.band_nodata(band)
                {
                    let eq = eval::binary_compare_eq(&Val::Arr(arr.clone()), &Val::Float(nd))?;
                    let m = mask.get_or_insert_with(|| vec![false; len]);
                    for (m, e) in m.iter_mut().zip(eq) {
                        *m |= e;
                    }
                }
                vars.push((a.name.clone(), Val::Arr(arr)));
            }
            let lookup = |name: &str| vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
            let mut result = Evaluator { lookup: &lookup }.eval(expr)?;
            let is_array = matches!(&result, Val::Arr(a) if a.len() == len);
            match (&mask, &out_nodata) {
                (Some(m), Some(nd)) => {
                    let keep = Val::Arr(Arr { dt: DType::I64, data: Data::I(m.iter().map(|x| (!x) as i128).collect()) });
                    let masked = Val::Arr(Arr { dt: DType::I64, data: Data::I(m.iter().map(|x| *x as i128).collect()) });
                    let kept = eval::binary(expr::BinOp::Mul, &keep, &result)?;
                    let filled = eval::binary(expr::BinOp::Mul, nd, &masked)?;
                    result = eval::binary(expr::BinOp::Add, &kept, &filled)?;
                }
                _ if !is_array => {
                    let ones = Val::Arr(Arr { dt: DType::F64, data: Data::F(vec![1.0; len]) });
                    result = eval::binary(expr::BinOp::Mul, &ones, &result)?;
                }
                _ => {}
            }
            let arr = match result {
                Val::Arr(a) if a.dt == DType::F16 => a.cast(DType::F32),
                Val::Arr(a) => a,
                weak => eval::binary(expr::BinOp::Mul, &Val::Arr(Arr { dt: DType::F64, data: Data::F(vec![1.0; len]) }), &weak)?.into_arr(),
            };
            Ok(arr)
        };
        macro_rules! fill {
            ($v:expr) => {
                run_chunks($v[b * n..(b + 1) * n].chunks_mut(chunk.max(1)).collect(), &|c, out| {
                    to_output(&run(c)?, out_type, out, |x| x as _)
                })?
            };
        }
        match &mut data {
            RasterData::U8(v) => fill!(v),
            RasterData::I8(v) => fill!(v),
            RasterData::U16(v) => fill!(v),
            RasterData::I16(v) => fill!(v),
            RasterData::U32(v) => fill!(v),
            RasterData::I32(v) => fill!(v),
            RasterData::U64(v) => fill!(v),
            RasterData::I64(v) => fill!(v),
            RasterData::F32(v) => fill!(v),
            RasterData::F64(v) => fill!(v),
        }
    }
    let grid = Grid { width, height, geo_transform: gt_check };
    let nodata = out_nodata.map(|v| match v {
        Val::Int(i) => i as f64,
        // GDAL reads a Float32 nodata value this close to the largest float as that float.
        Val::Float(f) if out_type == DataType::F32 && (f as f32).abs() == f32::MAX => f as f32 as f64,
        Val::Float(f) => f,
        Val::Arr(_) => unreachable!("Python number"),
    });
    // The grid of the first input, or one computed from inputs that all lack a geotransform.
    let mut out = build_raster_data(grid, data, band_count, nodata, &first.crs())?.unreferenced_as(&sources[0]);
    if inputs.iter().all(|a| a.ds.geotransform_present == Some(false)) {
        out.geotransform_present = Some(false);
    }
    Ok(out)
}

/// The pixels of a band.
fn band_slice(r: &crate::raster::Raster, band: usize) -> compile::Slice<'_> {
    let n = r.rows * r.cols;
    let (s, e) = ((band - 1) * n, band * n);
    match &r.data {
        RasterData::U8(v) => compile::Slice::U8(&v[s..e]),
        RasterData::I8(v) => compile::Slice::I8(&v[s..e]),
        RasterData::U16(v) => compile::Slice::U16(&v[s..e]),
        RasterData::I16(v) => compile::Slice::I16(&v[s..e]),
        RasterData::U32(v) => compile::Slice::U32(&v[s..e]),
        RasterData::I32(v) => compile::Slice::I32(&v[s..e]),
        RasterData::U64(v) => compile::Slice::U64(&v[s..e]),
        RasterData::I64(v) => compile::Slice::I64(&v[s..e]),
        RasterData::F32(v) => compile::Slice::F32(&v[s..e]),
        RasterData::F64(v) => compile::Slice::F64(&v[s..e]),
    }
}

/// Evaluates `expr` into `range` of `data` with a compiled program, or returns `false` (and
/// writes nothing) when the expression is left to the interpreter. `slices` gives the inputs'
/// values for the band.
fn try_run_compiled<'a>(
    expr: &Expr,
    inputs: &[compile::Input],
    slices: impl FnOnce() -> Vec<compile::Slice<'a>>,
    out_nodata: Option<&Val>,
    data: &mut RasterData,
    range: std::ops::Range<usize>,
) -> bool {
    let Some(program) = compile::compile(expr, inputs, out_nodata) else { return false };
    let slices = slices();
    let conv = OutputConversion::new(data.data_type());
    macro_rules! run {
        ($v:expr) => {
            run_compiled(&program, &slices, &mut $v[range], &conv)
        };
    }
    match data {
        RasterData::U8(v) => run!(v),
        RasterData::I8(v) => run!(v),
        RasterData::U16(v) => run!(v),
        RasterData::I16(v) => run!(v),
        RasterData::U32(v) => run!(v),
        RasterData::I32(v) => run!(v),
        RasterData::U64(v) => run!(v),
        RasterData::I64(v) => run!(v),
        RasterData::F32(v) => run!(v),
        RasterData::F64(v) => run!(v),
    }
    #[cfg(test)]
    compile::tests::COMPILED.with(|c| c.set(c.get() + 1));
    true
}

/// Runs a compiled program over a band, in parallel over chunks of blocks of pixels.
fn run_compiled<O: compile::OutNative>(program: &compile::Program, inputs: &[compile::Slice], out: &mut [O], conv: &OutputConversion) {
    let size = crate::par::chunk_len(out.len(), 16 * compile::BLOCK).next_multiple_of(compile::BLOCK);
    crate::par::chunks_mut_coarse(out, size, |c, part| {
        let mut regs = program.registers();
        for (k, block) in part.chunks_mut(compile::BLOCK).enumerate() {
            program.run_block(inputs, c * size + k * compile::BLOCK, &mut regs, block, conv);
        }
    });
}

/// Runs `f` on each part with its index, in parallel where threads are available, and returns
/// the error of the first part (in order) that fails.
fn run_chunks<T: Send>(parts: Vec<T>, f: &(dyn Fn(usize, T) -> Result<()> + Sync)) -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    {
        use std::sync::Mutex;
        let threads = crate::par::threads().min(16).min(parts.len().max(1));
        if threads > 1 {
            let queue = Mutex::new(parts.into_iter().enumerate());
            let errors = Mutex::new(Vec::new());
            std::thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| {
                        loop {
                            let next = queue.lock().expect("no panic while holding the lock").next();
                            let Some((c, part)) = next else { break };
                            if let Err(e) = f(c, part) {
                                errors.lock().expect("no panic while holding the lock").push((c, e));
                            }
                        }
                    });
                }
            });
            let first = errors.into_inner().expect("no panic while holding the lock").into_iter().min_by_key(|(c, _)| *c);
            return first.map_or(Ok(()), |(_, e)| Err(e));
        }
    }
    parts.into_iter().enumerate().try_for_each(|(c, part)| f(c, part))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ds(values: Vec<f64>, w: usize, h: usize, dt: DataType, nodata: Option<f64>, x0: f64) -> RasterDataset {
        let grid = Grid { width: w, height: h, geo_transform: [x0, 1.0, 0.0, h as f64, 0.0, -1.0] };
        super::super::build_raster(grid, vec![values], dt, nodata, &crate::crs::SpatialRef::default(), super::super::convert_value).unwrap()
    }

    fn input<'a>(name: &str, ds: &'a RasterDataset) -> CalcInput<'a> {
        CalcInput { name: name.into(), ds, band: 1 }
    }

    #[test]
    fn ndvi_like() {
        let red = ds(vec![10.0, 20.0, 0.0, 40.0], 2, 2, DataType::U8, Some(0.0), 0.0);
        let nir = ds(vec![30.0, 20.0, 50.0, 200.0], 2, 2, DataType::U8, Some(0.0), 0.0);
        let o = CalcOptions {
            calc: vec!["(B.astype(float32) - A) / (B.astype(float32) + A)".into()],
            output_type: Some(DataType::F32),
            ..Default::default()
        };
        let out = calc(&[input("A", &red), input("B", &nir)], &o).unwrap();
        assert_eq!(out.raster.get(0, 0, 0), 0.5);
        assert_eq!(out.raster.get(0, 0, 1), 0.0);
        assert_eq!(out.raster.get(0, 1, 0), f32::MAX as f64);
        assert_eq!(out.nodata(), Some(f32::MAX as f64));
        // Byte arithmetic wraps, as in NumPy.
        let o = CalcOptions { calc: vec!["A + B".into()], ..Default::default() };
        let out = calc(&[input("A", &red), input("B", &nir)], &o).unwrap();
        assert_eq!(out.raster.data_type, DataType::U8);
        assert_eq!(out.raster.get(0, 1, 1), 240.0);
        assert_eq!(out.raster.get(0, 1, 0), 255.0);
        let o = CalcOptions { calc: vec!["A".into(), "B > 25".into()], hide_nodata: true, ..Default::default() };
        let out = calc(&[input("A", &red), input("B", &nir)], &o).unwrap();
        assert_eq!(out.raster.bands, 2);
        assert_eq!(out.nodata(), None);
        assert_eq!(out.raster.get(1, 0, 0), 1.0);
        assert_eq!(out.raster.get(1, 0, 1), 0.0);
    }

    #[test]
    fn extents() {
        let a = ds(vec![1.0; 4], 2, 2, DataType::I16, Some(-1.0), 0.0);
        let b = ds(vec![2.0; 4], 2, 2, DataType::I16, Some(-1.0), 1.0);
        let base = CalcOptions { calc: vec!["A + B".into()], ..Default::default() };
        assert!(calc(&[input("A", &a), input("B", &b)], &CalcOptions { extent: CalcExtent::Fail, ..base.clone() }).is_err());
        let u = calc(&[input("A", &a), input("B", &b)], &CalcOptions { extent: CalcExtent::Union, ..base.clone() }).unwrap();
        assert_eq!((u.raster.cols, u.raster.rows), (3, 2));
        assert_eq!(u.raster.get(0, 0, 1), 3.0);
        assert_eq!(u.raster.get(0, 0, 0), -32768.0);
        let i = calc(&[input("A", &a), input("B", &b)], &CalcOptions { extent: CalcExtent::Intersect, ..base.clone() }).unwrap();
        assert_eq!((i.raster.cols, i.raster.rows), (1, 2));
        assert_eq!(i.geo_transform()[0], 1.0);
        let c = ds(vec![2.0; 6], 3, 2, DataType::I16, None, 0.0);
        assert!(calc(&[input("A", &a), input("C", &c)], &base).is_err());
    }

    /// Pixel sizes that differ within the tolerance give aligned rasters of different widths: an
    /// error (it panicked, or read the pixels of another row or band).
    #[test]
    fn aligned_inputs_of_different_sizes_are_an_error() {
        let ds = |size: f64, x0: f64| {
            let grid = Grid { width: 2000, height: 1, geo_transform: [x0, size, 0.0, 0.0, 0.0, -size] };
            build_raster_data(grid, RasterData::U8(vec![1; 2000]), 1, None, &crate::crs::SpatialRef::default()).unwrap()
        };
        let (a, b) = (ds(1.0e-5, 0.0), ds(1.05e-5, 0.01));
        let o = CalcOptions { calc: vec!["A + B".into()], extent: CalcExtent::Union, ..Default::default() };
        for f in [calc, calc_interpreted] {
            let e = f(&[input("A", &a), input("B", &b)], &o).unwrap_err().to_string();
            assert!(
                e.contains("input 'B' is 2952 x 1 pixels, not 3100 x 1 as the first input (their pixel sizes differ within the tolerance)"),
                "{e}"
            );
        }
    }

    /// An off-window input is aligned to fill pixels, as in GDAL 3.13.3 gdal_calc.
    #[test]
    fn projwin_keeps_fill_for_nonintersecting_inputs() {
        for nodata in [None, Some(-99.0)] {
            let a = ds(vec![1.0; 4], 2, 2, DataType::F32, nodata, 0.0);
            let b = ds(vec![2.0; 4], 2, 2, DataType::F32, nodata, 10.0);
            let options = CalcOptions {
                calc: vec!["A + B".into()],
                extent: CalcExtent::Union,
                projwin: Some((0.0, 2.0, 2.0, 0.0)),
                ..Default::default()
            };
            let out = calc(&[input("A", &a), input("B", &b)], &options).unwrap();
            assert_eq!((out.raster.cols, out.raster.rows), (3, 3));
            let expected = if nodata.is_some() { vec![out.nodata().unwrap(); 9] } else { vec![1., 1., 0., 1., 1., 0., 0., 0., 0.] };
            assert_eq!(out.raster.data.to_f64_vec(), expected);
        }
    }

    /// The perf matrix's expression, over several chunks, gives the float32 arithmetic NumPy applies
    /// to a float32 input for every pixel (`scripts/perf_matrix.py` compares this expression with
    /// GDAL 3.13.3's `gdal_calc.py`); each output band holds its own pixels; and nodata pixels in
    /// the first and last chunks are blended.
    #[test]
    fn chunked_output_matches_float32_bands_and_nodata() {
        let (w, h) = (600, 500); // 300,000 pixels: ten chunks of rows
        let edge = [0.0, -0.0, 1.0, -1.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 1e-45, -1e-45, 3.4e38, -3.4e38, 2.5, -7.25];
        let values: Vec<f32> = (0..w * h).map(|i| edge.get(i).copied().unwrap_or(((i * 7919) % 20011) as f32 * 0.37 - 3700.0)).collect();
        let a = ds(values.iter().map(|v| *v as f64).collect(), w, h, DataType::F32, None, 0.0);
        let o = CalcOptions { calc: vec!["sqrt(abs(A)) * 2 + A / 3".into()], ..Default::default() };
        let out = calc(&[input("A", &a)], &o).unwrap();
        let RasterData::F32(got) = &out.raster.data else { panic!("a float32 output") };
        assert_eq!(got.len(), w * h);
        for (x, g) in values.iter().zip(got) {
            let want = x.abs().sqrt() * 2.0 + x / 3.0;
            assert!(g.to_bits() == want.to_bits() || g.is_nan() && want.is_nan(), "{x}: {g} != {want}");
        }

        // Two output bands, each over all chunks.
        let o = CalcOptions { calc: vec!["A".into(), "-A".into()], ..Default::default() };
        let out = calc(&[input("A", &a)], &o).unwrap();
        let RasterData::F32(got) = &out.raster.data else { panic!("a float32 output") };
        assert_eq!(got.len(), 2 * w * h);
        for (i, x) in values.iter().enumerate() {
            assert_eq!(got[i].to_bits(), x.to_bits());
            assert_eq!(got[w * h + i].to_bits(), (-x).to_bits());
        }

        let mut values: Vec<f64> = values.iter().map(|v| *v as f64).collect();
        values[w * h - 1] = -7.25;
        let a = ds(values, w, h, DataType::F32, Some(-7.25), 0.0);
        let o = CalcOptions { calc: vec!["2.5".into()], output_type: Some(DataType::I16), ..Default::default() };
        let out = calc(&[input("A", &a)], &o).unwrap();
        let RasterData::I16(got) = &out.raster.data else { panic!("an int16 output") };
        let masked: Vec<usize> = (0..w * h).filter(|i| got[*i] != 3).collect();
        assert_eq!(masked, [12, w * h - 1]);
        assert!(masked.iter().all(|i| got[*i] == -32768));
    }

    #[test]
    fn type_union() {
        assert_eq!(data_type_union(DataType::U8, DataType::I16), DataType::I16);
        assert_eq!(data_type_union(DataType::U16, DataType::I16), DataType::I32);
        assert_eq!(data_type_union(DataType::U8, DataType::F32), DataType::F32);
        assert_eq!(data_type_union(DataType::I32, DataType::F32), DataType::F64);
        assert_eq!(data_type_union(DataType::U32, DataType::I8), DataType::I64);
    }

    #[test]
    fn output_conversion() {
        let a = Arr { dt: DType::F64, data: Data::F(vec![2.5, -2.5, 300.0, f64::NAN, -0.4]) };
        let out = |dt| {
            let mut v = vec![0.0; 5];
            to_output(&a, dt, &mut v, |x| x).unwrap();
            v
        };
        assert_eq!(out(DataType::U8), vec![3.0, 0.0, 255.0, 0.0, 0.0]);
        assert_eq!(out(DataType::I16), vec![3.0, -3.0, 300.0, 0.0, 0.0]);
        // A result of neither one value nor one per pixel is an error, not a truncated output.
        assert!(to_output(&a, DataType::U8, &mut [0u8; 4], |x| x as u8).is_err());
        assert_eq!(py_mod(-7.5, 2.0), 0.5);
        assert_eq!(py_mod(1.0, -3.0), -2.0);
    }
}
