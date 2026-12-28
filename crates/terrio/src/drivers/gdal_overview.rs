// SPDX-FileCopyrightText: Copyright (c) 2000, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2010, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2014, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2003, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2008-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2001, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2008-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2024, Javier Jimenez Shaw
// SPDX-FileCopyrightText: Copyright (c) 2019, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 1998, 2002, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2007-2015, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2007-2013, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2007, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2014, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.1:
//     gcore/overview.cpp
//     gcore/rasterio.cpp
//     alg/gdalwarpkernel.cpp
//     alg/gdalresamplingkernels.h
//     frmts/gtiff/cogdriver.cpp
//     frmts/gtiff/geotiff.cpp
//     gcore/gdal_misc.cpp
//     gcore/gdalnodatamaskband.cpp
//     gcore/gdalrescaledalphaband.cpp
//     gcore/gdal_cpp_functions.h
//     gcore/gdalsse_priv.h
//   GDAL v3.13.3, for resampled reads (`ResampledRead`) and mode nodata:
//     gcore/overview.cpp (GDALResampleConvolutionHorizontalWithMask, palette branch of
//       GDALResampleChunk_AverageOrRMS_T, BestColorEntry)
//     gcore/rasterio.cpp (GDALRasterBand::RasterIOResampled: the NBITS clamp)
//     gcore/gdal_misc.cpp (GDALIsValueInRange)

//! Overviews computed as GDAL 3.12.1 computes them, pixel for pixel. Resampled window reads
//! ([`ResampledRead`]) follow GDAL 3.13.3's `RasterIOResampled` with the same kernels.
//!
//! GDAL's COG driver (`frmts/gtiff/cogdriver.cpp`, `GDALCOGCreator::Create`) halves the image
//! until it fits in a tile and has `GTIFFBuildOverviewsEx` (`frmts/gtiff/gt_overview.cpp`) build
//! the levels with `GDALRegenerateOverviewsMultiBand` (`gcore/overview.cpp`): each level is
//! resampled from the level before it, a row of blocks at a time, by `GDALResampleChunk_Near`,
//! `_AverageOrRMS`, `_Mode` or `_Convolution`. The results depend on the order of the
//! floating-point operations (including the lanes of the SSE2 code, which GDAL's x86-64 builds
//! use), on the work data type (`GDALGetOvrWorkDataType`), on the blocks (rows filtered three at
//! a time, columns eight at a time), on the nodata mask and on `GDALCopyWords`' rounding: this
//! module follows each, function by function.

use crate::pixel::Pixel;
use crate::raster::DataType;
use crate::raster::RasterData;

/// An overview resampling method, as `GDALRegenerateOverviewsMultiBand` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Nearest,
    Average,
    Rms,
    Bilinear,
    Cubic,
    CubicSpline,
    Lanczos,
    Mode,
    Gauss,
}

impl Method {
    /// Parses a GDAL name, in any case: `NEAREST` (any name starting with `NEAR`), `AVERAGE`
    /// (starting with `AVER`), `RMS`, `BILINEAR`, `CUBIC`, `CUBICSPLINE`, `LANCZOS`, `MODE`,
    /// `GAUSS`.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let u = s.trim().to_ascii_uppercase();
        if u.starts_with("NEAR") {
            return Some(Self::Nearest);
        }
        if u.starts_with("AVER") {
            return Some(Self::Average);
        }
        Some(match u.as_str() {
            "RMS" => Self::Rms,
            "BILINEAR" => Self::Bilinear,
            "CUBIC" => Self::Cubic,
            "CUBICSPLINE" => Self::CubicSpline,
            "LANCZOS" => Self::Lanczos,
            "MODE" => Self::Mode,
            "GAUSS" => Self::Gauss,
            _ => return None,
        })
    }

    /// The method GDAL's COG driver uses when none is given (`GetResampling` in cogdriver.cpp):
    /// nearest neighbour for paletted or complex rasters, else cubic.
    pub(crate) fn cog_default(paletted_or_complex: bool) -> Self {
        if paletted_or_complex { Self::Nearest } else { Self::Cubic }
    }

    /// The kernel radius (`GDALGetResampleFunction`: `GWKGetFilterRadius`, 1 for Gauss).
    fn radius(self) -> i64 {
        match self {
            Self::Bilinear | Self::Gauss => 1,
            Self::Cubic | Self::CubicSpline => 2,
            Self::Lanczos => 3,
            _ => 0,
        }
    }
}

/// The overview sizes of GDAL's COG driver (`GDALCOGCreator::Create`): the size halved, rounded
/// down (at least 1), until both dimensions fit in a `block`, or `count` levels
/// (`OVERVIEW_COUNT`, stopping at 1 x 1).
pub(crate) fn cog_sizes(cols: usize, rows: usize, block: usize, count: Option<usize>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if !(cols > block || rows > block || count.is_some_and(|c| c > 0)) {
        return out;
    }
    let (mut x, mut y) = (cols, rows);
    loop {
        match count {
            None if x <= block && y <= block => break,
            Some(c) if out.len() == c || (x == 1 && y == 1) => break,
            _ => {}
        }
        x = (x / 2).max(1);
        y = (y / 2).max(1);
        out.push((x, y));
    }
    out
}

/// The block size of the overviews GDAL computes (`GTIFFGetOverviewBlockSize`): the source's
/// blocks when they are square, a power of two from 64 to 4096; else 128.
pub(crate) fn ovr_block(source_block: Option<(usize, usize)>) -> usize {
    match source_block {
        Some((w, h)) if w == h && (64..=4096).contains(&w) && w.is_power_of_two() => w,
        _ => 128,
    }
}

/// The smallest block [`memory_block`] shrinks to.
const OVR_BLOCK_MIN: usize = 32;

/// The block height to compute overviews in: `block`, or under a memory limit (`usable` bytes) the
/// largest power-of-two fraction of it, down to [`OVR_BLOCK_MIN`], whose block row (`row_bytes` of
/// its height) takes at most a quarter of the memory. Shrinking only the block height (see
/// [`Plan::with_chunk_height`]) keeps horizontal chunk width identical to the unlimited plan so
/// overview pixels remain bit-for-bit identical even for floating-point `Cubic`/`Lanczos` with
/// non-finite values.
pub(crate) fn memory_block(mut block: usize, usable: Option<u64>, row_bytes: impl Fn(usize) -> usize) -> usize {
    let Some(usable) = usable else { return block };
    while block > OVR_BLOCK_MIN && row_bytes(block) as u64 > usable / 4 {
        block /= 2;
    }
    block
}

/// `GDALGetOvrWorkDataType`: the type the source values are read as (`None`: their own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    U8,
    U16,
    F32,
    F64,
}

fn work(method: Method, t: DataType) -> Option<Work> {
    if matches!(method, Method::Nearest | Method::Mode) {
        return None;
    }
    if method == Method::Gauss {
        return Some(Work::F64);
    }
    Some(match t {
        DataType::U8 => Work::U8,
        DataType::U16 => Work::U16,
        DataType::I8 | DataType::I16 | DataType::F32 => Work::F32,
        _ => Work::F64,
    })
}

fn work_size(method: Method, t: DataType) -> i64 {
    match work(method, t) {
        None => t.size_bytes() as i64,
        Some(Work::U8) => 1,
        Some(Work::U16) => 2,
        Some(Work::F32) => 4,
        Some(Work::F64) => 8,
    }
}

/// How one overview level is computed from the level before it: the destination blocks
/// `GDALRegenerateOverviewsMultiBand` loops over and the source window each reads.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) method: Method,
    pub(crate) src: (usize, usize),
    pub(crate) dst: (usize, usize),
    rx: f64,
    ry: f64,
    /// `nKernelRadius * nOvrFactor`: the source pixels read around a block.
    margin: i64,
    /// The destination block (`nDstChunkXSize`, `nDstChunkYSize`).
    chunk: (usize, usize),
    /// Whether NaN values of a masked floating-point chunk carry no weight, as in GDAL 3.13:
    /// the configured [`crate::ops::warp::KernelVersion`] where the plan is made.
    nan_aware: bool,
}

/// A destination block's source window along one axis: the first pixel and count read.
#[derive(Debug, Clone, Copy)]
struct Span {
    dst0: usize,
    dst_n: usize,
    q0: i64,
    qn: i64,
}

impl Plan {
    /// The plan of the level `dst` computed from `src`, for `bands` bands of type `t`, with
    /// overview blocks of `block` pixels (see [`ovr_block`]).
    pub(crate) fn new(method: Method, src: (usize, usize), dst: (usize, usize), bands: usize, block: usize, t: DataType) -> Self {
        let rx = src.0 as f64 / dst.0 as f64;
        let ry = src.1 as f64 / dst.1 as f64;
        let factor = 1i64.max(((0.5 + rx) as i64).max((0.5 + ry) as i64));
        let margin = method.radius() * factor;
        let wrk = work_size(method, t).max(1);
        // GDALRegenerateOverviewsMultiBand: the blocks are widened while the source they read
        // stays under 10 MB.
        const CHUNK_MAX: i64 = 10 * 1024 * 1024;
        let block = block as i64;
        let full_y = (src.1 as f64).min(2.0 + block as f64 * ry) as i64;
        let full_y_q = (src.1 as i64).min(full_y + 2 * margin);
        let mut cx = block;
        while cx < dst.0 as i64 {
            let full_x = (src.0 as f64).min(2.0 + (2 * cx) as f64 * rx) as i64;
            let full_x_q = (src.0 as i64).min(full_x + 2 * margin);
            if bands as i64 > CHUNK_MAX / full_x_q / full_y_q / wrk {
                break;
            }
            cx *= 2;
        }
        let cx = cx.min(dst.0 as i64) as usize;
        let nan_aware = crate::ops::warp::KernelVersion::configured() == crate::ops::warp::KernelVersion::Gdal313;
        Self { method, src, dst, rx, ry, margin, chunk: (cx, block as usize), nan_aware }
    }

    /// A copy of this plan with a smaller block row height (`chunk.1`) while keeping its
    /// horizontal chunk width (`chunk.0`) unchanged. Keeping `chunk.0` fixed preserves GDAL's
    /// horizontal chunk layout (including the `Cubic`/`Lanczos` non-finite sign check across
    /// `dst_w`) while shrinking [`Self::block_row_bytes`] under a memory limit.
    pub(crate) fn with_chunk_height(&self, height: usize) -> Self {
        debug_assert!(height > 0);
        Self { chunk: (self.chunk.0, height.max(1)), ..self.clone() }
    }

    fn span(&self, dst0: usize, dst_n: usize, ratio: f64, src: usize, dst: usize) -> Span {
        let c0 = (dst0 as f64 * ratio) as i64;
        let mut c1 = ((dst0 + dst_n) as f64 * ratio).ceil() as i64;
        if c1 > src as i64 || dst0 + dst_n == dst {
            c1 = src as i64;
        }
        let mut q0 = c0 - self.margin;
        let mut qn = c1 - c0 + 2 * self.margin;
        if q0 < 0 {
            qn += q0;
            q0 = 0;
        }
        if qn + q0 > src as i64 {
            qn = src as i64 - q0;
        }
        Span { dst0, dst_n, q0, qn }
    }

    fn y_span(&self, y0: usize) -> Span {
        let n = self.chunk.1.min(self.dst.1 - y0);
        self.span(y0, n, self.ry, self.src.1, self.dst.1)
    }

    /// The destination rows of the block row from `y0`, and the source rows it reads.
    pub(crate) fn rows(&self, y0: usize) -> (usize, std::ops::Range<usize>) {
        let s = self.y_span(y0);
        (s.dst_n, s.q0 as usize..(s.q0 + s.qn) as usize)
    }

    /// The first source row the block rows from `y0` on read.
    pub(crate) fn first_row(&self, y0: usize) -> usize {
        if y0 >= self.dst.1 { self.src.1 } else { self.rows(y0).1.start }
    }

    /// The most bytes [`block_row`] holds at once for a block row of `bands` bands of `t` samples:
    /// for each of its blocks (the thread pool may compute all of them at once), the source window,
    /// its weights and its copy in the work type, the kernel's passes and values; then the blocks'
    /// values and the block row they are copied into. A block computed in two pieces of its rows
    /// ([`row_pieces`]) shares these: each piece copies only its kernel's scratch for a row (a row's
    /// weights).
    pub(crate) fn block_row_bytes(&self, bands: usize, t: DataType) -> usize {
        let (size, work) = (t.size_bytes(), work_size(self.method, t) as usize);
        let (dw, n) = (self.dst.0, self.chunk.1.min(self.dst.1));
        // The most source rows a block reads (`span`): its rows scaled, one more, and the margins.
        let ny = ((n as f64 * self.ry).ceil() as usize).saturating_add(1 + 2 * self.margin as usize).min(self.src.1);
        // `convolution`'s weights per destination column (`average` keeps fewer).
        let taps = (4.0 + 2.0 * self.method.radius() as f64 * self.rx.max(self.ry).max(1.0)) as usize + 8;
        let blocks = (0..dw).step_by(self.chunk.0.max(1)).fold(0usize, |total, x0| {
            let s = self.span(x0, self.chunk.0.min(dw - x0), self.rx, self.src.0, self.dst.0);
            let (window, columns) = ((s.qn as usize).saturating_mul(ny), s.dst_n);
            // The window, its weights and work-type copy, and its row ranges (two `usize` a row); the
            // horizontal pass (`f64`) with its weights (`u8`); the columns' weights and spans
            // (`convolution`'s `taps` weights and 16-byte span, or `average`'s 40-byte span, a
            // column); the vertical pass (`f64`) and the values.
            let bytes = [
                window.saturating_mul(size + 1 + work),
                ny.saturating_mul(16),
                columns.saturating_mul(ny).saturating_mul(9),
                columns.saturating_mul(taps * 8 + 40),
                columns.saturating_mul(n).saturating_mul(8 + size),
            ];
            bytes.iter().fold(total, |sum, b| sum.saturating_add(*b))
        });
        bands.saturating_mul(blocks).saturating_add(bands.saturating_mul(n).saturating_mul(dw).saturating_mul(2 * size))
    }
}

/// The nodata handling of the destination: `replaceValIfNodata` in
/// `GDALResampleChunk_ConvolutionT`, which keeps valid results off the nodata value.
#[derive(Clone, Copy)]
struct Replace {
    has: bool,
    int: bool,
    min: f64,
    max: f64,
    nodata: f64,
    nodata_i64: Option<i64>,
    replacement: f64,
}

/// `GDALGetNoDataReplacementValue`.
pub(crate) fn replacement_value(t: DataType, nodata: f64) -> f64 {
    let int = |min: f64, max: f64| {
        if !(nodata >= min && nodata <= max) {
            0.0
        } else if nodata == max {
            max - 1.0
        } else {
            nodata + 1.0
        }
    };
    match t {
        DataType::U8 => int(0.0, 255.0),
        DataType::I8 => int(-128.0, 127.0),
        DataType::U16 => int(0.0, 65535.0),
        DataType::I16 => int(-32768.0, 32767.0),
        DataType::U32 => int(0.0, 4294967295.0),
        DataType::I32 => int(-2147483648.0, 2147483647.0),
        DataType::U64 => int(0.0, u64::MAX as f64),
        DataType::I64 => int(i64::MIN as f64, i64::MAX as f64),
        DataType::F32 => {
            if nodata < f32::MIN as f64 || nodata > f32::MAX as f64 {
                0.0
            } else if nodata == f32::MAX as f64 {
                next_after_f32(nodata as f32, 0.0) as f64
            } else {
                next_after_f32(nodata as f32, f32::MAX) as f64
            }
        }
        DataType::F64 => {
            if nodata == f64::MAX {
                next_after_f64(nodata, 0.0)
            } else {
                next_after_f64(nodata, f64::MAX)
            }
        }
    }
}

fn next_after_f32(x: f32, toward: f32) -> f32 {
    if x.is_nan() || toward.is_nan() {
        return f32::NAN;
    }
    if x == toward {
        return toward;
    }
    if x == 0.0 {
        return if toward > 0.0 { f32::from_bits(1) } else { -f32::from_bits(1) };
    }
    let b = x.to_bits();
    f32::from_bits(if (x < toward) == (x > 0.0) { b + 1 } else { b - 1 })
}

fn next_after_f64(x: f64, toward: f64) -> f64 {
    if x.is_nan() || toward.is_nan() {
        return f64::NAN;
    }
    if x == toward {
        return toward;
    }
    if x == 0.0 {
        return if toward > 0.0 { f64::from_bits(1) } else { -f64::from_bits(1) };
    }
    let b = x.to_bits();
    f64::from_bits(if (x < toward) == (x > 0.0) { b + 1 } else { b - 1 })
}

/// A value rounded to the work type (`Twork`): `float` or `double`.
#[inline]
fn twork(v: f64, single: bool) -> f64 {
    if single { v as f32 as f64 } else { v }
}

impl Replace {
    fn new(t: DataType, nodata: Option<f64>, single: bool) -> Self {
        let (int, min, max) = match t {
            DataType::U8 => (true, 0.0, 255.0),
            DataType::I8 => (true, -128.0, 127.0),
            DataType::U16 => (true, 0.0, 65535.0),
            DataType::I16 => (true, -32768.0, 32767.0),
            DataType::U32 => (true, 0.0, 4294967295.0),
            DataType::I32 => (true, -2147483648.0, 2147483647.0),
            DataType::U64 => (true, 0.0, 18446744073709549568.0),
            DataType::I64 => (true, i64::MIN as f64, 9223372036854774784.0),
            _ if single => (false, f32::MIN as f64, f32::MAX as f64),
            _ => (false, f64::MIN, f64::MAX),
        };
        let nd = nodata.unwrap_or(0.0);
        let nodata_i64 = (int && nd.fract() == 0.0 && nd >= i64::MIN as f64 && nd < i64::MAX as f64).then_some(nd as i64);
        Self {
            has: nodata.is_some(),
            int,
            min: twork(min, single),
            max: twork(max, single),
            nodata: nd,
            nodata_i64,
            replacement: twork(if nodata.is_some() { replacement_value(t, nd) } else { nd }, single),
        }
    }

    #[inline]
    fn apply(&self, v: f64) -> f64 {
        if !self.has {
            return v;
        }
        let c = if v < self.min {
            self.min
        } else if v > self.max {
            self.max
        } else {
            v
        };
        if self.int {
            if let Some(n) = self.nodata_i64 {
                let r = c.round();
                if r >= i64::MIN as f64 && r <= self.max.max(9223372036854774784.0) && n == r as i64 {
                    return self.replacement;
                }
            }
        } else if self.nodata == c {
            return self.replacement;
        }
        c
    }
}

/// A pixel type of an overview: GDAL's conversions of work values to it (`GDALCopyWords`) and
/// its nodata mask (`GDALNoDataMaskBand`).
pub(crate) trait Sample: Pixel {
    const DT: DataType;
    /// `GDALCopyWords` of a `float` (`single`) or `double` work value.
    fn from_work(v: f64, single: bool) -> Self;
    /// Whether the nodata value is one of the type's values (`GDALNoDataMaskBand::IsNoDataInRange`).
    fn nodata_in_range(nd: f64) -> bool;
    /// Whether the value is the nodata value (`GDALNoDataMaskBand::IReadBlock`).
    fn is_nodata(self, nd: f64) -> bool;
    /// The mode kernel's value for empty windows (its type is unsigned for signed integers of 16
    /// bits and more, as `GDALResampleChunk_Mode` dispatches them).
    fn mode_nodata(nd: Option<f64>) -> Self;
    /// Exact 64-bit integer nodata value when `Self` is `i64` or `u64` and `nd` fits.
    fn exact_nodata(_nd: Option<i128>) -> Option<Self> {
        None
    }
    /// Values of the type as [`RasterData`].
    fn raster(values: Vec<Self>) -> RasterData;
    /// `IsSame` of the mode kernel.
    fn same(self, other: Self) -> bool {
        self == other
    }
}

macro_rules! unsigned_sample {
    ($t:ty, $dt:ident, $max:expr) => {
        impl Sample for $t {
            const DT: DataType = DataType::$dt;
            fn raster(values: Vec<Self>) -> RasterData {
                RasterData::$dt(values)
            }
            #[inline]
            fn from_work(v: f64, single: bool) -> Self {
                if v.is_nan() {
                    return 0;
                }
                if single {
                    let f = (v as f32 + 0.5f32).clamp(0.0, $max as f32);
                    f as $t
                } else {
                    (v + 0.5).clamp(0.0, $max as f64) as $t
                }
            }
            fn nodata_in_range(nd: f64) -> bool {
                nd >= 0.0 && nd <= $max as f64
            }
            #[inline]
            fn is_nodata(self, nd: f64) -> bool {
                self == nd as $t
            }
            fn mode_nodata(nd: Option<f64>) -> Self {
                nd.filter(|n| Self::nodata_in_range(*n)).map_or(0, |n| n as $t)
            }
            fn exact_nodata(nd: Option<i128>) -> Option<Self> {
                (Self::DT == DataType::U64).then(|| nd.and_then(|v| <$t>::try_from(v).ok())).flatten()
            }
        }
    };
}
unsigned_sample!(u8, U8, 255u32);
unsigned_sample!(u16, U16, 65535u32);
unsigned_sample!(u32, U32, 4294967295u64);
unsigned_sample!(u64, U64, 18446744073709551615u64);

macro_rules! signed_sample {
    ($t:ty, $dt:ident, $ut:ty) => {
        impl Sample for $t {
            const DT: DataType = DataType::$dt;
            fn raster(values: Vec<Self>) -> RasterData {
                RasterData::$dt(values)
            }
            #[inline]
            fn from_work(v: f64, single: bool) -> Self {
                if v.is_nan() {
                    return 0;
                }
                if single {
                    let f = v as f32;
                    let f = if f >= 0.0 { f + 0.5 } else { f - 0.5 };
                    f.clamp(<$t>::MIN as f32, <$t>::MAX as f32) as $t
                } else {
                    let d = if v > 0.0 { v + 0.5 } else { v - 0.5 };
                    d.clamp(<$t>::MIN as f64, <$t>::MAX as f64) as $t
                }
            }
            fn nodata_in_range(nd: f64) -> bool {
                nd >= <$t>::MIN as f64 && nd <= <$t>::MAX as f64
            }
            #[inline]
            fn is_nodata(self, nd: f64) -> bool {
                self == nd as $t
            }
            fn mode_nodata(nd: Option<f64>) -> Self {
                // GDAL's mode kernel reads these as the unsigned type of their size.
                match nd {
                    Some(n) if n >= <$ut>::MIN as f64 && n <= <$ut>::MAX as f64 => (n as $ut) as $t,
                    _ => 0,
                }
            }
            fn exact_nodata(nd: Option<i128>) -> Option<Self> {
                (Self::DT == DataType::I64).then(|| nd.and_then(|v| <$t>::try_from(v).ok())).flatten()
            }
        }
    };
}
signed_sample!(i16, I16, u16);
signed_sample!(i32, I32, u32);
signed_sample!(i64, I64, u64);

impl Sample for i8 {
    const DT: DataType = DataType::I8;
    fn raster(values: Vec<Self>) -> RasterData {
        RasterData::I8(values)
    }
    #[inline]
    fn from_work(v: f64, single: bool) -> Self {
        if v.is_nan() {
            return 0;
        }
        let _ = single;
        let f = v as f32;
        let f = if f >= 0.0 { f + 0.5 } else { f - 0.5 };
        f.clamp(-128.0, 127.0) as i8
    }
    fn nodata_in_range(nd: f64) -> bool {
        (-128.0..=127.0).contains(&nd)
    }
    #[inline]
    fn is_nodata(self, nd: f64) -> bool {
        self == nd as i8
    }
    fn mode_nodata(nd: Option<f64>) -> Self {
        nd.filter(|n| Self::nodata_in_range(*n)).map_or(0, |n| n as i8)
    }
}

/// `ARE_REAL_EQUAL` of GDAL 3.12 (`gcore/gdal_cpp_functions.h`): equal, or closer than
/// `FLT_EPSILON * |a + b| * 2`, computed in `$t`. Doubles take FLT_EPSILON too, not DBL_EPSILON.
macro_rules! real_equal {
    ($a:expr, $b:expr, $t:ty) => {
        $a == $b || ($a - $b).abs() < f32::EPSILON as $t * ($a + $b).abs() * 2.0
    };
}

impl Sample for f32 {
    const DT: DataType = DataType::F32;
    fn raster(values: Vec<Self>) -> RasterData {
        RasterData::F32(values)
    }
    #[inline]
    fn from_work(v: f64, _single: bool) -> Self {
        v as f32
    }
    fn nodata_in_range(nd: f64) -> bool {
        nd.is_nan() || nd.is_infinite() || (nd >= f32::MIN as f64 && nd <= f32::MAX as f64)
    }
    #[inline]
    fn is_nodata(self, nd: f64) -> bool {
        if nd.is_nan() {
            self.is_nan()
        } else {
            let n = nd as f32;
            real_equal!(self, n, f32)
        }
    }
    /// `GDALIsValueInRange<float>`: infinities and finite values of the type, not NaN.
    fn mode_nodata(nd: Option<f64>) -> Self {
        nd.filter(|n| n.is_infinite() || (*n >= f32::MIN as f64 && *n <= f32::MAX as f64)).map_or(0.0, |n| n as f32)
    }
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}

impl Sample for f64 {
    const DT: DataType = DataType::F64;
    fn raster(values: Vec<Self>) -> RasterData {
        RasterData::F64(values)
    }
    #[inline]
    fn from_work(v: f64, _single: bool) -> Self {
        v
    }
    fn nodata_in_range(_nd: f64) -> bool {
        true
    }
    #[inline]
    fn is_nodata(self, nd: f64) -> bool {
        if nd.is_nan() { self.is_nan() } else { real_equal!(self, nd, f64) }
    }
    /// `GDALIsValueInRange<double>`: any value but NaN.
    fn mode_nodata(nd: Option<f64>) -> Self {
        nd.filter(|n| !n.is_nan()).unwrap_or(0.0)
    }
    fn same(self, other: Self) -> bool {
        self == other || (self.is_nan() && other.is_nan())
    }
}

/// What a kernel computes: `GDALOverviewResampleArgs`, in source and destination pixels.
struct Args<'a> {
    rx: f64,
    ry: f64,
    /// The source window's offset past its first pixel (`dfSrcXDelta`, `dfSrcYDelta`): 0 for
    /// overviews; the fraction of a floating-point window in `RasterIOResampled`.
    sdx: f64,
    sdy: f64,
    /// The source window read (`nChunkXOff`, `nChunkXSize`...).
    cx0: i64,
    cxn: i64,
    cy0: i64,
    cyn: i64,
    /// The destination block (`nDstXOff`, `nDstXOff2`...).
    dx0: i64,
    dx1: i64,
    dy0: i64,
    dy1: i64,
    /// The source's validity, 0 or 255 per pixel (`pabyChunkNodataMask`).
    mask: Option<&'a [u8]>,
    nodata: Option<f64>,
    /// Exact 64-bit integer nodata for `Int64`/`UInt64` bands when invalid output pixels should
    /// retain the exact integer sentinel rather than its `f64`-rounded projection.
    integer_nodata: Option<i128>,
    /// The overview's data type (`eOvrDataType`).
    dt: DataType,
    /// The largest value of the overview's `NBITS`-bit samples, which cubic, cubic spline and
    /// Lanczos results are clamped to (`fMaxVal` of `GDALResampleChunk_ConvolutionInternal`).
    max: Option<f64>,
    /// Whether NaN values of a masked floating-point chunk carry no weight, as in GDAL 3.13's
    /// `RasterIOResampled` (GDAL 3.12, whose overviews terrio's follow, sums them as NaN).
    nan_aware: bool,
    /// The overview's size (`nOvrXSize`, `nOvrYSize`): the buffer's, past its virtual offset, in
    /// `RasterIOResampled`.
    ovr: (i64, i64),
    /// The pieces of work the block's rows are split into, computed on the thread pool when there
    /// are several (see [`rows_in_pieces`]); 1 computes them on the calling thread.
    pieces: usize,
}

/// Computes the rows of `out` (`width` values each) with `f(scratch, row, values, flags)`, the
/// rows numbered from 0, where `flags`, when given, holds the `width` flags of each row: in
/// `pieces` runs of consecutive rows on the thread pool, each run with a copy of `scratch` of its
/// own, or all of them on the calling thread. Each row is computed alone, so the values do not
/// depend on the runs. The kernels pass closures that hold what they read by value (`move`), so
/// that their loops do not read the kernel's locals through references. When given, `flags` must
/// have an entry for each value of `out`, or this panics: past the end of shorter flags, rows would
/// be computed without theirs, as if unmasked.
fn rows_in_pieces<V: Send, S: Clone + Sync, F: Fn(&mut S, usize, &mut [V], Option<&mut [u8]>) + Sync + Send>(
    out: &mut [V],
    flags: Option<&mut [u8]>,
    width: usize,
    pieces: usize,
    scratch: S,
    f: F,
) {
    assert!(flags.as_deref().is_none_or(|m| m.len() == out.len()), "the mask flags must be one per value");
    let width = width.max(1);
    let rows = out.len() / width;
    let per = rows.div_ceil(pieces.max(1)).max(1);
    if per >= rows {
        rows_from(0, out, flags, width, &scratch, &f);
    } else {
        let mut flags = flags.map(|m| m.chunks_mut(per * width));
        let runs: Vec<_> = out.chunks_mut(per * width).map(|v| (v, flags.as_mut().and_then(Iterator::next))).collect();
        #[cfg(test)]
        RUNS.set(RUNS.get() + runs.len());
        crate::par::for_each_owned(runs, |k, (values, flags)| rows_from(k * per, values, flags, width, &scratch, &f));
    }
}

#[cfg(test)]
thread_local! {
    /// The runs [`rows_in_pieces`] has split rows into on this thread, for the tests.
    static RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The rows of `values` (and of `flags`) from row `first`, for [`rows_in_pieces`]. Never inlined
/// (`#[inline(never)]`, which rustc passes to LLVM as `noinline`), so that rows computed in
/// pieces and in one run call the same compiled function, and run the same instructions within a
/// build. That matters where an addition meets two NaN values: which one it keeps (its sign)
/// depends on how the compiler orders the operands, which an inlined copy at each call could order
/// differently. Rust does not specify that sign, so it can differ between builds.
#[inline(never)]
fn rows_from<V, S: Clone, F: Fn(&mut S, usize, &mut [V], Option<&mut [u8]>)>(
    first: usize,
    values: &mut [V],
    flags: Option<&mut [u8]>,
    width: usize,
    scratch: &S,
    f: &F,
) {
    let mut s = scratch.clone();
    let mut flags = flags.map(|m| m.chunks_mut(width));
    for (i, row) in values.chunks_mut(width).enumerate() {
        f(&mut s, first + i, row, flags.as_mut().and_then(Iterator::next));
    }
}

// The kernels of `GWKGetFilterFunc` and `GWKGetFilterFunc4Values` (alg/gdalwarpkernel.cpp and
// alg/gdalresamplingkernels.h).

#[inline]
fn cubic(x: f64) -> f64 {
    let a = x.abs();
    if a <= 1.0 {
        let x2 = x * x;
        x2 * (1.5 * a - 2.5) + 1.0
    } else if a <= 2.0 {
        let x2 = x * x;
        x2 * (-0.5 * a + 2.5) - 4.0 * a + 2.0
    } else {
        0.0
    }
}

/// `GWKBSpline`: six times the cubic B-spline.
#[inline]
fn bspline(x: f64) -> f64 {
    let xp2 = x + 2.0;
    let xp1 = x + 1.0;
    let xm1 = x - 1.0;
    let xp2c = xp2 * xp2 * xp2;
    if xp2 > 0.0 {
        (if xp1 > 0.0 {
            (if x > 0.0 { (if xm1 > 0.0 { -4.0 * xm1 * xm1 * xm1 } else { 0.0 }) + 6.0 * x * x * x } else { 0.0 }) + -4.0 * xp1 * xp1 * xp1
        } else {
            0.0
        }) + xp2c
    } else {
        0.0
    }
}

/// `GWKLanczosSinc`, of radius 3.
#[inline]
fn lanczos(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    let pix = std::f64::consts::PI * x;
    let pix_over_r = pix / 3.0;
    let pix2_over_r = pix * pix_over_r;
    let s = pix_over_r.sin();
    let s2 = s * s;
    let num = (3.0 - 4.0 * s2) * s2;
    num / pix2_over_r
}

#[inline]
fn bilinear(x: f64) -> f64 {
    let a = x.abs();
    if a <= 1.0 { 1.0 - a } else { 0.0 }
}

#[inline]
fn filter(m: Method, x: f64) -> f64 {
    match m {
        Method::Bilinear => bilinear(x),
        Method::Cubic => cubic(x),
        Method::CubicSpline => bspline(x),
        _ => lanczos(x),
    }
}

/// The `4Values` filters: four weights in place, and their sum from the left.
#[inline]
fn filter4(m: Method, w: &mut [f64]) -> f64 {
    for v in w.iter_mut().take(4) {
        *v = filter(m, *v);
    }
    w[0] + w[1] + w[2] + w[3]
}

/// `XMMReg4Double::GetHorizSum` without AVX: `(a0 + a2) + (a1 + a3)`.
#[inline]
fn hsum(a: [f64; 4]) -> f64 {
    (a[0] + a[2]) + (a[1] + a[3])
}

/// A source value of a convolution: `GByte` and `GUInt16` have GDAL's SSE2 specializations,
/// floating-point values the generic code with rescaling.
trait ConvSrc: Copy + Send + Sync {
    const SSE: bool;
    const FLOAT: bool;
    /// The work type (`Twork`) is `float`.
    const SINGLE: bool;
    fn d(self) -> f64;
}

impl ConvSrc for u8 {
    const SSE: bool = true;
    const FLOAT: bool = false;
    const SINGLE: bool = true;
    #[inline]
    fn d(self) -> f64 {
        self as f64
    }
}

impl ConvSrc for u16 {
    const SSE: bool = true;
    const FLOAT: bool = false;
    const SINGLE: bool = true;
    #[inline]
    fn d(self) -> f64 {
        self as f64
    }
}

impl ConvSrc for f32 {
    const SSE: bool = false;
    const FLOAT: bool = true;
    const SINGLE: bool = true;
    #[inline]
    fn d(self) -> f64 {
        self as f64
    }
}

impl ConvSrc for f64 {
    const SSE: bool = false;
    const FLOAT: bool = true;
    const SINGLE: bool = false;
    #[inline]
    fn d(self) -> f64 {
        self
    }
}

/// `GDALResampleConvolutionHorizontalSSE2`: one row.
#[inline]
fn h_sse_row<T: ConvSrc>(p: &[T], w: &[f64], n: usize) -> f64 {
    let (mut a1, mut a2) = ([0.0f64; 4], [0.0f64; 4]);
    let mut i = 0;
    while i + 7 < n {
        for k in 0..4 {
            a1[k] += p[i + k].d() * w[i + k];
            a2[k] += p[i + 4 + k].d() * w[i + 4 + k];
        }
        i += 8;
    }
    for k in 0..4 {
        a1[k] += a2[k];
    }
    let mut v = hsum(a1);
    while i < n {
        v += p[i].d() * w[i];
        i += 1;
    }
    v
}

/// `GDALResampleConvolutionHorizontal_3rows_SSE2`, for one of its rows.
#[inline]
fn h_sse_3rows<T: ConvSrc>(p: &[T], w: &[f64], n: usize) -> f64 {
    let mut a = [0.0f64; 4];
    let mut i = 0;
    while i + 7 < n {
        for k in 0..4 {
            a[k] += p[i + k].d() * w[i + k];
        }
        for k in 0..4 {
            a[k] += p[i + 4 + k].d() * w[i + 4 + k];
        }
        i += 8;
    }
    let mut v = hsum(a);
    while i < n {
        v += p[i].d() * w[i];
        i += 1;
    }
    v
}

/// `GDALResampleConvolutionHorizontalPixelCountLess8_3rows_SSE2`, for one of its rows.
#[inline]
fn h_sse_less8<T: ConvSrc>(p: &[T], w: &[f64], n: usize) -> f64 {
    let mut a = [0.0f64; 4];
    let mut i = 0;
    while i + 3 < n {
        for k in 0..4 {
            a[k] += p[i + k].d() * w[i + k];
        }
        i += 4;
    }
    let mut v = hsum(a);
    while i < n {
        v += p[i].d() * w[i];
        i += 1;
    }
    v
}

/// `GDALResampleConvolutionHorizontalPixelCount4_3rows_SSE2`, for one of its rows.
#[inline]
fn h_sse_count4<T: ConvSrc>(p: &[T], w: &[f64]) -> f64 {
    hsum([p[0].d() * w[0], p[1].d() * w[1], p[2].d() * w[2], p[3].d() * w[3]])
}

/// `GDALResampleConvolutionHorizontal` (and `_3rows`, the same for each row): generic.
#[inline]
fn h_generic<T: ConvSrc>(p: &[T], w: &[f64], n: usize) -> f64 {
    let (mut v1, mut v2) = (0.0, 0.0);
    let mut i = 0;
    while i + 3 < n {
        v1 += p[i].d() * w[i];
        v1 += p[i + 1].d() * w[i + 1];
        v2 += p[i + 2].d() * w[i + 2];
        v2 += p[i + 3].d() * w[i + 3];
        i += 4;
    }
    while i < n {
        v1 += p[i].d() * w[i];
        i += 1;
    }
    v1 + v2
}

/// `GDALResampleConvolutionHorizontalWithMask`: SSE2 for `GByte` and `GUInt16`, else generic.
#[inline]
fn h_masked<T: ConvSrc>(p: &[T], m: &[u8], w: &[f64], n: usize, nan: bool) -> (f64, f64) {
    let mut i = 0;
    if T::SSE {
        let (mut a, mut aw) = ([0.0f64; 4], [0.0f64; 4]);
        while i + 3 < n {
            for k in 0..4 {
                let wk = w[i + k] * m[i + k] as f64;
                a[k] += p[i + k].d() * wk;
                aw[k] += wk;
            }
            i += 4;
        }
        let (mut v, mut ws) = (hsum(a), hsum(aw));
        while i < n {
            let wk = w[i] * m[i] as f64;
            v += p[i].d() * wk;
            ws += wk;
            i += 1;
        }
        (v, ws)
    } else {
        // With `nan`, as GDAL 3.13 (`GDALResampleConvolutionHorizontalWithMask<T, true>`): a NaN
        // value carries no weight, rather than making the sum NaN.
        let add = |x: f64, wk: &mut f64, v: &mut f64| {
            if nan && x.is_nan() {
                *wk = 0.0;
            } else {
                *v += x * *wk;
            }
        };
        let (mut v, mut ws) = (0.0, 0.0);
        while i + 3 < n {
            let mut w0 = w[i] * m[i] as f64;
            let mut w1 = w[i + 1] * m[i + 1] as f64;
            let mut w2 = w[i + 2] * m[i + 2] as f64;
            let mut w3 = w[i + 3] * m[i + 3] as f64;
            add(p[i].d(), &mut w0, &mut v);
            add(p[i + 1].d(), &mut w1, &mut v);
            add(p[i + 2].d(), &mut w2, &mut v);
            add(p[i + 3].d(), &mut w3, &mut v);
            ws += w0 + w1 + w2 + w3;
            i += 4;
        }
        while i < n {
            let wk = w[i] * m[i] as f64;
            let x = p[i].d();
            if !(nan && x.is_nan()) {
                v += x * wk;
                ws += wk;
            }
            i += 1;
        }
        (v, ws)
    }
}

/// `GDALResampleConvolutionVertical`: one column of the horizontally filtered rows.
#[inline]
fn v_generic(h: &[f64], start: usize, stride: usize, w: &[f64], n: usize) -> f64 {
    let (mut v1, mut v2) = (0.0, 0.0);
    let mut i = 0;
    let mut j = start;
    while i + 3 < n {
        v1 += h[j] * w[i];
        v1 += h[j + stride] * w[i + 1];
        v2 += h[j + 2 * stride] * w[i + 2];
        v2 += h[j + 3 * stride] * w[i + 3];
        i += 4;
        j += 4 * stride;
    }
    while i < n {
        v1 += h[j] * w[i];
        i += 1;
        j += stride;
    }
    v1 + v2
}

/// The longest run of valid pixels.
#[inline]
fn longest_valid(m: impl Iterator<Item = bool>) -> i64 {
    let (mut run, mut best) = (0i64, 0i64);
    for valid in m {
        if valid {
            run += 1;
        } else if run > 0 {
            best = best.max(run);
            run = 0;
        }
    }
    best.max(run)
}

/// `ScaleValue` of the horizontal pass: undoes the rescaling of floating-point sums, and keeps
/// infinite inputs of one sign infinite.
#[inline]
fn scale_h<T: ConvSrc>(v: f64, mul: f64, neg: bool, inputs: &[T]) -> f64 {
    if !T::FLOAT {
        return v;
    }
    if v.is_finite() {
        return v.clamp(-f64::MAX / mul, f64::MAX / mul) * mul;
    }
    if neg && v.is_nan() {
        let positive = inputs[0].d() >= 0.0;
        for x in inputs {
            let x = x.d();
            if x.is_nan() || (x >= 0.0) != positive {
                return v;
            }
        }
        return inputs[0].d();
    }
    v
}

/// The weights [`convolution`] keeps for each destination column or row, for kernels reaching
/// `x_rad` and `y_rad` source pixels.
fn convolution_taps(x_rad: f64, y_rad: f64) -> usize {
    ((4.0 + 2.0 * x_rad.max(y_rad)) as usize).saturating_add(8)
}

/// `GDALResampleChunk_ConvolutionT`: the values of the destination block, in the work type.
fn convolution<T: ConvSrc>(method: Method, a: &Args, chunk: &[T]) -> Vec<f64> {
    let radius = method.radius() as f64;
    let neg = matches!(method, Method::Cubic | Method::Lanczos);
    let rescale = matches!(method, Method::Cubic | Method::Lanczos | Method::CubicSpline);
    let mul = if rescale && T::FLOAT { 2.0 } else { 1.0 };
    let nodata = a.nodata.unwrap_or(0.0);
    let replace = Replace::new(a.dt, a.nodata, T::SINGLE);
    let dst_w = (a.dx1 - a.dx0) as usize;
    let dst_h = (a.dy1 - a.dy0) as usize;
    let x_scale = 1.0 / a.rx;
    let x_sw = if x_scale >= 1.0 { 1.0 } else { x_scale };
    let x_rad = radius / x_sw;
    let y_scale = 1.0 / a.ry;
    let y_sw = if y_scale >= 1.0 { 1.0 } else { y_scale };
    let y_rad = radius / y_sw;
    let (xn, ny) = (a.cxn as usize, a.cyn as usize);
    // GDAL 3.13 skips NaN values of a masked floating-point chunk holding any.
    let nan = a.nan_aware && T::FLOAT && a.mask.is_some() && chunk.iter().any(|v| v.d().is_nan());
    let mut hf = vec![0.0f64; ny * dst_w];
    let mut hm = if a.mask.is_some() { vec![0u8; ny * dst_w] } else { Vec::new() };
    let taps = convolution_taps(x_rad, y_rad);

    // First pass: horizontal filter. The weights of each destination column are computed as
    // GDAL computes them, then applied row by row (GDAL loops over columns, then rows: each
    // value is computed alike either way).
    let right = a.cx0 + a.cxn;
    let less8 = x_rad < 4.0;
    let mut cols: Vec<(usize, usize)> = Vec::with_capacity(dst_w);
    let mut weights = vec![0.0f64; dst_w * taps];
    for xd in a.dx0..a.dx1 {
        let c = (xd as f64 + 0.5) * a.rx + a.sdx;
        let mut s0 = (c - x_rad + 0.5).floor() as i64;
        if s0 < a.cx0 {
            s0 = a.cx0;
        }
        let mut s1 = (c + x_rad + 0.5) as i64;
        if s1 > right {
            s1 = right;
        }
        let n = (s1 - s0).max(0) as usize;
        let w = &mut weights[(xd - a.dx0) as usize * taps..][..taps];
        let mut sum = 0.0;
        let mut k = 0usize;
        let mut x = x_sw * ((s0 as f64 - c) + 0.5);
        while (k as i64) < n as i64 - 3 {
            w[k] = x;
            x += x_sw;
            w[k + 1] = x;
            x += x_sw;
            w[k + 2] = x;
            x += x_sw;
            w[k + 3] = x;
            x += x_sw;
            sum += filter4(method, &mut w[k..k + 4]);
            k += 4;
        }
        while k < n {
            let v = filter(method, x);
            w[k] = v;
            sum += v;
            k += 1;
            x += x_sw;
        }
        if a.mask.is_none() && sum != 0.0 {
            let inv = 1.0 / (mul * sum);
            for v in w.iter_mut().take(n) {
                *v *= inv;
            }
        }
        cols.push(((s0 - a.cx0) as usize, n));
    }
    // GDAL's SSE2 code filters rows three at a time, then the last ones alone.
    let triples = ny / 3 * 3;
    // Each source row `r` filtered into `out` and, with a mask, its validity into `hrow`.
    rows_in_pieces(&mut hf, a.mask.map(|_| hm.as_mut_slice()), dst_w, a.pieces, (), move |_, r, out, hrow| {
        let row = &chunk[r * xn..(r + 1) * xn];
        match a.mask.zip(hrow) {
            None => {
                for (col, (o, &(off, n))) in out.iter_mut().zip(&cols).enumerate() {
                    let w = &weights[col * taps..][..taps];
                    let p = &row[off..off + n];
                    *o = if !T::SSE {
                        scale_h(h_generic(p, w, n), mul, neg, p)
                    } else if r >= triples {
                        h_sse_row(p, w, n)
                    } else if n == 4 {
                        h_sse_count4(p, w)
                    } else if less8 {
                        h_sse_less8(p, w, n)
                    } else {
                        h_sse_3rows(p, w, n)
                    };
                }
            }
            Some((mask, hrow)) => {
                let mrow = &mask[r * xn..(r + 1) * xn];
                for (col, ((o, valid), &(off, n))) in out.iter_mut().zip(hrow.iter_mut()).zip(&cols).enumerate() {
                    let m = &mrow[off..off + n];
                    if neg && longest_valid(m.iter().map(|v| *v != 0)) < n as i64 / 2 {
                        *o = 0.0;
                        *valid = 0;
                        continue;
                    }
                    let (v, ws) = h_masked(&row[off..], m, &weights[col * taps..][..taps], n, nan);
                    if ws > 0.0 {
                        *o = v / ws;
                        *valid = 1;
                    } else {
                        *o = 0.0;
                        *valid = 0;
                    }
                }
            }
        }
    });

    // Second pass: vertical filter.
    let mut out = vec![0.0f64; dst_h * dst_w];
    let bottom = a.cy0 + a.cyn;
    // The SSE2 code of 8 columns (`GDALResampleConvolutionVertical_8cols`) for a work type of
    // `float`, unless the source is `float` and its sums are rescaled.
    let eight = T::SINGLE && (!rescale || T::SSE);
    let invalid_fill = if a.integer_nodata.is_some() { f64::NAN } else { twork(nodata, T::SINGLE) };
    rows_in_pieces(&mut out, None, dst_w, a.pieces, vec![0.0f64; taps], move |w, i, row, _| {
        let yd = a.dy0 + i as i64;
        let c = (yd as f64 + 0.5) * a.ry + a.sdy;
        let mut s0 = (c - y_rad + 0.5).floor() as i64;
        let mut s1 = (c + y_rad + 0.5) as i64;
        if s0 < a.cy0 {
            s0 = a.cy0;
        }
        if s1 > bottom {
            s1 = bottom;
        }
        let n = (s1 - s0).max(0) as usize;
        let mut sum = 0.0;
        let mut k = 0usize;
        let mut y = y_sw * ((s0 as f64 - c) + 0.5);
        while (k as i64) < n as i64 - 3 {
            w[k] = y;
            w[k + 1] = y + y_sw;
            w[k + 2] = y + 2.0 * y_sw;
            w[k + 3] = y + 3.0 * y_sw;
            sum += filter4(method, &mut w[k..k + 4]);
            k += 4;
            y += 4.0 * y_sw;
        }
        while k < n {
            let v = filter(method, y);
            w[k] = v;
            sum += v;
            k += 1;
            y += y_sw;
        }
        let base = (s0 - a.cy0) as usize * dst_w;
        if a.mask.is_none() {
            if sum != 0.0 {
                let inv = 1.0 / (mul * sum);
                for v in w.iter_mut().take(n) {
                    *v *= inv;
                }
            }
            if eight {
                let mut col = 0usize;
                while (col as i64) < dst_w as i64 - 7 {
                    for (k, o) in row[col..col + 8].iter_mut().enumerate() {
                        let mut acc = 0.0f64;
                        let mut j = base + col + k;
                        for wi in w.iter().take(n) {
                            acc += hf[j] * wi;
                            j += dst_w;
                        }
                        *o = replace.apply(acc as f32 as f64);
                    }
                    col += 8;
                }
                for (k, o) in row.iter_mut().enumerate().skip(col) {
                    *o = replace.apply(v_generic(&hf, base + k, dst_w, w, n) as f32 as f64);
                }
            } else {
                let lim = if T::SINGLE { f32::MAX as f64 } else { f64::MAX };
                for (k, o) in row.iter_mut().enumerate() {
                    let mut v = v_generic(&hf, base + k, dst_w, w, n);
                    if v.is_finite() {
                        v = v.clamp(-lim / mul, lim / mul) * mul;
                    } else if neg && v.is_nan() {
                        // As GDAL: NaN checks down the column, signs along the row.
                        let at = |i: usize| hf.get(base + k + i).copied().unwrap_or(f64::NAN);
                        let positive = hf[base + k] >= 0.0;
                        let mut keep = true;
                        for i in 0..n {
                            if hf[base + k + i * dst_w].is_nan() || (at(i) >= 0.0) != positive {
                                keep = false;
                                break;
                            }
                        }
                        if keep {
                            v = hf[base + k];
                        }
                    }
                    *o = replace.apply(twork(v, T::SINGLE));
                }
            }
        } else {
            for (k, o) in row.iter_mut().enumerate() {
                let (mut v, mut ws) = (0.0, 0.0);
                let mut j = base + k;
                let (mut run, mut best) = (0i64, 0i64);
                for wi in w.iter().take(n) {
                    let dw = wi * hm[j] as f64;
                    if neg {
                        if hm[j] != 0 {
                            run += 1;
                        } else if run > 0 {
                            best = best.max(run);
                            run = 0;
                        }
                    }
                    v += hf[j] * dw;
                    ws += dw;
                    j += dst_w;
                }
                if neg && best.max(run) < n as i64 / 2 {
                    *o = invalid_fill;
                    continue;
                }
                *o = if ws > 0.0 { replace.apply(twork(v / ws, T::SINGLE)) } else { invalid_fill };
            }
        }
    });
    out
}

/// A work value of the average kernel: `GByte` and `GUInt16` (integer sums and rounding),
/// `float` and `double`.
trait AvgSrc: Copy + Send + Sync + PartialEq {
    const INT: bool;
    const SINGLE: bool;
    fn d(self) -> f64;
    /// The value of an integer type, small enough for four to be summed.
    fn int(self) -> i32 {
        self.d() as i32
    }
    /// `static_cast<T>` of a `double`.
    fn cast(v: f64) -> Self;
}

impl AvgSrc for u8 {
    const INT: bool = true;
    const SINGLE: bool = true;
    fn d(self) -> f64 {
        self as f64
    }
    fn int(self) -> i32 {
        self.into()
    }
    fn cast(v: f64) -> Self {
        v as u8
    }
}

impl AvgSrc for u16 {
    const INT: bool = true;
    const SINGLE: bool = true;
    fn d(self) -> f64 {
        self as f64
    }
    fn int(self) -> i32 {
        self.into()
    }
    fn cast(v: f64) -> Self {
        v as u16
    }
}

impl AvgSrc for f32 {
    const INT: bool = false;
    const SINGLE: bool = true;
    fn d(self) -> f64 {
        self as f64
    }
    fn cast(v: f64) -> Self {
        v as f32
    }
}

impl AvgSrc for f64 {
    const INT: bool = false;
    const SINGLE: bool = false;
    fn d(self) -> f64 {
        self
    }
    fn cast(v: f64) -> Self {
        v
    }
}

/// `ComputeIntegerRMS`: the integer whose square is closest to `sum / weight`.
fn integer_rms(sum: f64, weight: f64, max: f64) -> f64 {
    let q = sum / weight;
    let mut rms = q.sqrt().min(max).trunc();
    if 2.0 * rms * (rms + 1.0) + 1.0 < 2.0 * q {
        rms += 1.0;
    }
    rms
}

/// `ComputeIntegerRMS_4values<GByte, int>`.
fn integer_rms4_u8(sum_squares: i64) -> f64 {
    let q = (sum_squares + 1) / 4;
    let mut rms = ((q as f32).sqrt() as u8) as i64;
    if rms * (rms + 1) < q {
        rms += 1;
    }
    rms as f64
}

/// `ComputeIntegerRMS_4values<GUInt16, double>`.
fn integer_rms4_u16(sum_squares: f64) -> f64 {
    let q = sum_squares * 0.25;
    let mut rms = (q.sqrt() as u16) as u64;
    if rms * (rms + 1) < (q + 0.25) as u64 {
        rms += 1;
    }
    rms as f64
}

/// The `float` arithmetic of the 2x2 RMS of `float` values.
fn rms4_f32(v: [f32; 4]) -> f32 {
    let max = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    if max == 0.0 {
        0.0
    } else if max.is_infinite() {
        (v[0] + v[1] + v[2] + v[3]).abs()
    } else {
        let inv = 1.0f32 / max;
        let sq = |x: f32| (x * inv) * (x * inv);
        max * (0.25f32 * (sq(v[0]) + sq(v[1]) + sq(v[2]) + sq(v[3]))).sqrt()
    }
}

fn rms4_f64(v: [f64; 4]) -> f64 {
    let max = v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    if max == 0.0 {
        0.0
    } else if max.is_infinite() {
        (v[0] + v[1] + v[2] + v[3]).abs()
    } else {
        let inv = 1.0 / max;
        let sq = |x: f64| (x * inv) * (x * inv);
        max * (0.25 * (sq(v[0]) + sq(v[1]) + sq(v[2]) + sq(v[3]))).sqrt()
    }
}

/// GDAL 3.13.3's Average/RMS footprint along one axis.
fn average_span(start: f64, end: f64, min: i64, max: i64) -> (i64, i64) {
    let first = ((start + 1e-8) as i64).max(min);
    let mut last = (end - 1e-8).ceil() as i64;
    if last == first {
        last += 1;
    }
    (first, last.min(max))
}

/// GDAL 3.13.3's palette branch of `GDALResampleChunk_AverageOrRMS_T`.
///
/// Each intersecting pixel contributes equally. Alpha zero and the declared nodata
/// index exclude an entry from both the footprint and the RGB nearest-color search.
/// As GDAL's `GDALResampleChunk_AverageOrRMS_T` palette branch does, mixed validity
/// masks are ignored here; `read_blocks` separately skips wholly invalid RasterIO blocks.
fn average_palette<T: AvgSrc>(rms: bool, a: &Args, chunk: &[T], palette: &[[u8; 4]]) -> Vec<f64> {
    let nodata = a.nodata.map(T::cast).map(AvgSrc::d);
    let excluded = nodata.filter(|_| a.nodata.is_some_and(|v| v >= 0.0)).map(|v| v as usize);
    let fill = nodata.unwrap_or_else(|| palette.iter().position(|entry| entry[3] == 0).unwrap_or(0) as f64);
    let usable = |index: usize, entry: &[u8; 4]| entry[3] != 0 && excluded != Some(index);
    let spans = |dst: i64, offset: f64, ratio: f64, min: i64, len: i64| {
        let (first, last) = average_span(offset + dst as f64 * ratio, offset + (dst + 1) as f64 * ratio, min, min + len);
        (first - min) as usize..(last - min) as usize
    };
    let cols: Vec<_> = (a.dx0..a.dx1).map(|x| spans(x, a.sdx, a.rx, a.cx0, a.cxn)).collect();
    let mut out = Vec::with_capacity(cols.len() * (a.dy1 - a.dy0) as usize);
    for y in a.dy0..a.dy1 {
        let rows = spans(y, a.sdy, a.ry, a.cy0, a.cyn);
        for cols in &cols {
            let mut sums = [0u64; 3];
            let mut count = 0u64;
            for row in rows.clone() {
                let start = row * a.cxn as usize;
                for sample in &chunk[start + cols.start..start + cols.end] {
                    let value = sample.d();
                    if !(0.0..palette.len() as f64).contains(&value) {
                        continue;
                    }
                    let index = value as usize;
                    let entry = &palette[index];
                    if usable(index, entry) {
                        for (sum, &channel) in sums.iter_mut().zip(entry) {
                            let channel = u64::from(channel);
                            *sum += if rms { channel * channel } else { channel };
                        }
                        count += 1;
                    }
                }
            }
            if count == 0 {
                out.push(fill);
                continue;
            }
            let rgb = sums.map(|sum| {
                if rms {
                    // GDAL divides the integer sum of squares before taking its root.
                    ((sum / count) as f64).sqrt().round() as i32
                } else {
                    ((sum + count / 2) / count) as i32
                }
            });
            // Search every eligible entry, including colors absent from the footprint.
            // A strict comparison preserves the first index on duplicate colors or ties.
            let (mut best, mut best_distance) = (0, i32::MAX);
            for (index, entry) in palette.iter().enumerate().filter(|(i, entry)| usable(*i, entry)) {
                let distance = rgb.iter().zip(entry).map(|(&target, &channel)| (target - i32::from(channel)).pow(2)).sum();
                if distance < best_distance {
                    best = index;
                    best_distance = distance;
                    if distance == 0 {
                        break;
                    }
                }
            }
            out.push(T::cast(best as f64).d());
        }
    }
    out
}

/// `GDALResampleChunk_AverageOrRMS_T`: the values of the destination block, in the work type. `each`
/// gets them in order, up to `rows` rows at a time.
fn average<T: AvgSrc>(rms: bool, a: &Args, chunk: &[T], rows: usize, each: &mut dyn FnMut(&[f64])) {
    let has_nd = a.nodata.is_some();
    let nd = a.nodata.unwrap_or(0.0);
    let nd_t = T::cast(if has_nd { nd } else { 0.0 });
    let rep_t = T::cast(if has_nd { replacement_value(a.dt, nd) } else { 0.0 });
    let xn = a.cxn as usize;
    let (right, bottom) = (a.cx0 + a.cxn, a.cy0 + a.cyn);
    let dst_w = (a.dx1 - a.dx0) as usize;
    let dst_h = (a.dy1 - a.dy0) as usize;
    // Per destination column: the source columns, the weights of the first and last, and the
    // sum of the weights.
    let mut xs: Vec<(usize, usize, f64, f64, f64)> = Vec::with_capacity(dst_w);
    let mut two = true;
    let mut last = -1i64;
    for xd in a.dx0..a.dx1 {
        let f0 = a.sdx + xd as f64 * a.rx;
        let f1 = a.sdx + (xd + 1) as f64 * a.rx;
        let (s0, s1) = average_span(f0, f1, a.cx0, right);
        let lw = if s1 == s0 + 1 { 1.0 } else { 1.0 - (f0 - s0 as f64) };
        let rw = 1.0 - (s1 as f64 - f1);
        let mut full = lw;
        if s0 + 1 < s1 {
            full += (s1 - s0 - 2) as f64;
            full += rw;
        }
        if s1 - s0 != 2 || (last >= 0 && last != s0) {
            two = false;
        }
        last = s1;
        xs.push(((s0 - a.cx0) as usize, (s1 - a.cx0) as usize, lw, rw, full));
    }
    let sq = |v: f64| v * v;
    // Each run of rows is written over the one before.
    let (xs, rows) = (xs.as_slice(), rows.clamp(1, dst_h.max(1)));
    let mut out = vec![0.0f64; rows * dst_w];
    for first in (0..dst_h).step_by(rows) {
        let run = &mut out[..rows.min(dst_h - first) * dst_w];
        rows_in_pieces(run, None, dst_w, a.pieces, (), move |_, i, row, _| {
            let yd = a.dy0 + (first + i) as i64;
            let f0 = a.sdy + yd as f64 * a.ry;
            let f1 = a.sdy + (yd + 1) as f64 * a.ry;
            let (s0, s1) = average_span(f0, f1, a.cy0, bottom);
            if two && s1 == s0 + 2 && a.mask.is_none() {
                // A factor of 2 with regular spacing and no nodata: GDAL's optimized cases. The two
                // source rows are sliced to the row's columns first, so that each index is checked
                // against its row's slice.
                let base = (s0 - a.cy0) as usize * xn + xs[0].0;
                let n = 2 * row.len();
                let (upper, lower) = (&chunk[base..base + n], &chunk[base + xn..base + xn + n]);
                if T::INT && !rms {
                    // Summed as integers, which the compiler does several at once.
                    for ((o, u), l) in row.iter_mut().zip(upper.as_chunks::<2>().0).zip(lower.as_chunks::<2>().0) {
                        let sum = u[0].int() + u[1].int() + l[0].int() + l[1].int();
                        *o = f64::from((sum + 2) / 4);
                    }
                    return;
                }
                let px = |i: usize| -> [T; 4] { [upper[2 * i], upper[2 * i + 1], lower[2 * i], lower[2 * i + 1]] };
                for (i, o) in row.iter_mut().enumerate() {
                    let v = px(i);
                    *o = if T::INT {
                        let s = sq(v[0].d()) + sq(v[1].d()) + sq(v[2].d()) + sq(v[3].d());
                        if std::mem::size_of::<T>() == 1 { integer_rms4_u8(s as i64) } else { integer_rms4_u16(s) }
                    } else if T::SINGLE {
                        let f = v.map(|x| x.d() as f32);
                        if rms {
                            rms4_f32(f) as f64
                        } else if i < dst_w / 4 * 4 {
                            // AverageFloatSSE2: four at a time.
                            ((0.25f32 * f[0] + 0.25f32 * f[2]) + (0.25f32 * f[1] + 0.25f32 * f[3])) as f64
                        } else {
                            (0.25f32 * f[0] + 0.25f32 * f[1] + 0.25f32 * f[2] + 0.25f32 * f[3]) as f64
                        }
                    } else {
                        let f = v.map(|x| x.d());
                        if rms {
                            rms4_f64(f)
                        } else if i < dst_w / 2 * 2 {
                            // AverageDoubleSSE2: two at a time.
                            (0.25 * f[0] + 0.25 * f[2]) + (0.25 * f[1] + 0.25 * f[3])
                        } else {
                            0.25 * f[0] + 0.25 * f[1] + 0.25 * f[2] + 0.25 * f[3]
                        }
                    };
                }
                return;
            }
            let bottom_w = if s0 + 1 == s1 { 1.0 } else { 1.0 - (f0 - s0 as f64) };
            let top_w = 1.0 - (s1 as f64 - f1);
            let (y0, y1) = ((s0 - a.cy0) as usize, (s1 - a.cy0) as usize);
            let mut full_col = bottom_w;
            if y0 + 1 < y1 {
                full_col += (y1 - y0 - 2) as f64;
                full_col += top_w;
            }
            for (i, o) in row.iter_mut().enumerate() {
                let (l, r, lw, rw, full) = xs[i];
                let (total, total_w, mul) = match a.mask {
                    None => {
                        let (mul, inv) = if T::INT {
                            (1.0, 1.0)
                        } else if rms {
                            let mut m = 0.0f64;
                            for yy in y0..y1 {
                                for v in &chunk[yy * xn + l..yy * xn + r] {
                                    let x = if T::SINGLE { (v.d() as f32).abs() as f64 } else { v.d().abs() };
                                    m = m.max(x);
                                }
                            }
                            (m, if m > 0.0 && m.is_finite() { 1.0 / m } else { 1.0 })
                        } else {
                            let m = ((y1 - y0) * (r - l)) as f64;
                            (m, 1.0 / m)
                        };
                        let term = |v: T| if rms { sq(v.d() * inv) } else { v.d() * inv };
                        let mut total = 0.0;
                        let mut counter = (y1 - y0) as i64 - 1;
                        let mut wy = bottom_w;
                        let mut yy = y0;
                        loop {
                            let p = &chunk[yy * xn..];
                            let mut line = term(p[l]) * lw;
                            if l + 1 < r {
                                for v in &p[l + 1..r - 1] {
                                    line += term(*v);
                                }
                                line += term(p[r - 1]) * rw;
                            }
                            total += line * wy;
                            counter -= 1;
                            if counter < 0 {
                                break;
                            }
                            yy += 1;
                            wy = if counter == 0 { top_w } else { 1.0 };
                        }
                        (total, full * full_col, mul)
                    }
                    Some(mask) => {
                        let mut count = 0usize;
                        let (mut total, mut total_w) = (0.0, 0.0);
                        let term = |v: T| if rms { sq(v.d()) } else { v.d() };
                        for yy in y0..y1 {
                            let p = &chunk[yy * xn..];
                            let m = &mask[yy * xn..];
                            let (mut line, mut line_w) = (0.0, 0.0);
                            if m[l] != 0 {
                                count += 1;
                                line_w = lw;
                                line = term(p[l]) * lw;
                            }
                            if l + 1 < r {
                                for ix in l + 1..r - 1 {
                                    if m[ix] != 0 {
                                        count += 1;
                                        line_w += 1.0;
                                        line += term(p[ix]);
                                    }
                                }
                                if m[r - 1] != 0 {
                                    count += 1;
                                    line_w += rw;
                                    line += term(p[r - 1]) * rw;
                                }
                            }
                            let wy = if yy == y0 {
                                bottom_w
                            } else if yy + 1 == y1 {
                                top_w
                            } else {
                                1.0
                            };
                            total += line * wy;
                            total_w += line_w * wy;
                        }
                        if count == 0 {
                            *o = if a.integer_nodata.is_some() { f64::NAN } else { nd_t.d() };
                            continue;
                        }
                        (total, total_w, 1.0)
                    }
                };
                let v = if T::INT {
                    if rms {
                        T::cast(integer_rms(total, total_w, if std::mem::size_of::<T>() == 1 { 255.0 } else { 65535.0 }))
                    } else {
                        T::cast(total / total_w + 0.5)
                    }
                } else if rms {
                    T::cast(mul * (total / total_w).sqrt())
                } else {
                    T::cast(mul * (total / total_w))
                };
                *o = if has_nd && v == nd_t { rep_t.d() } else { v.d() };
            }
        });
        each(run);
    }
}

/// `GDALResampleChunk_ModeT`.
fn mode<T: Sample>(a: &Args, chunk: &[T]) -> Vec<T> {
    let has_nd = a.nodata.is_some();
    let nd_t = T::exact_nodata(a.integer_nodata).unwrap_or_else(|| T::mode_nodata(a.nodata));
    let xn = a.cxn as usize;
    let (right, bottom) = (a.cx0 + a.cxn, a.cy0 + a.cyn);
    let window = |d: i64, ratio: f64, delta: f64, c0: i64, end: i64| {
        let mut s0 = (delta + d as f64 * ratio + 1e-8) as i64;
        if s0 < c0 {
            s0 = c0;
        }
        let mut s1 = (delta + (d + 1) as f64 * ratio - 1e-8).ceil() as i64;
        if s1 == s0 {
            s1 += 1;
        }
        if s1 > end {
            s1 = end;
        }
        ((s0 - c0) as usize, (s1 - c0) as usize)
    };
    let byte = T::DT == DataType::U8;
    let dst_w = (a.dx1 - a.dx0) as usize;
    let mut out = vec![T::default(); dst_w * (a.dy1 - a.dy0) as usize];
    let scratch = (Vec::<T>::new(), Vec::<u32>::new(), [0u32; 256]);
    // Not `move`: measured to run more instructions when it holds its values.
    rows_in_pieces(&mut out, None, dst_w, a.pieces, scratch, |(vals, counts, hist), y, row, _| {
        let yd = a.dy0 + y as i64;
        let (y0, y1) = window(yd, a.ry, a.sdy, a.cy0, bottom);
        for (o, xd) in row.iter_mut().zip(a.dx0..a.dx1) {
            let (x0, x1) = window(xd, a.rx, a.sdx, a.cx0, right);
            if byte {
                hist.fill(0);
                let (mut best, mut best_count) = (None, 0u32);
                for yy in y0..y1 {
                    for v in &chunk[yy * xn + x0..yy * xn + x1] {
                        if !has_nd || *v != nd_t {
                            let k = v.to_f64() as usize;
                            hist[k] += 1;
                            if hist[k] > best_count {
                                best = Some(*v);
                                best_count = hist[k];
                            }
                        }
                    }
                }
                *o = best.unwrap_or(nd_t);
            } else {
                vals.clear();
                counts.clear();
                let mut i_max = 0usize;
                for yy in y0..y1 {
                    for x in x0..x1 {
                        if a.mask.is_some_and(|m| m[yy * xn + x] == 0) {
                            continue;
                        }
                        let v = chunk[yy * xn + x];
                        match vals.iter().position(|w| w.same(v)) {
                            Some(i) => {
                                counts[i] += 1;
                                if counts[i] > counts[i_max] {
                                    i_max = i;
                                }
                            }
                            None => {
                                if vals.is_empty() {
                                    i_max = 0;
                                }
                                vals.push(v);
                                counts.push(1);
                            }
                        }
                    }
                }
                *o = if vals.is_empty() { nd_t } else { vals[i_max] };
            }
        }
    });
    out
}

/// `GDALResampleChunk_NearT`.
/// `GDALResampleChunk_Gauss` without a color table: a 3x3, 5x5 or 7x7 binomial kernel (by the
/// vertical ratio, for both axes) centred on the source pixels a destination pixel covers, its
/// integer weights summed over the pixels the mask leaves valid; the nodata value (0 without
/// one) where none is. The window's fraction (`dfSrcXDelta`) plays no part.
fn gauss(a: &Args, chunk: &[f64]) -> Vec<f64> {
    const M3: [i64; 9] = [1, 2, 1, 2, 4, 2, 1, 2, 1];
    const M5: [i64; 25] = [1, 4, 6, 4, 1, 4, 16, 24, 16, 4, 6, 24, 36, 24, 6, 4, 16, 24, 16, 4, 1, 4, 6, 4, 1];
    const M7: [i64; 49] = [
        1, 6, 15, 20, 15, 6, 1, 6, 36, 90, 120, 90, 36, 6, 15, 90, 225, 300, 225, 90, 15, 20, 120, 300, 400, 300, 120, 20, 15, 90, 225,
        300, 225, 90, 15, 6, 36, 90, 120, 90, 36, 6, 1, 6, 15, 20, 15, 6, 1,
    ];
    let factor = (0.5 + a.ry) as i64;
    let (dim, matrix): (i64, &[i64]) = if factor <= 2 {
        (3, &M3)
    } else if factor <= 4 {
        (5, &M5)
    } else {
        (7, &M7)
    };
    let nodata = a.nodata.unwrap_or(0.0);
    // The source span of destination pixel `d` along an axis, and the kernel's shift into it.
    let span = |d: i64, ratio: f64, c0: i64, c1: i64, last: bool| {
        let mut s0 = (0.5 + d as f64 * ratio) as i64;
        let mut s1 = (0.5 + (d + 1) as f64 * ratio) as i64 + 1;
        if s0 < c0 {
            s0 = c0;
            s1 += 1;
        }
        let size = s1 - s0;
        s0 = s0 + size / 2 - dim / 2;
        s1 = s0 + dim;
        if s1 > c1 || (ratio > 1.0 && last) {
            s1 = c1.min(s0 + dim);
        }
        let mut shift = 0;
        if s0 < c0 {
            shift = c0 - s0;
            s0 = c0;
        }
        (s0, s1, shift)
    };
    let dst_w = (a.dx1 - a.dx0) as usize;
    let mut out = vec![0.0f64; dst_w * (a.dy1 - a.dy0) as usize];
    rows_in_pieces(&mut out, None, dst_w, a.pieces, (), move |_, r, row, _| {
        let dy = a.dy0 + r as i64;
        let (y0, y1, sy) = span(dy, a.ry, a.cy0, a.cy0 + a.cyn, dy == a.ovr.1 - 1);
        for (o, dx) in row.iter_mut().zip(a.dx0..a.dx1) {
            let (x0, x1, sx) = span(dx, a.rx, a.cx0, a.cx0 + a.cxn, dx == a.ovr.0 - 1);
            let mut total = 0.0f64;
            let mut count: i64 = 0;
            for (j, y) in (y0..y1).enumerate() {
                let weights = (sy + j as i64) * dim + sx;
                for (i, x) in (x0..x1).enumerate() {
                    let k = ((y - a.cy0) * a.cxn + (x - a.cx0)) as usize;
                    if a.mask.is_none_or(|m| m[k] != 0) {
                        let w = matrix[(weights + i as i64) as usize];
                        total += chunk[k] * w as f64;
                        count += w;
                    }
                }
            }
            *o = if count == 0 { if a.integer_nodata.is_some() { f64::NAN } else { nodata } } else { total / count as f64 };
        }
    });
    out
}

fn near<T: Copy + Default + Send + Sync>(a: &Args, chunk: &[T]) -> Vec<T> {
    let xn = a.cxn as usize;
    let xs: Vec<usize> = (a.dx0..a.dx1).map(|x| ((0.5 + x as f64 * a.rx) as i64).max(a.cx0) as usize - a.cx0 as usize).collect();
    let mut out = vec![T::default(); xs.len() * (a.dy1 - a.dy0) as usize];
    rows_in_pieces(&mut out, None, xs.len(), a.pieces, (), move |_, y, row, _| {
        let sy = ((0.5 + (a.dy0 + y as i64) as f64 * a.ry) as i64).max(a.cy0) as usize - a.cy0 as usize;
        let src = &chunk[sy * xn..];
        for (o, x) in row.iter_mut().zip(&xs) {
            *o = src[*x];
        }
    });
    out
}

/// The source window in the work type: the window itself when it is of that type.
fn as_work<T: Sample, W: bytemuck::Pod>(win: &[T], f: impl Fn(&T) -> W) -> std::borrow::Cow<'_, [W]> {
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<W>() {
        std::borrow::Cow::Borrowed(bytemuck::cast_slice(win))
    } else {
        std::borrow::Cow::Owned(win.iter().map(f).collect())
    }
}

/// What the kernels that compute in a work type ([`work`], not nearest neighbour nor mode) make of
/// one destination block of one band, before its conversion to the destination's type: the values,
/// and whether the work type is single precision for that conversion ([`Sample::from_work`]).
///
/// `each` gets the values, in order: averages up to `rows` rows at a time (those of a palette's colors
/// excepted), the others all at once.
fn work_values<T: Sample>(
    method: Method,
    wt: Work,
    a: &Args,
    win: &[T],
    palette: &[[u8; 4]],
    rows: usize,
    mut each: impl FnMut(&[f64], bool),
) {
    fn run<W: ConvSrc + AvgSrc>(m: Method, a: &Args, w: &[W], palette: &[[u8; 4]], rows: usize, each: &mut dyn FnMut(&[f64])) {
        let rms = m == Method::Rms;
        if !matches!(m, Method::Average | Method::Rms) {
            let mut vals = convolution(m, a, w);
            // Kernels that overshoot (bilinear does not) are kept within the samples' bits.
            if let Some(max) = a.max
                && matches!(m, Method::Cubic | Method::CubicSpline | Method::Lanczos)
            {
                vals.iter_mut().filter(|v| **v > max).for_each(|v| *v = max);
            }
            each(&vals);
        } else if palette.is_empty() {
            average(rms, a, w, rows, each);
        } else {
            each(&average_palette(rms, a, w, palette));
        }
    }
    if method == Method::Gauss {
        // A `double` buffer, converted to the overview's type by `GDALCopyWords`.
        return each(&gauss(a, &as_work(win, |v| v.to_f64())), false);
    }
    let mut each = |vals: &[f64]| each(vals, wt != Work::F64);
    match wt {
        Work::U8 => run(method, a, &as_work(win, |v| v.to_f64() as u8), palette, rows, &mut each),
        Work::U16 => run(method, a, &as_work(win, |v| v.to_f64() as u16), palette, rows, &mut each),
        Work::F32 => run(method, a, &as_work(win, |v| v.to_f64() as f32), palette, rows, &mut each),
        Work::F64 => run(method, a, &as_work(win, |v| v.to_f64()), palette, rows, &mut each),
    }
}

/// Resamples one destination block of one band from its source window (`win`, in the source
/// type), as the job of `GDALRegenerateOverviewsMultiBand` does.
fn resample_block<T: Sample>(method: Method, a: &Args, win: &[T], palette: &[[u8; 4]]) -> Vec<T> {
    let Some(wt) = work(method, T::DT) else {
        return if method == Method::Mode { mode(a, win) } else { near(a, win) };
    };
    let mut out = Vec::new();
    work_values(method, wt, a, win, palette, usize::MAX, |vals, single| {
        // The kernels leave NaN where the exact nodata value goes. Without one, the loop has no such test,
        // which would keep it from converting several values at once.
        match T::exact_nodata(a.integer_nodata) {
            Some(exact) => out.extend(vals.iter().map(|&v| if v.is_nan() { exact } else { T::from_work(v, single) })),
            None => out.extend(vals.iter().map(|&v| T::from_work(v, single))),
        }
    });
    out
}

/// What `GDALRegenerateOverviewsMultiBand` weights each band of a level by when it resamples
/// with a mask (`pabyChunkNodataMask`): a band that is a mask band (`IsMaskBand`: an alpha band)
/// by its own values, the others by their mask band (`GetMaskBand`) — the per-dataset mask
/// first, then the nodata mask, then the alpha band (of two- or four-band rasters), else 255.
/// It does so for every method but nearest neighbour, when the first band is a mask band or
/// its mask is not all valid.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Weights<'a> {
    /// The alpha band (0-based).
    pub(crate) alpha: Option<usize>,
    /// Whether the alpha band is the other bands' mask band (two or four bands, the alpha band
    /// Byte or UInt16, `GDALRasterBand::GetMaskBand`).
    pub(crate) alpha_masks: bool,
    /// The per-dataset mask over the source rows given, as GDAL reads it (0 for invalid).
    pub(crate) mask: Option<&'a [u8]>,
}

/// The weights of a band, by kind.
enum BandWeight {
    Own,
    Dataset,
    Nodata,
    Alpha(usize),
    AllValid,
}

impl Weights<'_> {
    /// `bUseNoDataMask`, and each band's weights.
    fn kinds<T: Sample>(&self, method: Method, bands: usize, nodata: Option<f64>) -> Option<Vec<BandWeight>> {
        let has_nodata = nodata.is_some_and(T::nodata_in_range);
        let alpha_mask = self.alpha.filter(|_| self.alpha_masks);
        let first_masked = self.mask.is_some() || has_nodata || alpha_mask.is_some_and(|a| a != 0);
        if method == Method::Nearest || !(self.alpha == Some(0) || first_masked) {
            return None;
        }
        Some(
            (0..bands)
                .map(|b| {
                    if self.alpha == Some(b) {
                        BandWeight::Own
                    } else if self.mask.is_some() {
                        BandWeight::Dataset
                    } else if has_nodata {
                        BandWeight::Nodata
                    } else if let Some(a) = alpha_mask {
                        BandWeight::Alpha(a)
                    } else {
                        BandWeight::AllValid
                    }
                })
                .collect(),
        )
    }
}

/// A value read as GDAL reads a band into a Byte buffer (`GDALCopyWords`) to use it as a mask.
fn mask_value<T: Sample>(v: T) -> u8 {
    u8::from_work(v.to_f64(), false)
}

/// `GDALRescaledAlphaBand`: a UInt16 alpha band as the other bands' mask, its values above 0
/// at least 1.
fn rescaled_alpha<T: Sample>(v: T) -> u8 {
    if T::DT == DataType::U16 {
        let x = v.to_f64() as u16;
        if x > 0 && x < 257 { 1 } else { (x / 257) as u8 }
    } else {
        mask_value(v)
    }
}

/// Computes one row of destination blocks of `plan.dst`, from `y0`: its rows, band after band.
/// `src` holds `rows` rows of every band of the level before it (band after band, all its
/// columns) from row `row0`, which must include [`Plan::rows`]; `weights.mask`, when given, the
/// same rows. The blocks are computed in parallel on the thread pool; a row of a single block (a
/// band one block wide) in two pieces of its rows ([`row_pieces`]), so that it is computed there
/// too. Each value is computed alone, so it does not depend on the pieces.
#[allow(clippy::too_many_arguments)]
pub(crate) fn block_row(
    plan: &Plan,
    src: &RasterData,
    row0: usize,
    rows: usize,
    bands: usize,
    nodata: Option<f64>,
    weights: Weights,
    y0: usize,
) -> RasterData {
    crate::pixel::map_data!(src, v => block_row_t(plan, v, row0, rows, bands, nodata, weights, y0, Pieces::Pool))
}

/// The pieces of work each block of a row of blocks is computed in.
#[derive(Debug, Clone, Copy)]
enum Pieces {
    /// One, for whole levels, whose rows of blocks are computed in parallel (`level_t`).
    One,
    /// As many as [`row_pieces`] gives for the thread pool's threads: two for a row of a single
    /// block of at least twice [`PIECE_PIXELS`] destination pixels, with a pool of several threads;
    /// one otherwise. The row writer's (`block_row`).
    Pool,
    #[cfg(test)]
    Exactly(usize),
}

/// A row of a single block is split in two from twice this many destination pixels, so that each
/// piece gets about this many ([`row_pieces`]).
const PIECE_PIXELS: usize = 1 << 14;

/// The pieces of work, each of consecutive rows, that each block of `pixels` destination pixels
/// in a row of `blocks` blocks is computed in, with `threads` threads: two for a row of a single
/// block (which would otherwise be computed on the calling thread) of at least twice
/// [`PIECE_PIXELS`] pixels, when there are several threads; one otherwise, as for a row of several
/// blocks, which already run on the thread pool. More pieces cost more processor time than they
/// save: each takes a thread of the pool, which waits for work once done, and on cores running two
/// threads each runs slower.
fn row_pieces(blocks: usize, pixels: usize, threads: usize) -> usize {
    if blocks == 1 && threads > 1 && pixels >= 2 * PIECE_PIXELS { 2 } else { 1 }
}

#[allow(clippy::too_many_arguments)]
fn block_row_t<T: Sample>(
    plan: &Plan,
    src: &[T],
    row0: usize,
    rows: usize,
    bands: usize,
    nodata: Option<f64>,
    weights: Weights,
    y0: usize,
    pieces: Pieces,
) -> Vec<T> {
    let ys = plan.y_span(y0);
    let (sw, dw) = (plan.src.0, plan.dst.0);
    let xs: Vec<Span> =
        (0..dw).step_by(plan.chunk.0).map(|x0| plan.span(x0, plan.chunk.0.min(dw - x0), plan.rx, plan.src.0, plan.dst.0)).collect();
    let kinds = weights.kinds::<T>(plan.method, bands, nodata);
    let blocks = bands * xs.len();
    let threads = if matches!(pieces, Pieces::Pool) { crate::par::threads() } else { 1 };
    let parts = crate::par::map_range(blocks, |j| {
        let (b, xsp) = (j / xs.len(), xs[j % xs.len()]);
        let band_rows = |b: usize| &src[b * sw * rows..(b + 1) * sw * rows];
        let band = band_rows(b);
        let (qx0, qxn) = (xsp.q0 as usize, xsp.qn as usize);
        let ranges: Vec<std::ops::Range<usize>> = (ys.q0 as usize..(ys.q0 + ys.qn) as usize)
            .map(|r| {
                let s = (r - row0) * sw + qx0;
                s..s + qxn
            })
            .collect();
        let mut win: Vec<T> = Vec::with_capacity(qxn * ys.qn as usize);
        for r in &ranges {
            win.extend_from_slice(&band[r.clone()]);
        }
        let mask: Option<Vec<u8>> = kinds.as_ref().map(|k| match k[b] {
            BandWeight::Own => win.iter().map(|v| mask_value(*v)).collect(),
            BandWeight::Dataset => {
                let m = weights.mask.unwrap_or(&[]);
                ranges.iter().flat_map(|r| m[r.clone()].iter().copied()).collect()
            }
            BandWeight::Nodata => {
                let nd = nodata.unwrap_or(0.0);
                win.iter().map(|v| if v.is_nodata(nd) { 0 } else { 255 }).collect()
            }
            BandWeight::Alpha(a) => {
                let alpha = band_rows(a);
                ranges.iter().flat_map(|r| alpha[r.clone()].iter().map(|v| rescaled_alpha(*v))).collect()
            }
            BandWeight::AllValid => vec![255; win.len()],
        });
        let args = Args {
            rx: plan.rx,
            ry: plan.ry,
            sdx: 0.0,
            sdy: 0.0,
            cx0: xsp.q0,
            cxn: xsp.qn,
            cy0: ys.q0,
            cyn: ys.qn,
            dx0: xsp.dst0 as i64,
            dx1: (xsp.dst0 + xsp.dst_n) as i64,
            dy0: ys.dst0 as i64,
            dy1: (ys.dst0 + ys.dst_n) as i64,
            mask: mask.as_deref(),
            nodata,
            integer_nodata: None,
            dt: T::DT,
            max: None,
            nan_aware: plan.nan_aware,
            ovr: (plan.dst.0 as i64, plan.dst.1 as i64),
            pieces: match pieces {
                Pieces::One => 1,
                Pieces::Pool => row_pieces(blocks, xsp.dst_n * ys.dst_n, threads),
                #[cfg(test)]
                Pieces::Exactly(n) => n,
            },
        };
        resample_block(plan.method, &args, &win, &[])
    });
    let n = ys.dst_n;
    let mut out = vec![T::default(); bands * n * dw];
    for (j, part) in parts.into_iter().enumerate() {
        let (b, xsp) = (j / xs.len(), xs[j % xs.len()]);
        for r in 0..n {
            out[b * n * dw + r * dw + xsp.dst0..][..xsp.dst_n].copy_from_slice(&part[r * xsp.dst_n..][..xsp.dst_n]);
        }
    }
    out
}

/// Computes a whole level from the whole level before it (band after band); `weights.mask`, when
/// given, covers that whole level.
pub(crate) fn level(plan: &Plan, src: &RasterData, bands: usize, nodata: Option<f64>, weights: Weights) -> RasterData {
    crate::pixel::map_data!(src, v => level_t(plan, v, bands, nodata, weights))
}

/// The next level of a per-dataset mask (0 for invalid pixels) of size `from`, as GDAL
/// regenerates a mask band's overviews: weighted by its own values (`IsMaskBand`).
pub(crate) fn mask_level(method: Method, src: &[u8], from: (usize, usize), to: (usize, usize), block: usize) -> Vec<u8> {
    let plan = Plan::new(method, from, to, 1, block, DataType::U8);
    let own = Weights { alpha: Some(0), ..Weights::default() };
    level_t(&plan, src, 1, None, own)
}

fn level_t<T: Sample>(plan: &Plan, src: &[T], bands: usize, nodata: Option<f64>, weights: Weights) -> Vec<T> {
    let (dw, total) = plan.dst;
    let starts: Vec<usize> = (0..total).step_by(plan.chunk.1).collect();
    let rows =
        crate::par::map_range(starts.len(), |i| block_row_t(plan, src, 0, plan.src.1, bands, nodata, weights, starts[i], Pieces::One));
    let mut out = vec![T::default(); bands * dw * total];
    for (y0, r) in starts.iter().zip(&rows) {
        let n = plan.chunk.1.min(total - y0);
        for b in 0..bands {
            out[b * dw * total + y0 * dw..][..n * dw].copy_from_slice(&r[b * n * dw..][..n * dw]);
        }
    }
    out
}

/// A read of a floating-point window into a buffer of another size, resampled as GDAL's
/// `GDALRasterBand::RasterIOResampled` (or, `dataset`, `GDALDataset::RasterIOResampled`) does it
/// (gcore/rasterio.cpp): the buffer in blocks of at most about a megapixel of source, each block
/// resampled by the kernels above from the source window around it, with the window's fraction
/// as the kernels' source offset, unless the buffer has a whole-pixel offset in the "virtual"
/// buffer of the whole level, which keeps sub-window reads equal to whole-level ones.
#[derive(Debug, Clone)]
pub(crate) struct ResampledRead {
    pub(crate) method: Method,
    /// The size of the level read (`nRasterXSize`, `nRasterYSize`).
    pub(crate) raster: (usize, usize),
    /// The integer window (`nXOff`, `nYOff`, `nXSize`, `nYSize`).
    pub(crate) window: (i64, i64, i64, i64),
    /// The floating-point window (`dfXOff`, `dfYOff`, `dfXSize`, `dfYSize`).
    pub(crate) fwindow: (f64, f64, f64, f64),
    /// The buffer's width and height.
    pub(crate) buf: (usize, usize),
    /// The band's block width (`nBlockXSize`), which steers the blocks.
    pub(crate) block_width: usize,
    /// Through `GDALDataset::RasterIOResampled`: one overview factor for both axes, no nodata
    /// replacement, and fully masked blocks filled with 0.
    pub(crate) dataset: bool,
    /// The largest value of the band's `NBITS`-bit samples (see [`nbits_max`]), which cubic,
    /// cubic spline and Lanczos results are clamped to.
    pub(crate) max: Option<f64>,
    /// Whether NaN values of a masked floating-point chunk carry no weight, as in GDAL 3.13.
    pub(crate) nan_aware: bool,
}

/// Extra inputs of a single band's kernel. A shared dataset kernel leaves both empty.
#[derive(Clone, Copy, Default)]
pub(crate) struct BandResampling<'a> {
    pub(crate) nodata: Option<f64>,
    pub(crate) integer_nodata: Option<i128>,
    pub(crate) palette: &'a [[u8; 4]],
}

/// One block of a resampled read: its buffer pixels and the source window read for it.
#[derive(Debug, Default, Clone, Copy)]
struct ReadBlock {
    dx0: usize,
    dxn: usize,
    dy0: usize,
    dyn_: usize,
    qx0: i64,
    qxn: i64,
    qy0: i64,
    qyn: i64,
}

struct ReadGeometry {
    rx: f64,
    ry: f64,
    sdx: f64,
    sdy: f64,
    /// The buffer's offset in the virtual buffer, when whole (`nDestXOffVirtual`).
    vx: Option<i64>,
    vy: Option<i64>,
    blocks: Vec<ReadBlock>,
}

impl ResampledRead {
    fn geometry(&self) -> ReadGeometry {
        let (nx, ny, nxs, _) = self.window;
        let (mut fx, mut fy, fxs, fys) = self.fwindow;
        let (bw, bh) = (self.buf.0 as i64, self.buf.1 as i64);
        let (w, h) = (self.raster.0 as i64, self.raster.1 as i64);
        let rx = fxs / bw as f64;
        let ry = fys / bh as f64;
        let virtual_off = |off: f64, ratio: f64| {
            let d = off / ratio;
            ((d - ((d + 0.5) as i64) as f64).abs() < 1e-8).then_some((d + 0.5) as i64)
        };
        let vx = virtual_off(fx, rx);
        if vx.is_some() {
            fx = nx as f64;
        }
        let vy = virtual_off(fy, ry);
        if vy.is_some() {
            fy = ny as f64;
        }
        // Blocks of the buffer reading at most about a megapixel of the source.
        let (mut bx, mut by) = (bw, bh);
        loop {
            let cx = (3 + (bx as f64 * rx) as i64).min(w);
            let cy = (3 + (by as f64 * ry) as i64).min(h);
            if (bx == 1 && by == 1) || cx * cy <= 1024 * 1024 {
                break;
            }
            if cx >= nxs && nxs == self.block_width as i64 && by > 1 {
                by /= 2;
            } else if bx > 1 && (cx > cy || by == 1) {
                bx /= 2;
            } else {
                by /= 2;
            }
        }
        let factor = |r: f64| ((0.5 + r) as i64).max(1);
        let (fxo, fyo) = if self.dataset {
            let f = (((0.5 + rx) as i64).max((0.5 + ry) as i64)).max(1);
            (f, f)
        } else {
            (factor(rx), factor(ry))
        };
        let radius = self.method.radius();
        let span = |d0: i64, n: i64, ratio: f64, off: i64, size: i64, f: i64| {
            let c0 = off + (d0 as f64 * ratio) as i64;
            let c1 = (off + 1 + ((d0 + n) as f64 * ratio).ceil() as i64).min(size);
            let mut q0 = c0 - radius * f;
            let mut qn = c1 - c0 + 2 * radius * f;
            if q0 < 0 {
                qn += q0;
                q0 = 0;
            }
            if qn + q0 > size {
                qn = size - q0;
            }
            (q0, qn)
        };
        let mut blocks = Vec::new();
        let mut dy0 = 0;
        while dy0 < bh {
            let dyn_ = by.min(bh - dy0);
            let (qy0, qyn) = span(dy0, dyn_, ry, ny, h, fyo);
            let mut dx0 = 0;
            while dx0 < bw {
                let dxn = bx.min(bw - dx0);
                let (qx0, qxn) = span(dx0, dxn, rx, nx, w, fxo);
                blocks.push(ReadBlock { dx0: dx0 as usize, dxn: dxn as usize, dy0: dy0 as usize, dyn_: dyn_ as usize, qx0, qxn, qy0, qyn });
                dx0 += bx;
            }
            dy0 += by;
        }
        ReadGeometry { rx, ry, sdx: fx - nx as f64, sdy: fy - ny as f64, vx, vy, blocks }
    }

    /// The source region the read needs, `(x, y, width, height)` in the level's pixels.
    pub(crate) fn region(&self) -> (usize, usize, usize, usize) {
        let g = self.geometry();
        let x0 = g.blocks.iter().map(|b| b.qx0).min().unwrap_or(0).max(0);
        let y0 = g.blocks.iter().map(|b| b.qy0).min().unwrap_or(0).max(0);
        let x1 = g.blocks.iter().map(|b| b.qx0 + b.qxn).max().unwrap_or(0).max(x0);
        let y1 = g.blocks.iter().map(|b| b.qy0 + b.qyn).max().unwrap_or(0).max(y0);
        (x0 as usize, y0 as usize, (x1 - x0) as usize, (y1 - y0) as usize)
    }

    /// About the most bytes the kernels hold for the buffer's rows `rows` beside their source and
    /// output, samples taking `size` bytes: for each block resampled at once, its source window, mask
    /// and work-type copy (or, for mode, the values counted), and a convolution's horizontal pass with
    /// the weights and source span of each column. With them, where the rows of the blocks of `bands`
    /// bands go in the output ([`split_rows`]).
    pub(crate) fn scratch_bytes(&self, rows: &std::ops::Range<usize>, size: usize, bands: usize) -> usize {
        let g = self.geometry();
        let blocks: Vec<&ReadBlock> = g.blocks.iter().filter(|b| rows.contains(&b.dy0)).collect();
        let radius = self.method.radius() as f64;
        let taps = convolution_taps(radius * g.rx.max(1.0), radius * g.ry.max(1.0));
        let largest = blocks.iter().map(|b| {
            let source = (b.qxn.max(0) as usize).saturating_mul(b.qyn.max(0) as usize);
            let columns = if radius > 0.0 {
                b.dxn.saturating_mul((b.qyn.max(0) as usize).saturating_mul(9).saturating_add(taps.saturating_mul(8) + 16))
            } else {
                0
            };
            source.saturating_mul(size + 1 + size.max(4) + 4).saturating_add(columns)
        });
        let slices: usize = blocks.iter().map(|b| if b.dxn == self.buf.0 { 1 } else { b.dyn_ }).sum();
        let places = slices.saturating_mul(bands).saturating_mul(std::mem::size_of::<&mut [u8]>());
        largest.max().unwrap_or(0).saturating_mul(blocks.len().min(crate::par::threads())).saturating_add(places)
    }

    /// The rows of the buffer in the blocks the read resamples them in, top to bottom, each with
    /// the source rows its blocks read: `(rows, (y, height))`, `y` in the level's pixels.
    pub(crate) fn row_blocks(&self) -> Vec<(std::ops::Range<usize>, (usize, usize))> {
        let mut out: Vec<(std::ops::Range<usize>, (usize, usize))> = Vec::new();
        // The blocks of a row of blocks are consecutive and read the same source rows.
        for b in &self.geometry().blocks {
            if out.last().is_none_or(|(rows, _)| rows.start != b.dy0) {
                out.push((b.dy0..b.dy0 + b.dyn_, (b.qy0 as usize, b.qyn as usize)));
            }
        }
        out
    }

    /// Resamples the buffer's rows `rows`, whole blocks of rows of [`ResampledRead::row_blocks`],
    /// from a source `region` holding the source rows they read: those rows of the buffer, band
    /// after band. Stops between block jobs when `cancel` fires.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_rows_cancellable(
        &self,
        src: &RasterData,
        region: (usize, usize, usize, usize),
        bands: usize,
        masks: &[Mask],
        inputs: BandResampling<'_>,
        rows: std::ops::Range<usize>,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> crate::Result<RasterData> {
        let cancel = cancel.filter(|c| !c.is_empty());
        if let Some(c) = cancel {
            c.check()?;
        }
        let len = self.buf.0 * rows.len();
        let mut out = RasterData::new_filled(src.data_type(), bands * len, 0.0);
        self.read_rows_into(src, region, 0..bands, masks, inputs, rows, &mut out, (0, len), cancel)?;
        Ok(out)
    }

    /// Bands `bands` (from 0) of a source `region` of several, resampled as
    /// [`Self::read_rows_cancellable`] does into the buffer `out`, of the source's type or another: the
    /// rows `rows` of the first band from the value `at`, and each band `stride` values after the one
    /// before. `masks` holds the masks of `bands`. As in GDAL 3.13 (`bOperateInBufType`), the kernels work
    /// in the type the *source* sets and their results go to the buffer without passing through the
    /// source's type; the nodata value they keep off is that value in the *buffer's* type, so that a
    /// valid result does not become nodata as it is rounded or clamped to it. Mode computes no value: it
    /// picks one of the source's, converted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_rows_into(
        &self,
        src: &RasterData,
        region: (usize, usize, usize, usize),
        bands: std::ops::Range<usize>,
        masks: &[Mask],
        inputs: BandResampling<'_>,
        rows: std::ops::Range<usize>,
        out: &mut RasterData,
        (at, stride): (usize, usize),
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> crate::Result<()> {
        let n = region.2 * region.3;
        let blocks: Vec<ReadBlock> = self.geometry().blocks.into_iter().filter(|k| rows.contains(&k.dy0)).collect();
        let (buffer, count) = (out.data_type(), bands.len());
        let places = BlockRows::split(out, at, &blocks, count, self.buf.0, rows.start, stride);
        let jobs = (0..count).flat_map(|b| blocks.iter().map(move |k| (b, *k))).zip(places).collect();
        crate::pixel::with_data!(src, v => {
            self.read_blocks(&v[bands.start * n..bands.end * n], region, masks, inputs, jobs, buffer, cancel)
        })
    }

    /// Resamples the blocks of a read ([`Self::read_rows_into`]), each with the band it reads, into their
    /// rows of a buffer of type `buffer`.
    #[allow(clippy::too_many_arguments)]
    fn read_blocks<T: Sample>(
        &self,
        src: &[T],
        region: (usize, usize, usize, usize),
        masks: &[Mask],
        inputs: BandResampling<'_>,
        jobs: Vec<((usize, ReadBlock), BlockRows<'_>)>,
        buffer: DataType,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> crate::Result<()> {
        /// About how many averages are computed before they are stored: 8192, or at least 16 rows
        /// when blocks are wider than 512 values.
        const RUN: usize = 8192;
        let g = self.geometry();
        let (bw, bh) = self.buf;
        let (rx0, ry0, rw, rh) = region;
        let nodata = if self.dataset { None } else { inputs.nodata };
        let integer_nodata = if self.dataset { None } else { T::exact_nodata(inputs.integer_nodata).and(inputs.integer_nodata) };
        let retyped = T::DT != buffer;
        // The nodata value (0 without), and the exact one of 64-bit integers.
        let (missing, exact) = (nodata.unwrap_or(0.0), if self.dataset { None } else { inputs.integer_nodata });
        let exact = exact.filter(|_| matches!(T::DT, DataType::I64 | DataType::U64));
        crate::par::for_each_owned(jobs, |_, ((b, k), mut out)| {
            if cancel.is_some_and(crate::cancel::Cancellation::is_cancelled) {
                return;
            }
            let band = &src[b * rw * rh..(b + 1) * rw * rh];
            let (qx0, qxn, qy0, qyn) = (k.qx0 as usize - rx0, k.qxn as usize, k.qy0 as usize - ry0, k.qyn as usize);
            // The rows of a window as wide as the region follow each other: no copy.
            let win = if qxn == rw {
                std::borrow::Cow::Borrowed(&band[qy0 * rw..(qy0 + qyn) * rw])
            } else {
                let mut win: Vec<T> = Vec::with_capacity(qxn * qyn);
                for r in qy0..qy0 + qyn {
                    win.extend_from_slice(&band[r * rw + qx0..r * rw + qx0 + qxn]);
                }
                std::borrow::Cow::Owned(win)
            };
            // GDAL skips fully masked blocks, and resamples fully valid ones without the mask.
            let mask = match masks.get(b).unwrap_or(&Mask::All).block(&win, (qx0, qy0, qxn, qyn), rw) {
                BlockMask::Valid => None,
                // Mode, which picks a value of the source, has the source's nodata value.
                BlockMask::Masked if retyped && work(self.method, T::DT).is_none() => {
                    let fill: T = stored_nodata(missing, exact);
                    return out.convert(&T::raster(vec![fill; k.dxn * k.dyn_]));
                }
                BlockMask::Masked => return out.fill(missing, exact),
                BlockMask::Mixed(m) => Some(m),
            };
            let args = Args {
                rx: g.rx,
                ry: g.ry,
                sdx: g.sdx,
                sdy: g.sdy,
                cx0: k.qx0 - if g.vx.is_some() { 0 } else { self.window.0 },
                cxn: k.qxn,
                cy0: k.qy0 - if g.vy.is_some() { 0 } else { self.window.1 },
                cyn: k.qyn,
                dx0: k.dx0 as i64 + g.vx.unwrap_or(0),
                dx1: (k.dx0 + k.dxn) as i64 + g.vx.unwrap_or(0),
                dy0: k.dy0 as i64 + g.vy.unwrap_or(0),
                dy1: (k.dy0 + k.dyn_) as i64 + g.vy.unwrap_or(0),
                mask: mask.as_deref(),
                nodata,
                integer_nodata,
                dt: buffer,
                max: self.max,
                nan_aware: self.nan_aware,
                ovr: (g.vx.unwrap_or(0) + bw as i64, g.vy.unwrap_or(0) + bh as i64),
                pieces: 1,
            };
            // GDAL's palette branch uses palette alpha even when the surrounding
            // RasterIO block has a mixed mask. The fully masked block shortcut above still applies.
            match work(self.method, T::DT) {
                Some(wt) => {
                    // Averages a few rows at a time, which stay in the cache until they are stored.
                    let (rows, mut at) = ((RUN / k.dxn.max(1)).max(16), (0, 0));
                    work_values(self.method, wt, &args, &win, inputs.palette, rows, |vals, single| {
                        out.store(&mut at, vals, single, (missing, exact), retyped);
                    });
                }
                None => {
                    let picked = if self.method == Method::Mode { mode(&args, &win) } else { near(&args, &win) };
                    out.convert(&T::raster(picked));
                }
            }
        });
        if let Some(c) = cancel {
            c.check()?;
        }
        Ok(())
    }
}

/// Which pixels of a band of a read's source are valid.
#[derive(Debug, Clone)]
pub(crate) enum Mask {
    All,
    /// Those without this nodata value, or without the exact one of a 64-bit integer band, as
    /// `GDALNoDataMaskBand` tells them: every pixel is valid when the band's type cannot hold the value.
    Nodata(f64, Option<i128>),
    /// Their weights, 0 for an invalid pixel.
    Weights(Vec<u8>),
}

/// The weights of a block's source pixels.
enum BlockMask {
    /// All alike, and not 0.
    Valid,
    /// All 0.
    Masked,
    Mixed(Vec<u8>),
}

impl Mask {
    /// The weights of a block of `(x, y, width, height)` pixels of a source of rows of `row` pixels;
    /// `win` holds the block's values. Each block finds its own nodata pixels, while they are in the
    /// cache: no mask of the source is made.
    fn block<T: Sample>(&self, win: &[T], (x, y, w, h): (usize, usize, usize, usize), row: usize) -> BlockMask {
        fn nodata<T: Copy>(win: &[T], is_nodata: impl Fn(T) -> bool + Copy) -> BlockMask {
            // Counted by pieces, which the compiler does many values at once.
            let count: usize = win.chunks(128).map(|piece| piece.iter().map(|&v| u8::from(is_nodata(v))).sum::<u8>() as usize).sum();
            match count {
                0 => BlockMask::Valid,
                n if n == win.len() => BlockMask::Masked,
                _ => BlockMask::Mixed(win.iter().map(|&v| if is_nodata(v) { 0 } else { 255 }).collect()),
            }
        }
        match self {
            Self::All => BlockMask::Valid,
            &Self::Nodata(_, exact) if exact.is_some() && matches!(T::DT, DataType::I64 | DataType::U64) => {
                T::exact_nodata(exact).map_or(BlockMask::Valid, |exact| nodata(win, |v| v == exact))
            }
            &Self::Nodata(nd, _) if T::nodata_in_range(nd) => nodata(win, |v| v.is_nodata(nd)),
            Self::Nodata(..) => BlockMask::Valid,
            Self::Weights(weights) => {
                let rows = || (y..y + h).map(|r| &weights[r * row + x..][..w]);
                let first = rows().next().and_then(|r| r.first()).copied().unwrap_or(255);
                let alike = |piece: &[u8]| piece.iter().fold(0, |d, v| d | (v ^ first)) == 0;
                match first {
                    _ if !rows().all(|r| r.chunks(256).all(alike)) => BlockMask::Mixed(rows().collect::<Vec<_>>().concat()),
                    0 => BlockMask::Masked,
                    _ => BlockMask::Valid,
                }
            }
        }
    }
}

macro_rules! block_rows {
    ($($variant:ident($t:ty)),*) => {
        /// The rows of a block in the buffer of a read, which the block's thread writes in place.
        enum BlockRows<'a> {
            $($variant(Vec<&'a mut [$t]>),)*
        }

        impl<'a> BlockRows<'a> {
            /// The rows of `blocks`, rows of blocks from left to right, of each of `bands` bands: the
            /// first band's from the value `at` of `out`, which holds the buffer's rows from `first`, of
            /// `bw` values, and each band `stride` values after the one before.
            fn split(
                out: &'a mut RasterData,
                at: usize,
                blocks: &[ReadBlock],
                bands: usize,
                bw: usize,
                first: usize,
                stride: usize,
            ) -> Vec<Self> {
                match out {
                    $(RasterData::$variant(v) => {
                        split_rows(&mut v[at..], blocks, bands, bw, first, stride).into_iter().map(Self::$variant).collect()
                    })*
                }
            }

            /// Writes work values as samples, from the `(row, col)` cursor `at` ([`store_rows`]).
            fn store(&mut self, at: &mut (usize, usize), vals: &[f64], single: bool, nodata: (f64, Option<i128>), retyped: bool) {
                match self {
                    $(Self::$variant(rows) => store_rows(rows, at, vals, single, nodata, retyped),)*
                }
            }

            /// Writes the nodata value everywhere.
            fn fill(&mut self, nodata: f64, exact: Option<i128>) {
                match self {
                    $(Self::$variant(rows) => rows.iter_mut().for_each(|row| row.fill(stored_nodata(nodata, exact))),)*
                }
            }

            /// Writes samples of any type ([`converted`]).
            fn convert(&mut self, data: &RasterData) {
                match (self, data) {
                    $((Self::$variant(rows), RasterData::$variant(v)) => write_rows(rows, &mut (0, 0), v, |v| v),)*
                    (Self::U64(rows), RasterData::I64(v)) => write_rows(rows, &mut (0, 0), v, i64_as_u64),
                    (Self::I64(rows), RasterData::U64(v)) => write_rows(rows, &mut (0, 0), v, u64_as_i64),
                    $((Self::$variant(rows), data) => convert_rows(rows, data),)*
                }
            }
        }
    };
}
block_rows!(U8(u8), I8(i8), U16(u16), I16(i16), U32(u32), I32(i32), U64(u64), I64(i64), F32(f32), F64(f64));

/// [`BlockRows::split`] of a buffer's values: a slice for each row of a block, or one for a block as
/// wide as the buffer.
fn split_rows<'a, V>(
    out: &'a mut [V],
    blocks: &[ReadBlock],
    bands: usize,
    bw: usize,
    first: usize,
    stride: usize,
) -> Vec<Vec<&'a mut [V]>> {
    let slices = |k: &ReadBlock| if k.dxn == bw { 1 } else { k.dyn_ };
    let mut parts: Vec<Vec<&'a mut [V]>> = (0..bands).flat_map(|_| blocks.iter().map(|k| Vec::with_capacity(slices(k)))).collect();
    let (mut rest, mut at) = (out, 0);
    for b in 0..bands {
        let mut parts = &mut parts[b * blocks.len()..];
        for across in blocks.chunk_by(|a, b| a.dy0 == b.dy0) {
            let start = b * stride + (across[0].dy0 - first) * bw;
            rest = &mut std::mem::take(&mut rest)[start - at..];
            at = start;
            let (these, after) = std::mem::take(&mut parts).split_at_mut(across.len());
            parts = after;
            // The rows of a block as wide as the buffer follow each other: one slice.
            let count = slices(&across[0]);
            for _ in 0..count {
                for (part, k) in these.iter_mut().zip(across) {
                    let len = k.dxn * k.dyn_ / count;
                    let (row, after) = std::mem::take(&mut rest).split_at_mut(len);
                    part.push(row);
                    rest = after;
                    at += len;
                }
            }
        }
    }
    parts
}

/// Writes `vals`, row after row from `(row, col)` in `rows`, advancing `at` past them.
fn write_rows<S: Copy, V>(rows: &mut [&mut [V]], at: &mut (usize, usize), mut vals: &[S], f: impl Fn(S) -> V) {
    let (mut r, mut c) = *at;
    while !vals.is_empty() && r < rows.len() {
        let row = &mut rows[r][c..];
        let (these, after) = vals.split_at(row.len().min(vals.len()));
        for (o, &v) in row.iter_mut().zip(these) {
            *o = f(v);
        }
        c += these.len();
        if c == rows[r].len() {
            r += 1;
            c = 0;
        }
        vals = after;
    }
    *at = (r, c);
}

/// A nodata value as a sample; the `exact` one of a 64-bit source is clamped to the 64-bit types,
/// others take the rounded one. An infinite value stays infinite in Float32.
fn stored_nodata<V: Sample>(nodata: f64, exact: Option<i128>) -> V {
    let range = if V::DT == DataType::I64 { (i64::MIN.into(), i64::MAX.into()) } else { (0, u64::MAX.into()) };
    V::exact_nodata(exact.map(|v| v.clamp(range.0, range.1))).unwrap_or_else(|| V::from_work(nodata, V::DT == DataType::F32))
}

/// Writes work values as samples ([`Sample::from_work`]). With an exact nodata value of 64 bits, the
/// kernels left NaN where it goes. `retyped` samples are not of the source's type.
fn store_rows<V: Sample>(
    rows: &mut [&mut [V]],
    at: &mut (usize, usize),
    vals: &[f64],
    single: bool,
    (nodata, exact): (f64, Option<i128>),
    retyped: bool,
) {
    let missing: V = stored_nodata(nodata, exact);
    if retyped && !single && V::DT == DataType::F32 {
        // GDAL 3.13's `GDALCopyWords` stores a `double` past the type's largest value as that value.
        let max = f64::from(f32::MAX);
        let holes = exact.is_some();
        return write_rows(rows, at, vals, |v| if holes && v.is_nan() { missing } else { V::from_work(v.clamp(-max, max), single) });
    }
    // Without holes, the loop has no such test, which would keep it from converting several values at once.
    match exact {
        Some(_) => write_rows(rows, at, vals, |v| if v.is_nan() { missing } else { V::from_work(v, single) }),
        None => write_rows(rows, at, vals, |v| V::from_work(v, single)),
    }
}

/// Writes samples of another type, converted as `GDALCopyWords` does, through a few `f64` at a time.
fn convert_rows<V: Sample>(rows: &mut [&mut [V]], data: &RasterData) {
    const PIECE: usize = 4096;
    let (mut at, mut vals) = (0, Vec::with_capacity(PIECE.min(data.len())));
    for piece in rows.iter_mut().flat_map(|row| row.chunks_mut(PIECE)) {
        let part = at..at + piece.len();
        at = part.end;
        vals.clear();
        crate::pixel::with_data!(data, v => vals.extend(v[part].iter().map(|v| v.to_f64())));
        store_rows(&mut [piece], &mut (0, 0), &vals, false, (0.0, None), true);
    }
}

/// 64-bit integers are not converted through `f64`, which rounds values past 2^53.
fn i64_as_u64(v: i64) -> u64 {
    v.max(0) as u64
}

fn u64_as_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Samples converted to `t` as `GDALCopyWords` converts them (GDAL 3.13.3).
pub(crate) fn converted(data: RasterData, t: DataType) -> RasterData {
    if data.data_type() == t {
        return data;
    }
    match (data, t) {
        (RasterData::I64(v), DataType::U64) => RasterData::U64(v.into_iter().map(i64_as_u64).collect()),
        (RasterData::U64(v), DataType::I64) => RasterData::I64(v.into_iter().map(u64_as_i64).collect()),
        (data, _) => {
            let mut out = RasterData::new_filled(t, data.len(), 0.0);
            let whole = ReadBlock { dxn: data.len(), dyn_: 1, ..ReadBlock::default() };
            BlockRows::split(&mut out, 0, &[whole], 1, data.len(), 0, 0).iter_mut().for_each(|o| o.convert(&data));
            out
        }
    }
}

/// The largest value of samples of `bits` bits of an unsigned type (GDAL's `NBITS`), when they
/// are fewer than the type's: what `GDALResampleChunk_ConvolutionInternal` clamps the results of
/// kernels other than bilinear to.
pub(crate) fn nbits_max(bits: u32, t: DataType) -> Option<f64> {
    let type_bits = match t {
        DataType::U8 => 8,
        DataType::U16 => 16,
        DataType::U32 => 32,
        _ => return None,
    };
    (bits > 0 && bits < type_bits).then(|| ((1u64 << bits) - 1) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The levels of GDAL's COG driver halve rounding down: 875 gives 437, not 438. (The pixels
    /// are compared with GDAL's in python/tests/test_cog_overviews.py.)
    #[test]
    fn cog_sizes_are_gdals() {
        let widths: Vec<usize> = cog_sizes(14000, 14000, 512, None).iter().map(|s| s.0).collect();
        assert_eq!(widths, [7000, 3500, 1750, 875, 437]);
        assert_eq!(cog_sizes(1001, 3, 512, None), [(500, 1)]);
        assert_eq!(cog_sizes(600, 600, 512, Some(3)), [(300, 300), (150, 150), (75, 75)]);
        assert_eq!(cog_sizes(4, 2, 512, Some(5)), [(2, 1), (1, 1)]);
        assert!(cog_sizes(512, 512, 512, None).is_empty());
        assert!(cog_sizes(5000, 10, 512, Some(0)).is_empty());
    }

    /// The first overview of a 32768 x 32768 UInt16 raster read in blocks of 512 rows takes about
    /// 440 MB for each block row; under a 256 MiB limit its blocks shrink until a block row takes at
    /// most a quarter of the usable memory, and without a limit (or with plenty) they stay.
    #[test]
    fn overview_blocks_shrink_until_a_block_row_fits_a_quarter_of_the_memory() {
        let base = Plan::new(Method::Average, (32768, 32768), (16384, 16384), 1, 512, DataType::U16);
        let bytes = |block: usize| base.with_chunk_height(block).block_row_bytes(1, DataType::U16);
        assert!((400 << 20..500 << 20).contains(&bytes(512)), "{} bytes", bytes(512));
        let usable = 256 << 20;
        let block = memory_block(512, Some(usable), bytes);
        assert_eq!(block, 64);
        assert_eq!(base.with_chunk_height(block).chunk.0, base.chunk.0);
        assert!(bytes(block) as u64 <= usable / 4 && bytes(2 * block) as u64 > usable / 4);
        assert_eq!(memory_block(512, None, bytes), 512);
        assert_eq!(memory_block(512, Some(8 << 30), bytes), 512);
        assert_eq!(memory_block(128, Some(8 << 30), bytes), 128);
        assert_eq!(memory_block(512, Some(1 << 20), bytes), OVR_BLOCK_MIN);
    }

    /// The overviews of a block row computed in fewer rows (`Plan::with_chunk_height`, as a COG
    /// writer under a memory limit does) are the ones computed in the source's block rows, for every
    /// kernel, data type and nodata handling, including the NaN fallback of the cubic and Lanczos
    /// kernels, which reads along a row of the chunk: infinities that a chunk edge splits from the
    /// finite values after them. A chunk of another width does not, so only the rows shrink. The plan's
    /// 64 bands keep the chunks 512 wide, narrower than the overview.
    ///
    /// One test for integers and one for floats: together they take more than 30 s on a slow CI runner.
    fn block_rows_in_fewer_rows_are_the_same_overviews(data_types: &[DataType]) {
        use Method::*;
        // A ratio of 2, and one of about 3 that no power of two gives.
        for (src, dst) in [((2400usize, 200usize), (1200usize, 100usize)), ((2401, 203), (800, 67))] {
            let values: Vec<f64> = (0..src.0 * src.1)
                .map(|i| match (i % src.0, i / src.0) {
                    (c, _) if c < 1034 => f64::INFINITY,
                    (c, r) if c > 1500 && (c + r) % 53 == 0 => f64::NAN,
                    (c, r) if c > 1800 && (c + r) % 41 == 0 => 7.0,
                    (c, r) => c as f64 * 0.37 + r as f64 * 1.3 - 1500.0,
                })
                .collect();
            let same = |a: &RasterData, b: &RasterData| match (a, b) {
                (RasterData::U16(a), RasterData::U16(b)) => a == b,
                (RasterData::F32(a), RasterData::F32(b)) => a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits()),
                (RasterData::F64(a), RasterData::F64(b)) => a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits()),
                _ => unreachable!("one data type"),
            };
            for &dt in data_types {
                let data = match dt {
                    DataType::U16 => {
                        RasterData::U16(values.iter().map(|v| if v.is_finite() { v.rem_euclid(60000.0) as u16 } else { 7 }).collect())
                    }
                    DataType::F32 => RasterData::F32(values.iter().map(|v| *v as f32).collect()),
                    _ => RasterData::F64(values.clone()),
                };
                for nodata in [None, Some(7.0)] {
                    for nan_aware in [false, true] {
                        for method in [Nearest, Average, Rms, Bilinear, Cubic, CubicSpline, Lanczos, Mode, Gauss] {
                            let plan = |bands: usize, rows: Option<usize>| {
                                let mut plan = Plan::new(method, src, dst, bands, 512, dt);
                                plan.nan_aware = nan_aware;
                                rows.map_or(plan.clone(), |rows| plan.with_chunk_height(rows))
                            };
                            let run = |plan: &Plan| level(plan, &data, 1, nodata, Weights::default());
                            let reference = run(&plan(64, None));
                            for rows in [64, 32] {
                                let label = format!("{dt:?} {method:?} nodata {nodata:?} nan_aware {nan_aware}, {rows} rows");
                                assert!(same(&reference, &run(&plan(64, Some(rows)))), "{label}: fewer rows");
                            }
                            // Chunks of another width (a plan of one band: all 1200 columns) do change them.
                            if src.0 == 2400 && dt == DataType::F64 && matches!(method, Cubic | Lanczos) && nodata.is_none() {
                                let wider = run(&plan(1, None));
                                assert!(
                                    !same(&reference, &wider),
                                    "{dt:?} {method:?}: a wider chunk should change the pixels near the infinities"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn block_rows_in_fewer_rows_are_the_same_integer_overviews() {
        block_rows_in_fewer_rows_are_the_same_overviews(&[DataType::U16]);
    }

    #[test]
    fn block_rows_in_fewer_rows_are_the_same_float_overviews() {
        block_rows_in_fewer_rows_are_the_same_overviews(&[DataType::F32, DataType::F64]);
    }

    /// `GDALNoDataMaskBand` compares Float32 and Float64 values with the nodata value as GDAL
    /// 3.12's `ARE_REAL_EQUAL` does: closer than `FLT_EPSILON * |v + nodata| * 2`, FLT_EPSILON
    /// for doubles too (about 4.77e-3 about 9999), in the band's precision.
    #[test]
    fn nodata_masks_take_gdals_tolerance() {
        let nodata_mask =
            |values: &RasterData, nodata| crate::pixel::with_data!(values, v => block_weights(&Mask::Nodata(nodata, None), v));
        let f64s = RasterData::F64(vec![9999.0, 9999.000000000002, 9999.004, 9998.996, 9999.005, 9998.995, f64::NAN, 1.0]);
        assert_eq!(nodata_mask(&f64s, 9999.0), Some(vec![0, 0, 0, 0, 255, 255, 255, 255]));
        // In single precision: 9999.004 and 9999.005 are 9999.00390625 and 9999.0048828125.
        let f32s = RasterData::F32(vec![9999.0, 9999.001, 9999.004, 9999.005, 9998.995, f32::NAN]);
        assert_eq!(nodata_mask(&f32s, 9999.0), Some(vec![0, 0, 0, 255, 255, 255]));
        assert_eq!(nodata_mask(&RasterData::F64(vec![f64::NAN, 0.0]), f64::NAN), Some(vec![0, 255]));
        // About 0, only 0 is the nodata value.
        assert_eq!(nodata_mask(&RasterData::F64(vec![0.0, 1e-300, -0.0]), 0.0), Some(vec![0, 255, 0]));
    }

    /// The weights of a source of one row, as one block takes them.
    fn block_weights<T: Sample>(mask: &Mask, values: &[T]) -> Option<Vec<u8>> {
        match mask.block(values, (0, 0, values.len(), 1), values.len()) {
            BlockMask::Valid => None,
            BlockMask::Masked => Some(vec![0; values.len()]),
            BlockMask::Mixed(weights) => Some(weights),
        }
    }

    /// A block without a valid pixel is filled with the nodata value in the buffer's type: rounded and
    /// clamped to it, as GDAL 3.13.3 gives it, but exact between 64-bit integers, where GDAL goes
    /// through `f64`. Mode, which picks a value of the source, gives the same.
    #[test]
    fn a_block_without_valid_pixels_is_the_nodata_value_in_the_buffers_type() {
        let two53 = 1i64 << 53;
        let exact = two53 + 1;
        // The pixels, all of them nodata, the nodata value, the exact one, and what each buffer holds.
        let cases = [
            (
                RasterData::U8(vec![255; 16]),
                255.0,
                None,
                vec![RasterData::I8(vec![127]), RasterData::U16(vec![255]), RasterData::F32(vec![255.0])],
            ),
            (
                RasterData::I16(vec![-9999; 16]),
                -9999.0,
                None,
                vec![RasterData::U8(vec![0]), RasterData::U64(vec![0]), RasterData::F32(vec![-9999.0])],
            ),
            (
                RasterData::F32(vec![-1.5e30; 16]),
                f64::from(-1.5e30f32),
                None,
                vec![RasterData::I16(vec![i16::MIN]), RasterData::F64(vec![f64::from(-1.5e30f32)])],
            ),
            (
                RasterData::I64(vec![exact; 16]),
                exact as f64,
                Some(exact.into()),
                vec![RasterData::I64(vec![exact]), RasterData::U64(vec![exact as u64]), RasterData::F64(vec![two53 as f64])],
            ),
            // Halves round away from zero.
            (RasterData::F32(vec![2.5; 16]), 2.5, None, vec![RasterData::U8(vec![3]), RasterData::I64(vec![3])]),
            (RasterData::F64(vec![-2.5; 16]), -2.5, None, vec![RasterData::I16(vec![-3]), RasterData::F32(vec![-2.5])]),
            (RasterData::I64(vec![-5; 16]), -5.0, Some(-5), vec![RasterData::U64(vec![0]), RasterData::I32(vec![-5])]),
            (
                RasterData::U64(vec![u64::MAX; 16]),
                u64::MAX as f64,
                Some(u64::MAX.into()),
                vec![RasterData::U64(vec![u64::MAX]), RasterData::I64(vec![i64::MAX]), RasterData::U8(vec![255])],
            ),
        ];
        for method in ["average", "bilinear", "mode"] {
            let read = crate::ops::rasterio::ResampledWindow {
                resampling: method.into(),
                raster: (4, 4),
                window: (0, 0, 4, 4),
                fwindow: (0.0, 0.0, 4.0, 4.0),
                buf: (1, 1),
                block_width: 4,
                dataset: false,
            };
            for (pixels, nodata, integer_nodata, expected) in &cases {
                for expected in expected {
                    let mut out = RasterData::new_filled(expected.data_type(), 1, 1.0);
                    let inputs = BandResampling { nodata: Some(*nodata), integer_nodata: *integer_nodata, palette: &[] };
                    let mask = [Mask::Nodata(*nodata, *integer_nodata)];
                    read.read().unwrap().read_rows_into(pixels, (0, 0, 4, 4), 0..1, &mask, inputs, 0..1, &mut out, (0, 1), None).unwrap();
                    assert_eq!(format!("{out:?}"), format!("{expected:?}"), "{method} of {:?}", pixels.data_type());
                }
            }
        }
    }

    /// The blocks of a read get their rows of each band, one slice for a block as wide as the buffer
    /// however many rows it has.
    #[test]
    fn blocks_as_wide_as_the_buffer_are_one_slice() {
        let block = |dx0, dxn, dy0, dyn_| ReadBlock { dx0, dxn, dy0, dyn_, ..ReadBlock::default() };
        // Two bands of 3 x 5 pixels, whose rows from 1 are held; the blocks cover rows 1 to 4.
        let mut out: Vec<usize> = (0..24).collect();
        let wide = split_rows(&mut out, &[block(0, 3, 1, 3), block(0, 3, 4, 1)], 2, 3, 1, 12);
        assert_eq!(
            wide,
            [vec![&[0, 1, 2, 3, 4, 5, 6, 7, 8][..]], vec![&[9, 10, 11]], vec![&[12, 13, 14, 15, 16, 17, 18, 19, 20]], vec![&[21, 22, 23]]]
        );
        let halves = split_rows(&mut out, &[block(0, 2, 1, 2), block(2, 1, 1, 2)], 2, 3, 1, 12);
        assert_eq!(halves, [vec![&[0, 1][..], &[3, 4]], vec![&[2], &[5]], vec![&[12, 13], &[15, 16]], vec![&[14], &[17]]]);
    }

    /// Integers averaged by a factor of 2 are the sum of four plus 2, divided by 4, up to the type's
    /// largest value: written as they are or in another type.
    #[test]
    fn integers_averaged_by_two_round_half_up() {
        const W: usize = 74;
        fn check<T: Sample>(values: Vec<T>) {
            let read = crate::ops::rasterio::ResampledWindow {
                resampling: "average".into(),
                raster: (W, 2),
                window: (0, 0, W as i64, 2),
                fwindow: (0.0, 0.0, W as f64, 2.0),
                buf: (W / 2, 1),
                block_width: W,
                dataset: false,
            };
            let expected: Vec<f64> = (0..W / 2)
                .map(|i| [2 * i, 2 * i + 1, W + 2 * i, W + 2 * i + 1].iter().map(|&k| values[k].to_f64() as u64).sum::<u64>())
                .map(|sum| ((sum + 2) / 4) as f64)
                .collect();
            let (values, region) = (T::raster(values), (0, 0, W, 2));
            assert_eq!(read.resample(&values, region, 1, vec![None], None).unwrap().to_f64_vec(), expected);
            let mut out = RasterData::new_filled(DataType::F32, W / 2, 0.0);
            let inputs = BandResampling { nodata: None, integer_nodata: None, palette: &[] };
            read.read().unwrap().read_rows_into(&values, region, 0..1, &[Mask::All], inputs, 0..1, &mut out, (0, W / 2), None).unwrap();
            assert_eq!((out.data_type(), out.to_f64_vec()), (DataType::F32, expected));
        }
        // The largest values first, then sums of every remainder.
        check((0..2 * W).map(|k| if k % W < 4 { u8::MAX } else { (k * k % 251) as u8 }).collect());
        check((0..2 * W).map(|k| if k % W < 4 { u16::MAX } else { (k * k * 977 % 65_521) as u16 }).collect());
    }

    /// The averages of a block are stored a few rows at a time, each where a read of its row alone puts
    /// it, whether the blocks are as wide as the buffer or not.
    #[test]
    fn averages_stored_by_runs_of_rows_are_those_of_each_row() {
        fn check(
            values: &RasterData,
            (w, h): (usize, usize),
            (bw, bh): (usize, usize),
            method: &str,
            block_width: usize,
            nodata: Option<f64>,
            buffer: DataType,
        ) {
            let whole = crate::ops::rasterio::ResampledWindow {
                resampling: method.into(),
                raster: (w, h),
                window: (0, 0, w as i64, h as i64),
                fwindow: (0.0, 0.0, w as f64, h as f64),
                buf: (bw, bh),
                block_width,
                dataset: false,
            };
            let whole = whole.read().unwrap();
            let g = whole.geometry();
            if block_width < w {
                assert!(g.blocks.iter().any(|b| b.dxn < bw), "expected narrow blocks for {w}x{h} with block_width={block_width}");
            }
            assert!(g.blocks.iter().any(|b| b.dyn_ > (8192 / b.dxn.max(1)).max(16)), "expected multiple runs per block");
            let inputs = BandResampling { nodata, integer_nodata: None, palette: &[] };
            let mask = [nodata.map_or(Mask::All, |nd| Mask::Nodata(nd, None))];
            let mut out = RasterData::new_filled(buffer, bw * bh, 0.0);
            whole.read_rows_into(values, (0, 0, w, h), 0..1, &mask, inputs, 0..bh, &mut out, (0, bw * bh), None).unwrap();
            // One row at a time, from the kernel itself.
            let expected: Vec<f64> = crate::pixel::with_data!(values, v => {
                let weights: Option<Vec<u8>> = nodata.map(|nd| v.iter().map(|v| if v.to_f64() == nd { 0 } else { 255 }).collect());
                (0..bh as i64)
                    .flat_map(|dy0| {
                        let a = Args {
                            rx: g.rx,
                            ry: g.ry,
                            sdx: g.sdx,
                            sdy: g.sdy,
                            cx0: 0,
                            cxn: w as i64,
                            cy0: 0,
                            cyn: h as i64,
                            dx0: 0,
                            dx1: bw as i64,
                            dy0,
                            dy1: dy0 + 1,
                            mask: weights.as_deref(),
                            nodata,
                            integer_nodata: None,
                            dt: buffer,
                            max: None,
                            nan_aware: true,
                            ovr: (bw as i64, bh as i64),
                            pieces: 1,
                        };
                        resample_block(whole.method, &a, v, &[]).into_iter().map(|v| v.to_f64()).collect::<Vec<_>>()
                    })
                    .collect()
            });
            assert_eq!((out.data_type(), out.to_f64_vec()), (buffer, expected), "{method}, blocks of {block_width}, nodata={nodata:?}");
        }
        const BW: usize = 300;
        const BH: usize = 70;
        for (w, h) in [(2 * BW, 2 * BH), (2 * BW + 77, 3 * BH - 11)] {
            let bytes: Vec<u8> = (0..w * h).map(|k| (k * k % 251) as u8).collect();
            let shorts = RasterData::U16(bytes.iter().map(|&v| v.into()).collect());
            let bytes = RasterData::U8(bytes);
            for method in ["average", "rms"] {
                check(&bytes, (w, h), (BW, BH), method, w, Some(3.0), DataType::U8);
                check(&bytes, (w, h), (BW, BH), method, w, Some(3.0), DataType::F32);
                check(&shorts, (w, h), (BW, BH), method, w, Some(3.0), DataType::I32);
            }
        }
        // Source over a megapixel with narrow blocks (`dxn < bw`) and width > 512 (the 16-row floor),
        // exercising separate row slices, cursor advancement across runs, and the unmasked fast path.
        let (w, h, bw, bh) = (8192, 140, 4096, 70);
        let bytes = RasterData::U8((0..w * h).map(|k| (k * k % 251) as u8).collect());
        for method in ["average", "rms"] {
            for nodata in [Some(3.0), None] {
                check(&bytes, (w, h), (bw, bh), method, 128, nodata, DataType::U8);
            }
            check(&bytes, (w, h), (bw, bh), method, 128, Some(3.0), DataType::F32);
        }
    }

    /// Each block finds its own nodata pixels and weights: none when it is all valid, whatever the
    /// other blocks hold.
    #[test]
    fn a_block_is_masked_by_its_own_pixels() {
        let mut values = vec![7u16; 1000];
        let nodata = Mask::Nodata(0.0, None);
        assert_eq!(block_weights(&nodata, &values), None);
        assert_eq!(block_weights(&nodata, &[0u16; 300]), Some(vec![0; 300]));
        values[999] = 0;
        let weights = block_weights(&nodata, &values).unwrap();
        assert!(weights[..999].iter().all(|&w| w == 255) && weights[999] == 0);
        // Values the type cannot hold are no nodata.
        assert_eq!(block_weights(&Mask::Nodata(-1.0, None), &values), None);
        assert_eq!(block_weights(&Mask::All, &values), None);
        // The exact value of a 64-bit band, which `f64` rounds to its neighbour's, or one it cannot hold.
        let long = [(1i64 << 53) + 1, 1 << 53];
        let nd = (1i64 << 53) as f64;
        assert_eq!(block_weights(&Mask::Nodata(nd, Some((1 << 53) + 1)), &long), Some(vec![0, 255]));
        assert_eq!(block_weights(&Mask::Nodata(nd, None), &long), Some(vec![255, 0]));
        assert_eq!(block_weights(&Mask::Nodata(1e19, Some(10_000_000_000_000_000_000)), &long), None);
        // A block of 2 x 2 pixels at (1, 1) of 4 x 3 weights.
        let block = |weights: [u8; 12]| Mask::Weights(weights.to_vec()).block(&[0u8; 4], (1, 1, 2, 2), 4);
        assert!(matches!(block([0, 0, 0, 0, 0, 9, 9, 0, 0, 9, 9, 0]), BlockMask::Valid));
        assert!(matches!(block([9, 9, 9, 9, 9, 0, 0, 9, 9, 0, 0, 9]), BlockMask::Masked));
        assert!(matches!(block([0, 0, 0, 0, 0, 1, 2, 0, 0, 3, 4, 0]), BlockMask::Mixed(m) if m == [1, 2, 3, 4]));
    }

    /// A row of blocks computed in pieces of its rows on the thread pool is the one computed in
    /// one piece, value for value: every method and work type, unweighted or weighted by a mask,
    /// a nodata value or an alpha band, 1 to 3 bands, a block or several wide, NaN and infinite
    /// values (masked NaN values weighted or not), and pieces of uneven rows or of one row each.
    /// The writers' tests never split a block, theirs being too small.
    #[test]
    fn block_rows_computed_in_pieces_are_those_computed_in_one() {
        fn bytes<T: Sample>(v: &[T]) -> Vec<u8> {
            let mut out = vec![0; v.len() * T::SIZE];
            v.iter().zip(out.chunks_mut(T::SIZE)).for_each(|(x, o)| x.put_le(o));
            out
        }
        fn check<T: Sample>(value: impl Fn(usize) -> f64) {
            use Method::*;
            // An exact factor of 2 (average's regular case), and a factor of about 3 in blocks of 16
            // columns, one of whose rows of blocks is a single row.
            for (src, dst, chunk) in [((130, 52), (65, 26), None), ((131, 53), (43, 17), Some(16))] {
                let mask: Vec<u8> = (0..src.0 * src.1).map(|i| if (i % src.0 / 5 + i / src.0 / 3) % 4 == 0 { 0 } else { 255 }).collect();
                for bands in 1..=3 {
                    let data: Vec<T> = (0..src.0 * src.1 * bands).map(|i| T::from_f64(value(i))).collect();
                    let weighted = [
                        (Weights::default(), None),
                        (Weights { mask: Some(&mask), ..Weights::default() }, None),
                        (Weights::default(), Some(value(3))),
                        (Weights { alpha: Some(bands - 1), alpha_masks: bands % 2 == 0, mask: None }, None),
                    ];
                    for method in [Nearest, Average, Rms, Bilinear, Cubic, CubicSpline, Lanczos, Mode, Gauss] {
                        let mut plan = Plan::new(method, src, dst, bands, 16, T::DT);
                        if let Some(width) = chunk {
                            plan.chunk.0 = width;
                            plan.nan_aware = true;
                        }
                        for (k, (weights, nodata)) in weighted.into_iter().enumerate() {
                            for y0 in (0..dst.1).step_by(16) {
                                let one = block_row_t(&plan, &data, 0, src.1, bands, nodata, weights, y0, Pieces::One);
                                for n in [3, 1000] {
                                    let split = block_row_t(&plan, &data, 0, src.1, bands, nodata, weights, y0, Pieces::Exactly(n));
                                    assert!(
                                        bytes(&split) == bytes(&one),
                                        "{:?} {method:?} {src:?} to {dst:?}, {bands} bands, weights {k}, rows from {y0} in {n} pieces",
                                        T::DT
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        let float = |i: usize| match i % 97 {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            k => k as f64 * 0.37 - 15.0,
        };
        // One type of each work type (i16 data is resampled as f32, u32 as f64).
        check::<u8>(|i| (i * 7 % 251) as f64);
        check::<u16>(|i| (i * 7919 % 65521) as f64);
        check::<f32>(float);
        check::<f64>(float);
    }

    /// A row of a single block (a band one block wide: the first overview of a band 10,980 pixels
    /// wide is one block of 5,490 x 128) is split in two, so that the thread pool computes it;
    /// rows of several blocks, which the pool computes already, blocks under two pieces' pixels,
    /// and a pool of one thread are not. The values are the same either way (see the test above),
    /// so the split is shown by the runs `rows_in_pieces` records: through `block_row`, as the row
    /// writer calls it, for each kernel (the convolution splits both its passes). That needs a pool
    /// of several threads (`RAYON_NUM_THREADS`, else one a core); with one, nothing is split.
    #[test]
    fn a_row_of_a_single_block_is_split_in_two() {
        // A level of 256 x 128 pixels: one block, of two pieces' pixels.
        let (src, dst) = ((512, 256), (256, 128));
        let data = RasterData::U16((0..src.0 * src.1).map(|i| (i * 7919 % 65521) as u16).collect());
        let several = crate::par::threads() > 1;
        for (method, passes) in [(Method::Nearest, 1), (Method::Average, 1), (Method::Bilinear, 2), (Method::Mode, 1), (Method::Gauss, 1)] {
            let plan = Plan::new(method, src, dst, 1, 128, DataType::U16);
            assert_eq!(plan.chunk.0, dst.0, "{method:?}: one block wide");
            RUNS.set(0);
            block_row(&plan, &data, 0, src.1, 1, None, Weights::default(), 0);
            assert_eq!(RUNS.get(), if several { 2 * passes } else { 0 }, "{method:?}");
        }
        assert_eq!(row_pieces(1, 5490 * 128, 16), 2);
        assert_eq!(row_pieces(1, 5490 * 128, 2), 2);
        assert_eq!(row_pieces(1, 2 * PIECE_PIXELS, 4), 2);
        assert_eq!(row_pieces(1, 2 * PIECE_PIXELS - 1, 4), 1);
        assert_eq!(row_pieces(2, 5490 * 128, 16), 1);
        assert_eq!(row_pieces(3, 5490 * 128, 16), 1);
        assert_eq!(row_pieces(1, 5490 * 128, 1), 1);
    }

    /// `rows_in_pieces` refuses mask flags that are not one per value. Every kernel passes one per
    /// value, so nothing else would fail if a caller did not: past the end of shorter flags, rows
    /// would be computed as if unmasked (all of them with an empty slice, which once stood for "no
    /// mask"), and longer flags would not be the rows' own.
    #[test]
    fn mask_flags_that_are_not_one_per_value_are_refused() {
        // 3 rows of 4 values: no flags (an empty slice), the rows split in two and in one run; 8
        // flags, split in two; 16 flags, in one run.
        for (flags, pieces) in [(0, 2), (0, 1), (8, 2), (16, 1)] {
            let refused = std::panic::catch_unwind(|| {
                rows_in_pieces(&mut [0.0f64; 12], Some(vec![255u8; flags].as_mut_slice()), 4, pieces, (), |_, _, _, _| {})
            });
            let message = refused.err().and_then(|p| p.downcast_ref::<&str>().map(|m| m.to_string()));
            assert_eq!(message.as_deref(), Some("the mask flags must be one per value"), "{flags} flags for 12 values in {pieces} pieces");
        }
    }
}
