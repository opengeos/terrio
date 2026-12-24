// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/raster.rs.

//! Core in-memory raster data model: typed pixel buffers, georeferencing and CRS metadata.

mod crs_info;
mod error;

pub use crs_info::CrsInfo;
pub use error::{RasterError, RasterResult};

// ─── Data type enum ───────────────────────────────────────────────────────────

/// The underlying numeric data type of raster cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DataType {
    /// Unsigned 8-bit integer (byte).
    U8,
    /// Signed 8-bit integer.
    I8,
    /// Unsigned 16-bit integer.
    U16,
    /// Signed 16-bit integer.
    I16,
    /// Unsigned 32-bit integer.
    U32,
    /// Signed 32-bit integer.
    I32,
    /// Unsigned 64-bit integer.
    U64,
    /// Signed 64-bit integer.
    I64,
    /// 32-bit IEEE 754 floating point.
    #[default]
    F32,
    /// 64-bit IEEE 754 floating point.
    F64,
}

impl DataType {
    /// Number of bytes per cell value.
    pub fn size_bytes(self) -> usize {
        match self {
            DataType::U8 | DataType::I8 => 1,
            DataType::U16 | DataType::I16 => 2,
            DataType::U32 | DataType::I32 | DataType::F32 => 4,
            DataType::U64 | DataType::I64 | DataType::F64 => 8,
        }
    }

    /// Human-readable name used in header files.
    pub fn as_str(self) -> &'static str {
        match self {
            DataType::U8 => "uint8",
            DataType::I8 => "int8",
            DataType::U16 => "uint16",
            DataType::I16 => "int16",
            DataType::U32 => "uint32",
            DataType::I32 => "int32",
            DataType::U64 => "uint64",
            DataType::I64 => "int64",
            DataType::F32 => "float32",
            DataType::F64 => "float64",
        }
    }

    /// Parse from a format string (case-insensitive).
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "uint8" | "u8" | "byte" => Some(DataType::U8),
            "int8" | "i8" => Some(DataType::I8),
            "uint16" | "u16" => Some(DataType::U16),
            "int16" | "i16" | "integer" | "short" => Some(DataType::I16),
            "uint32" | "u32" => Some(DataType::U32),
            "int32" | "i32" | "long" => Some(DataType::I32),
            "uint64" | "u64" => Some(DataType::U64),
            "int64" | "i64" | "longlong" => Some(DataType::I64),
            "float32" | "f32" | "float" | "real" => Some(DataType::F32),
            "float64" | "f64" | "double" => Some(DataType::F64),
            _ => None,
        }
    }
}

impl std::fmt::Display for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ─── BandView ─────────────────────────────────────────────────────────────────

/// A lightweight read-only view of a single raster band materialized as `f64`.
///
/// Provides a bounds-safe [`BandView::get`] that returns the raster's `nodata`
/// sentinel for out-of-bounds coordinates. Obtain via [`Raster::band_view`].
#[derive(Debug, Clone)]
pub struct BandView {
    data: Vec<f64>,
    /// Number of rows in the source band.
    pub rows: isize,
    /// Number of columns in the source band.
    pub cols: isize,
    /// No-data sentinel value.
    pub nodata: f64,
}

impl BandView {
    /// Read the value at signed `(row, col)` coordinates.
    ///
    /// Returns `self.nodata` when coordinates are outside the band extents.
    #[inline]
    pub fn get(&self, row: isize, col: isize) -> f64 {
        if row < 0 || col < 0 || row >= self.rows || col >= self.cols {
            return self.nodata;
        }
        self.data[row as usize * self.cols as usize + col as usize]
    }

    /// Returns `true` if `v` equals the band's nodata sentinel.
    #[inline]
    pub fn is_nodata(&self, v: f64) -> bool {
        if self.nodata.is_nan() { v.is_nan() } else { v == self.nodata }
    }

    /// Direct reference to the underlying flat buffer (`row * cols + col` indexing).
    /// Length is `rows as usize * cols as usize`.
    #[inline]
    pub fn as_slice(&self) -> &[f64] {
        &self.data
    }
}

// ─── Typed pixel buffers ──────────────────────────────────────────────────────

/// Typed in-memory pixel buffer.
#[derive(Debug, Clone)]
pub enum RasterData {
    /// Unsigned 8-bit storage.
    U8(Vec<u8>),
    /// Signed 8-bit storage.
    I8(Vec<i8>),
    /// Unsigned 16-bit storage.
    U16(Vec<u16>),
    /// Signed 16-bit storage.
    I16(Vec<i16>),
    /// Unsigned 32-bit storage.
    U32(Vec<u32>),
    /// Signed 32-bit storage.
    I32(Vec<i32>),
    /// Unsigned 64-bit storage.
    U64(Vec<u64>),
    /// Signed 64-bit storage.
    I64(Vec<i64>),
    /// 32-bit float storage.
    F32(Vec<f32>),
    /// 64-bit float storage.
    F64(Vec<f64>),
}

/// A mutable typed view of one raster row.
pub enum RasterRowMut<'a> {
    /// Unsigned 8-bit row.
    U8(&'a mut [u8]),
    /// Signed 8-bit row.
    I8(&'a mut [i8]),
    /// Unsigned 16-bit row.
    U16(&'a mut [u16]),
    /// Signed 16-bit row.
    I16(&'a mut [i16]),
    /// Unsigned 32-bit row.
    U32(&'a mut [u32]),
    /// Signed 32-bit row.
    I32(&'a mut [i32]),
    /// Unsigned 64-bit row.
    U64(&'a mut [u64]),
    /// Signed 64-bit row.
    I64(&'a mut [i64]),
    /// 32-bit float row.
    F32(&'a mut [f32]),
    /// 64-bit float row.
    F64(&'a mut [f64]),
}

/// An immutable typed view of one raster row.
pub enum RasterRowRef<'a> {
    /// Unsigned 8-bit row.
    U8(&'a [u8]),
    /// Signed 8-bit row.
    I8(&'a [i8]),
    /// Unsigned 16-bit row.
    U16(&'a [u16]),
    /// Signed 16-bit row.
    I16(&'a [i16]),
    /// Unsigned 32-bit row.
    U32(&'a [u32]),
    /// Signed 32-bit row.
    I32(&'a [i32]),
    /// Unsigned 64-bit row.
    U64(&'a [u64]),
    /// Signed 64-bit row.
    I64(&'a [i64]),
    /// 32-bit float row.
    F32(&'a [f32]),
    /// 64-bit float row.
    F64(&'a [f64]),
}

impl RasterData {
    /// Create a typed data buffer of length `len`, filled with `value` converted
    /// to the specified data type.
    pub fn new_filled(data_type: DataType, len: usize, value: f64) -> Self {
        match data_type {
            DataType::U8 => Self::U8(vec![value as u8; len]),
            DataType::I8 => Self::I8(vec![value as i8; len]),
            DataType::U16 => Self::U16(vec![value as u16; len]),
            DataType::I16 => Self::I16(vec![value as i16; len]),
            DataType::U32 => Self::U32(vec![value as u32; len]),
            DataType::I32 => Self::I32(vec![value as i32; len]),
            DataType::U64 => Self::U64(vec![value as u64; len]),
            DataType::I64 => Self::I64(vec![value as i64; len]),
            DataType::F32 => Self::F32(vec![value as f32; len]),
            DataType::F64 => Self::F64(vec![value; len]),
        }
    }

    /// Convert an `f64` vector into typed storage.
    pub fn from_f64_vec(data_type: DataType, data: Vec<f64>) -> Self {
        match data_type {
            DataType::U8 => Self::U8(data.into_iter().map(|v| v as u8).collect()),
            DataType::I8 => Self::I8(data.into_iter().map(|v| v as i8).collect()),
            DataType::U16 => Self::U16(data.into_iter().map(|v| v as u16).collect()),
            DataType::I16 => Self::I16(data.into_iter().map(|v| v as i16).collect()),
            DataType::U32 => Self::U32(data.into_iter().map(|v| v as u32).collect()),
            DataType::I32 => Self::I32(data.into_iter().map(|v| v as i32).collect()),
            DataType::U64 => Self::U64(data.into_iter().map(|v| v as u64).collect()),
            DataType::I64 => Self::I64(data.into_iter().map(|v| v as i64).collect()),
            DataType::F32 => Self::F32(data.into_iter().map(|v| v as f32).collect()),
            DataType::F64 => Self::F64(data),
        }
    }

    /// Rows `range` of every band of this band-major image of `rows` rows of `cols` columns and
    /// `bands` bands, band after band.
    pub(crate) fn band_rows(&self, rows: usize, range: std::ops::Range<usize>, cols: usize, bands: usize) -> Self {
        crate::pixel::map_data!(self, v => {
            let mut out = Vec::with_capacity(range.len() * cols * bands);
            for b in 0..bands {
                out.extend_from_slice(&v[(b * rows + range.start) * cols..(b * rows + range.end) * cols]);
            }
            out
        })
    }

    /// Rows `a_range` of `a` (band-major, `a_rows` rows) followed by the `b_rows` rows of `b`, band
    /// after band, in images of `cols` columns and `bands` bands.
    ///
    /// # Errors
    /// When `a` and `b` are not of one data type.
    pub(crate) fn join_band_rows(
        a: &Self,
        a_rows: usize,
        a_range: std::ops::Range<usize>,
        b: &Self,
        b_rows: usize,
        cols: usize,
        bands: usize,
    ) -> crate::Result<Self> {
        macro_rules! join {
            ($($v:ident),*) => {
                match (a, b) {
                    $((Self::$v(a), Self::$v(b)) => {
                        let mut out = Vec::with_capacity(cols * (a_range.len() + b_rows) * bands);
                        for band in 0..bands {
                            out.extend_from_slice(&a[(band * a_rows + a_range.start) * cols..(band * a_rows + a_range.end) * cols]);
                            out.extend_from_slice(&b[band * cols * b_rows..(band + 1) * cols * b_rows]);
                        }
                        Ok(Self::$v(out))
                    })*
                    _ => Err(crate::Error::InvalidArgument("the rows are not of the raster's data type".into())),
                }
            };
        }
        join!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64)
    }

    /// Number of stored cells.
    pub fn len(&self) -> usize {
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

    /// Returns `true` if no cells are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Native stored data type.
    pub fn data_type(&self) -> DataType {
        match self {
            Self::U8(_) => DataType::U8,
            Self::I8(_) => DataType::I8,
            Self::U16(_) => DataType::U16,
            Self::I16(_) => DataType::I16,
            Self::U32(_) => DataType::U32,
            Self::I32(_) => DataType::I32,
            Self::U64(_) => DataType::U64,
            Self::I64(_) => DataType::I64,
            Self::F32(_) => DataType::F32,
            Self::F64(_) => DataType::F64,
        }
    }

    /// Read one cell as `f64`.
    pub fn get_f64(&self, idx: usize) -> f64 {
        match self {
            Self::U8(v) => v[idx] as f64,
            Self::I8(v) => v[idx] as f64,
            Self::U16(v) => v[idx] as f64,
            Self::I16(v) => v[idx] as f64,
            Self::U32(v) => v[idx] as f64,
            Self::I32(v) => v[idx] as f64,
            Self::U64(v) => v[idx] as f64,
            Self::I64(v) => v[idx] as f64,
            Self::F32(v) => v[idx] as f64,
            Self::F64(v) => v[idx],
        }
    }

    /// Set one cell from an `f64` value using native-type conversion.
    pub fn set_f64(&mut self, idx: usize, value: f64) {
        match self {
            Self::U8(v) => v[idx] = value as u8,
            Self::I8(v) => v[idx] = value as i8,
            Self::U16(v) => v[idx] = value as u16,
            Self::I16(v) => v[idx] = value as i16,
            Self::U32(v) => v[idx] = value as u32,
            Self::I32(v) => v[idx] = value as i32,
            Self::U64(v) => v[idx] = value as u64,
            Self::I64(v) => v[idx] = value as i64,
            Self::F32(v) => v[idx] = value as f32,
            Self::F64(v) => v[idx] = value,
        }
    }

    /// Iterate over all cells as `f64`.
    pub fn iter_f64(&self) -> Box<dyn Iterator<Item = f64> + '_> {
        match self {
            Self::U8(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::I8(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::U16(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::I16(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::U32(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::I32(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::U64(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::I64(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::F32(v) => Box::new(v.iter().copied().map(|x| x as f64)),
            Self::F64(v) => Box::new(v.iter().copied()),
        }
    }

    /// Materialize all cells as `Vec<f64>`.
    pub fn to_f64_vec(&self) -> Vec<f64> {
        self.iter_f64().collect()
    }

    /// Returns data as `u8` slice when storage is `U8`.
    pub fn as_u8_slice(&self) -> Option<&[u8]> {
        match self {
            Self::U8(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `u8` slice when storage is `U8`.
    pub fn as_u8_slice_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            Self::U8(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `i8` slice when storage is `I8`.
    pub fn as_i8_slice(&self) -> Option<&[i8]> {
        match self {
            Self::I8(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `i8` slice when storage is `I8`.
    pub fn as_i8_slice_mut(&mut self) -> Option<&mut [i8]> {
        match self {
            Self::I8(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `u16` slice when storage is `U16`.
    pub fn as_u16_slice(&self) -> Option<&[u16]> {
        match self {
            Self::U16(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `u16` slice when storage is `U16`.
    pub fn as_u16_slice_mut(&mut self) -> Option<&mut [u16]> {
        match self {
            Self::U16(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `i16` slice when storage is `I16`.
    pub fn as_i16_slice(&self) -> Option<&[i16]> {
        match self {
            Self::I16(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `i16` slice when storage is `I16`.
    pub fn as_i16_slice_mut(&mut self) -> Option<&mut [i16]> {
        match self {
            Self::I16(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `u32` slice when storage is `U32`.
    pub fn as_u32_slice(&self) -> Option<&[u32]> {
        match self {
            Self::U32(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `u32` slice when storage is `U32`.
    pub fn as_u32_slice_mut(&mut self) -> Option<&mut [u32]> {
        match self {
            Self::U32(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `i32` slice when storage is `I32`.
    pub fn as_i32_slice(&self) -> Option<&[i32]> {
        match self {
            Self::I32(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `i32` slice when storage is `I32`.
    pub fn as_i32_slice_mut(&mut self) -> Option<&mut [i32]> {
        match self {
            Self::I32(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `u64` slice when storage is `U64`.
    pub fn as_u64_slice(&self) -> Option<&[u64]> {
        match self {
            Self::U64(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `u64` slice when storage is `U64`.
    pub fn as_u64_slice_mut(&mut self) -> Option<&mut [u64]> {
        match self {
            Self::U64(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `i64` slice when storage is `I64`.
    pub fn as_i64_slice(&self) -> Option<&[i64]> {
        match self {
            Self::I64(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `i64` slice when storage is `I64`.
    pub fn as_i64_slice_mut(&mut self) -> Option<&mut [i64]> {
        match self {
            Self::I64(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `f32` slice when storage is `F32`.
    pub fn as_f32_slice(&self) -> Option<&[f32]> {
        match self {
            Self::F32(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `f32` slice when storage is `F32`.
    pub fn as_f32_slice_mut(&mut self) -> Option<&mut [f32]> {
        match self {
            Self::F32(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }

    /// Returns data as `f64` slice when storage is `F64`.
    pub fn as_f64_slice(&self) -> Option<&[f64]> {
        match self {
            Self::F64(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    /// Returns data as mutable `f64` slice when storage is `F64`.
    pub fn as_f64_slice_mut(&mut self) -> Option<&mut [f64]> {
        match self {
            Self::F64(v) => Some(v.as_mut_slice()),
            _ => None,
        }
    }
}

// ─── NoData sentinel ──────────────────────────────────────────────────────────

/// Represents the "no data" sentinel value for a raster layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoData(pub f64);

impl NoData {
    /// Common GIS nodata default.
    pub const COMMON: NoData = NoData(-9999.0);
    /// IEEE NaN-based nodata (compare with `is_nan()`).
    pub const NAN: NoData = NoData(f64::NAN);

    /// Returns `true` if `v` represents this nodata value.
    #[inline]
    pub fn matches(self, v: f64) -> bool {
        if self.0.is_nan() { v.is_nan() } else { (v - self.0).abs() < f64::EPSILON * self.0.abs().max(1.0) }
    }
}

impl Default for NoData {
    fn default() -> Self {
        Self::COMMON
    }
}

// ─── Spatial extent ───────────────────────────────────────────────────────────

/// Axis-aligned bounding box for a raster.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extent {
    /// West edge (minimum X / longitude).
    pub x_min: f64,
    /// South edge (minimum Y / latitude).
    pub y_min: f64,
    /// East edge (maximum X / longitude).
    pub x_max: f64,
    /// North edge (maximum Y / latitude).
    pub y_max: f64,
}

impl Extent {
    /// Extent of a `width` x `height` grid from its geotransform: the min and
    /// max over all four corners, so rotated grids are covered.
    ///
    /// Uses the same corner rule as GDAL 3.13.3 `gdalinfo` for rotated grids.
    pub fn from_geo_transform(gt: &[f64; 6], width: usize, height: usize) -> Self {
        let (w, h) = (width as f64, height as f64);
        let mut e = Self { x_min: f64::INFINITY, y_min: f64::INFINITY, x_max: f64::NEG_INFINITY, y_max: f64::NEG_INFINITY };
        for (c, r) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)] {
            let x = gt[0] + c * gt[1] + r * gt[2];
            let y = gt[3] + c * gt[4] + r * gt[5];
            e.x_min = e.x_min.min(x);
            e.x_max = e.x_max.max(x);
            e.y_min = e.y_min.min(y);
            e.y_max = e.y_max.max(y);
        }
        e
    }

    /// Compute the extent from origin + grid dimensions.
    pub fn from_origin(x_min: f64, y_min: f64, cols: usize, rows: usize, cell_size: f64) -> Self {
        Self { x_min, y_min, x_max: x_min + cols as f64 * cell_size, y_max: y_min + rows as f64 * cell_size }
    }

    /// Width in spatial units.
    pub fn width(&self) -> f64 {
        self.x_max - self.x_min
    }

    /// Height in spatial units.
    pub fn height(&self) -> f64 {
        self.y_max - self.y_min
    }
}

// ─── Statistics ───────────────────────────────────────────────────────────────

/// Basic raster statistics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Statistics {
    /// Minimum data value (excluding nodata).
    pub min: f64,
    /// Maximum data value (excluding nodata).
    pub max: f64,
    /// Mean of data values (excluding nodata).
    pub mean: f64,
    /// Standard deviation of data values (excluding nodata).
    pub std_dev: f64,
    /// Number of valid (non-nodata) cells.
    pub valid_count: usize,
    /// Number of nodata cells.
    pub nodata_count: usize,
}

// ─── Configuration / builder ──────────────────────────────────────────────────

/// Parameters used to construct a new [`Raster`].
#[derive(Debug, Clone)]
pub struct RasterConfig {
    /// Number of columns (samples).
    pub cols: usize,
    /// Number of rows (lines).
    pub rows: usize,
    /// Number of bands.
    pub bands: usize,
    /// X coordinate of the west edge (left).
    pub x_min: f64,
    /// Y coordinate of the south edge (bottom).
    pub y_min: f64,
    /// Cell size (assumed square unless `cell_size_y` is set).
    pub cell_size: f64,
    /// Optional distinct Y cell size (negative = top-down raster).
    /// If `None`, `cell_size` is used.
    pub cell_size_y: Option<f64>,
    /// No-data sentinel value.
    pub nodata: f64,
    /// Underlying storage type.
    pub data_type: DataType,
    /// Spatial reference system.
    pub crs: CrsInfo,
    /// Free-form metadata key/value pairs.
    pub metadata: Vec<(String, String)>,
}

impl Default for RasterConfig {
    fn default() -> Self {
        Self {
            cols: 0,
            rows: 0,
            bands: 1,
            x_min: 0.0,
            y_min: 0.0,
            cell_size: 1.0,
            cell_size_y: None,
            nodata: -9999.0,
            data_type: DataType::F32,
            crs: CrsInfo::default(),
            metadata: Vec::new(),
        }
    }
}

// ─── Main Raster struct ───────────────────────────────────────────────────────

/// A raster grid with one or more bands.
///
/// Data is stored in a typed contiguous buffer matching `data_type`.
/// Layout: band-major, then row-major top-down within each band
/// (`index = band * rows * cols + row * cols + col`).
#[derive(Debug, Clone)]
pub struct Raster {
    /// Number of columns.
    pub cols: usize,
    /// Number of rows.
    pub rows: usize,
    /// Number of bands.
    pub bands: usize,
    /// West edge X coordinate.
    pub x_min: f64,
    /// South edge Y coordinate.
    pub y_min: f64,
    /// Cell width in map units (always positive).
    pub cell_size_x: f64,
    /// Cell height in map units (always positive, stored as absolute value).
    pub cell_size_y: f64,
    /// No-data value.
    pub nodata: f64,
    /// Storage data type.
    pub data_type: DataType,
    /// Spatial reference.
    pub crs: CrsInfo,
    /// Free-form key/value metadata.
    pub metadata: Vec<(String, String)>,
    /// Raw data buffer, band-major then row-major top-down. Length = `bands * cols * rows`.
    pub data: RasterData,
}

/// The rule of [`Raster::is_nodata`].
#[inline]
fn matches_nodata(v: f64, nodata: f64) -> bool {
    if nodata.is_nan() {
        v.is_nan()
    } else if nodata.abs() >= 1e10 {
        v == nodata
    } else {
        (v - nodata).abs() < 1e-10 * nodata.abs().max(1.0)
    }
}

impl Raster {
    // ─── Construction ──────────────────────────────────────────────────────

    /// Create a new raster from a [`RasterConfig`], filling all cells with `nodata`.
    pub fn new(cfg: RasterConfig) -> Self {
        let bands = cfg.bands.max(1);
        let n = cfg.cols * cfg.rows * bands;
        let cell_size_y = cfg.cell_size_y.map(f64::abs).unwrap_or(cfg.cell_size);
        Self {
            cols: cfg.cols,
            rows: cfg.rows,
            bands,
            x_min: cfg.x_min,
            y_min: cfg.y_min,
            cell_size_x: cfg.cell_size,
            cell_size_y,
            nodata: cfg.nodata,
            data_type: cfg.data_type,
            crs: cfg.crs,
            metadata: cfg.metadata,
            data: RasterData::new_filled(cfg.data_type, n, cfg.nodata),
        }
    }

    /// Create a raster from a raw `f64` data buffer.
    ///
    /// # Errors
    /// Returns [`RasterError::InvalidDimensions`] if `data.len() != cols * rows * bands`.
    pub fn from_data(cfg: RasterConfig, data: Vec<f64>) -> RasterResult<Self> {
        let bands = cfg.bands.max(1);
        let expected = cfg.cols.checked_mul(cfg.rows).and_then(|n| n.checked_mul(bands));
        if expected != Some(data.len()) {
            return Err(RasterError::InvalidDimensions { cols: cfg.cols, rows: cfg.rows });
        }
        let cell_size_y = cfg.cell_size_y.map(f64::abs).unwrap_or(cfg.cell_size);
        let dt = cfg.data_type;
        Ok(Self {
            cols: cfg.cols,
            rows: cfg.rows,
            bands,
            x_min: cfg.x_min,
            y_min: cfg.y_min,
            cell_size_x: cfg.cell_size,
            cell_size_y,
            nodata: cfg.nodata,
            data_type: dt,
            crs: cfg.crs,
            metadata: cfg.metadata,
            data: RasterData::from_f64_vec(dt, data),
        })
    }

    /// Create a raster from a typed data buffer.
    ///
    /// # Errors
    /// Returns [`RasterError::InvalidDimensions`] if `data.len() != cols * rows * bands`.
    /// Returns [`RasterError::Other`] if `cfg.data_type != data.data_type()`.
    pub fn from_data_native(cfg: RasterConfig, data: RasterData) -> RasterResult<Self> {
        let bands = cfg.bands.max(1);
        let expected = cfg.cols.checked_mul(cfg.rows).and_then(|n| n.checked_mul(bands));
        if expected != Some(data.len()) {
            return Err(RasterError::InvalidDimensions { cols: cfg.cols, rows: cfg.rows });
        }
        if cfg.data_type != data.data_type() {
            return Err(RasterError::Other(format!("data_type mismatch: config={}, data={}", cfg.data_type, data.data_type())));
        }
        let cell_size_y = cfg.cell_size_y.map(f64::abs).unwrap_or(cfg.cell_size);
        Ok(Self {
            cols: cfg.cols,
            rows: cfg.rows,
            bands,
            x_min: cfg.x_min,
            y_min: cfg.y_min,
            cell_size_x: cfg.cell_size,
            cell_size_y,
            nodata: cfg.nodata,
            data_type: cfg.data_type,
            crs: cfg.crs,
            metadata: cfg.metadata,
            data,
        })
    }

    /// Create a new raster that reuses spatial metadata and layout from `template`.
    ///
    /// Cell values are initialized to the template's nodata value.
    pub fn new_like(template: &Raster) -> Self {
        Self::new(RasterConfig {
            cols: template.cols,
            rows: template.rows,
            bands: template.bands,
            x_min: template.x_min,
            y_min: template.y_min,
            cell_size: template.cell_size_x,
            cell_size_y: Some(template.cell_size_y),
            nodata: template.nodata,
            data_type: template.data_type,
            crs: template.crs.clone(),
            metadata: template.metadata.clone(),
        })
    }

    // ─── Typed slice accessors ─────────────────────────────────────────────

    /// Typed fast-path access to `u8` storage.
    pub fn data_u8(&self) -> Option<&[u8]> {
        self.data.as_u8_slice()
    }
    /// Typed fast-path mutable access to `u8` storage.
    pub fn data_u8_mut(&mut self) -> Option<&mut [u8]> {
        self.data.as_u8_slice_mut()
    }

    /// Typed fast-path access to `i8` storage.
    pub fn data_i8(&self) -> Option<&[i8]> {
        self.data.as_i8_slice()
    }
    /// Typed fast-path mutable access to `i8` storage.
    pub fn data_i8_mut(&mut self) -> Option<&mut [i8]> {
        self.data.as_i8_slice_mut()
    }

    /// Typed fast-path access to `u16` storage.
    pub fn data_u16(&self) -> Option<&[u16]> {
        self.data.as_u16_slice()
    }
    /// Typed fast-path mutable access to `u16` storage.
    pub fn data_u16_mut(&mut self) -> Option<&mut [u16]> {
        self.data.as_u16_slice_mut()
    }

    /// Typed fast-path access to `i16` storage.
    pub fn data_i16(&self) -> Option<&[i16]> {
        self.data.as_i16_slice()
    }
    /// Typed fast-path mutable access to `i16` storage.
    pub fn data_i16_mut(&mut self) -> Option<&mut [i16]> {
        self.data.as_i16_slice_mut()
    }

    /// Typed fast-path access to `u32` storage.
    pub fn data_u32(&self) -> Option<&[u32]> {
        self.data.as_u32_slice()
    }
    /// Typed fast-path mutable access to `u32` storage.
    pub fn data_u32_mut(&mut self) -> Option<&mut [u32]> {
        self.data.as_u32_slice_mut()
    }

    /// Typed fast-path access to `i32` storage.
    pub fn data_i32(&self) -> Option<&[i32]> {
        self.data.as_i32_slice()
    }
    /// Typed fast-path mutable access to `i32` storage.
    pub fn data_i32_mut(&mut self) -> Option<&mut [i32]> {
        self.data.as_i32_slice_mut()
    }

    /// Typed fast-path access to `u64` storage.
    pub fn data_u64(&self) -> Option<&[u64]> {
        self.data.as_u64_slice()
    }
    /// Typed fast-path mutable access to `u64` storage.
    pub fn data_u64_mut(&mut self) -> Option<&mut [u64]> {
        self.data.as_u64_slice_mut()
    }

    /// Typed fast-path access to `i64` storage.
    pub fn data_i64(&self) -> Option<&[i64]> {
        self.data.as_i64_slice()
    }
    /// Typed fast-path mutable access to `i64` storage.
    pub fn data_i64_mut(&mut self) -> Option<&mut [i64]> {
        self.data.as_i64_slice_mut()
    }

    /// Typed fast-path access to `f32` storage.
    pub fn data_f32(&self) -> Option<&[f32]> {
        self.data.as_f32_slice()
    }
    /// Typed fast-path mutable access to `f32` storage.
    pub fn data_f32_mut(&mut self) -> Option<&mut [f32]> {
        self.data.as_f32_slice_mut()
    }

    /// Typed fast-path access to `f64` storage.
    pub fn data_f64(&self) -> Option<&[f64]> {
        self.data.as_f64_slice()
    }
    /// Typed fast-path mutable access to `f64` storage.
    pub fn data_f64_mut(&mut self) -> Option<&mut [f64]> {
        self.data.as_f64_slice_mut()
    }

    // ─── Band materialization ──────────────────────────────────────────────

    /// Materialize one band (zero-based) as a [`BandView`].
    pub fn band_view(&self, band: usize) -> BandView {
        BandView { data: self.band_to_vec_f64(band), rows: self.rows as isize, cols: self.cols as isize, nodata: self.nodata }
    }

    /// Returns a direct reference to the raw `f64` storage for a single band (zero-based)
    /// when the raster's native storage type is `F64`, otherwise returns `None`.
    #[inline]
    pub fn band_as_f64_slice(&self, band: usize) -> Option<&[f64]> {
        let stride = self.rows * self.cols;
        let start = band * stride;
        self.data.as_f64_slice()?.get(start..start + stride)
    }

    /// Materializes one band (zero-based) as a flat, row-major `Vec<f64>`.
    pub fn band_to_vec_f64(&self, band: usize) -> Vec<f64> {
        let stride = self.rows * self.cols;
        let start = band * stride;
        let end = start + stride;
        match &self.data {
            RasterData::F64(v) => v[start..end].to_vec(),
            RasterData::F32(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::U8(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::I8(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::U16(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::I16(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::U32(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::I32(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::U64(v) => v[start..end].iter().map(|&x| x as f64).collect(),
            RasterData::I64(v) => v[start..end].iter().map(|&x| x as f64).collect(),
        }
    }

    // ─── Pixel access ──────────────────────────────────────────────────────

    /// Return the flat buffer index for signed band, row, and column coordinates.
    /// Returns `None` when coordinates are outside the raster bounds.
    #[inline]
    pub fn index(&self, band: isize, row: isize, col: isize) -> Option<usize> {
        if band < 0 || row < 0 || col < 0 || band >= self.bands as isize || row >= self.rows as isize || col >= self.cols as isize {
            return None;
        }
        let band = band as usize;
        let row = row as usize;
        let col = col as usize;
        let band_stride = self.rows * self.cols;
        Some(band * band_stride + row * self.cols + col)
    }

    /// Get the value at signed pixel coordinates `(band, row, col)`.
    ///
    /// Returns the raster's numeric `nodata` sentinel when coordinates are
    /// out-of-bounds.
    #[inline]
    pub fn get(&self, band: isize, row: isize, col: isize) -> f64 {
        self.get_raw(band, row, col).unwrap_or(self.nodata)
    }

    /// Get the value at signed pixel coordinates `(band, row, col)` as `Option<f64>`.
    ///
    /// Returns `None` if coordinates are out-of-bounds or the value is nodata.
    #[inline]
    pub fn get_opt(&self, band: isize, row: isize, col: isize) -> Option<f64> {
        let idx = self.index(band, row, col)?;
        let v = self.data.get_f64(idx);
        if self.is_nodata(v) { None } else { Some(v) }
    }

    /// Get the raw value (including nodata) at signed pixel coordinates `(band, row, col)`.
    /// Returns `None` only on out-of-bounds.
    #[inline]
    pub fn get_raw(&self, band: isize, row: isize, col: isize) -> Option<f64> {
        let idx = self.index(band, row, col)?;
        Some(self.data.get_f64(idx))
    }

    /// Set the value at signed pixel coordinates `(band, row, col)`.
    ///
    /// # Errors
    /// Returns [`RasterError::OutOfBounds`] if coordinates are outside the grid.
    #[inline]
    pub fn set(&mut self, band: isize, row: isize, col: isize, value: f64) -> RasterResult<()> {
        let Some(idx) = self.index(band, row, col) else {
            return Err(RasterError::OutOfBounds { band, col, row, bands: self.bands, cols: self.cols, rows: self.rows });
        };
        self.data.set_f64(idx, value);
        Ok(())
    }

    /// Returns `true` if `v` matches this raster's nodata sentinel.
    ///
    /// Uses exact equality for `NaN` or large sentinels (`|nodata| >= 1e10`, such as Surfer's
    /// `1.70141e38`) so a huge sentinel cannot blanket nearby finite samples, and preserves
    /// `wbraster`'s `1e-10 * max(|nodata|, 1)` relative tolerance for smaller sentinels.
    #[inline]
    pub fn is_nodata(&self, v: f64) -> bool {
        matches_nodata(v, self.nodata)
    }

    // ─── Geometry helpers ──────────────────────────────────────────────────

    /// Northern extent (Y max) — top of the grid.
    #[inline]
    pub fn y_max(&self) -> f64 {
        self.y_min + self.rows as f64 * self.cell_size_y
    }

    /// Eastern extent (X max) — right edge of the grid.
    #[inline]
    pub fn x_max(&self) -> f64 {
        self.x_min + self.cols as f64 * self.cell_size_x
    }

    /// The geographic extent of the raster.
    pub fn extent(&self) -> Extent {
        Extent { x_min: self.x_min, y_min: self.y_min, x_max: self.x_max(), y_max: self.y_max() }
    }

    /// Cell-center X coordinate for signed column index `col`.
    #[inline]
    pub fn col_center_x(&self, col: isize) -> f64 {
        self.x_min + (col as f64 + 0.5) * self.cell_size_x
    }

    /// Cell-center Y coordinate for signed row index `row` (row 0 = north).
    #[inline]
    pub fn row_center_y(&self, row: isize) -> f64 {
        self.y_max() - (row as f64 + 0.5) * self.cell_size_y
    }

    /// Convert geographic coordinates `(x, y)` to signed pixel indices `(col, row)`.
    /// Returns `None` if the point lies outside the raster extent.
    pub fn world_to_pixel(&self, x: f64, y: f64) -> Option<(isize, isize)> {
        if x < self.x_min || x >= self.x_max() || y < self.y_min || y >= self.y_max() {
            return None;
        }
        let col = ((x - self.x_min) / self.cell_size_x).floor() as isize;
        let row = ((self.y_max() - y) / self.cell_size_y).floor() as isize;
        let col = col.min(self.cols as isize - 1);
        let row = row.min(self.rows as isize - 1);
        Some((col, row))
    }

    /// Assign a CRS to this raster using an EPSG code.
    pub fn assign_crs_epsg(&mut self, epsg: u32) {
        self.crs = CrsInfo { epsg: Some(epsg), wkt: None, proj4: None };
    }

    /// Assign a CRS to this raster using WKT text.
    pub fn assign_crs_wkt(&mut self, wkt: &str) {
        self.crs = CrsInfo { epsg: None, wkt: Some(wkt.to_string()), proj4: None };
    }

    // ─── Statistics ────────────────────────────────────────────────────────

    /// Compute basic statistics over all valid (non-nodata) cells.
    pub fn statistics(&self) -> Statistics {
        self.statistics_skipping(self.nodata)
    }

    /// [`Self::statistics`], with `nodata` in place of the raster's own nodata value.
    pub(crate) fn statistics_skipping(&self, nodata: f64) -> Statistics {
        self.statistics_range(0, self.data.len(), nodata)
    }

    /// Compute basic statistics over all valid (non-nodata) cells in one band.
    pub fn statistics_band(&self, band: isize) -> RasterResult<Statistics> {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let stride = self.rows * self.cols;
        let start = band as usize * stride;
        Ok(self.statistics_range(start, start + stride, self.nodata))
    }

    fn statistics_range(&self, start: usize, end: usize, nodata: f64) -> Statistics {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum = 0.0;
        let mut sum_sq = 0.0;
        let mut valid_count = 0usize;
        let mut nodata_count = 0usize;

        for i in start..end {
            let v = self.data.get_f64(i);
            if matches_nodata(v, nodata) || v.is_nan() {
                nodata_count += 1;
            } else {
                if v < min {
                    min = v;
                }
                if v > max {
                    max = v;
                }
                sum += v;
                sum_sq += v * v;
                valid_count += 1;
            }
        }

        let (mean, std_dev) = if valid_count == 0 {
            (0.0, 0.0)
        } else {
            let n = valid_count as f64;
            let mean = sum / n;
            let variance = (sum_sq / n - mean * mean).max(0.0);
            (mean, variance.sqrt())
        };

        Statistics {
            min: if valid_count == 0 { 0.0 } else { min },
            max: if valid_count == 0 { 0.0 } else { max },
            mean,
            std_dev,
            valid_count,
            nodata_count,
        }
    }

    // ─── Row and band slicing ──────────────────────────────────────────────

    /// Return a copy of one full band as row-major values.
    #[inline]
    pub fn band_slice(&self, band: isize) -> Vec<f64> {
        if band < 0 || band >= self.bands as isize {
            return Vec::new();
        }
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride;
        (start..start + band_stride).map(|i| self.data.get_f64(i)).collect()
    }

    /// Set one full band from row-major values.
    pub fn set_band_slice(&mut self, band: isize, values: &[f64]) -> RasterResult<()> {
        let expected = self.rows * self.cols;
        if values.len() != expected {
            return Err(RasterError::InvalidDimensions { cols: self.cols, rows: values.len() });
        }
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride;
        for (i, v) in values.iter().copied().enumerate() {
            self.data.set_f64(start + i, v);
        }
        Ok(())
    }

    /// Return a slice of the raw data for signed `(band, row)`.
    #[inline]
    pub fn row_slice(&self, band: isize, row: isize) -> Vec<f64> {
        if band < 0 || band >= self.bands as isize || row < 0 || row >= self.rows as isize {
            return Vec::new();
        }
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride + row as usize * self.cols;
        (start..start + self.cols).map(|i| self.data.get_f64(i)).collect()
    }

    /// Set all values in signed `(band, row)` from an `f64` slice.
    pub fn set_row_slice(&mut self, band: isize, row: isize, values: &[f64]) -> RasterResult<()> {
        if values.len() != self.cols {
            return Err(RasterError::InvalidDimensions { cols: values.len(), rows: self.rows });
        }
        if band < 0 || band >= self.bands as isize || row < 0 || row >= self.rows as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride + row as usize * self.cols;
        for (i, v) in values.iter().copied().enumerate() {
            self.data.set_f64(start + i, v);
        }
        Ok(())
    }

    /// Iterate over signed `(band, row, col, value)` for all valid cells.
    pub fn iter_valid(&self) -> impl Iterator<Item = (isize, isize, isize, f64)> + '_ {
        self.data.iter_f64().enumerate().filter_map(move |(idx, v)| {
            if self.is_nodata(v) {
                None
            } else {
                let band_stride = self.rows * self.cols;
                let band = idx / band_stride;
                let rem = idx % band_stride;
                let row = rem / self.cols;
                let col = rem % self.cols;
                Some((band as isize, row as isize, col as isize, v))
            }
        })
    }

    /// Iterate over signed `(row, col, value)` for all valid cells in one band.
    pub fn iter_valid_band(&self, band: isize) -> RasterResult<Box<dyn Iterator<Item = (isize, isize, f64)> + '_>> {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let b = band as usize;
        let band_stride = self.rows * self.cols;
        let start = b * band_stride;
        Ok(Box::new((0..band_stride).filter_map(move |i| {
            let v = self.data.get_f64(start + i);
            if self.is_nodata(v) { None } else { Some(((i / self.cols) as isize, (i % self.cols) as isize, v)) }
        })))
    }

    /// Iterate over row vectors (`Vec<f64>`) for one band from north to south.
    pub fn iter_band_rows(&self, band: isize) -> RasterResult<Box<dyn Iterator<Item = Vec<f64>> + '_>> {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        Ok(Box::new((0..self.rows).map(move |row| self.row_slice(band, row as isize))))
    }

    /// Traverse mutable native row slices for one band from north to south.
    pub fn for_each_band_row_mut<F>(&mut self, band: isize, mut f: F) -> RasterResult<()>
    where
        F: FnMut(isize, RasterRowMut<'_>),
    {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let b = band as usize;
        let band_stride = self.rows * self.cols;
        let start = b * band_stride;
        let end = start + band_stride;
        let cols = self.cols;
        macro_rules! walk {
            ($vec:expr, $variant:ident) => {
                for (row, chunk) in $vec[start..end].chunks_mut(cols).enumerate() {
                    f(row as isize, RasterRowMut::$variant(chunk));
                }
            };
        }
        match &mut self.data {
            RasterData::U8(v) => walk!(v, U8),
            RasterData::I8(v) => walk!(v, I8),
            RasterData::U16(v) => walk!(v, U16),
            RasterData::I16(v) => walk!(v, I16),
            RasterData::U32(v) => walk!(v, U32),
            RasterData::I32(v) => walk!(v, I32),
            RasterData::U64(v) => walk!(v, U64),
            RasterData::I64(v) => walk!(v, I64),
            RasterData::F32(v) => walk!(v, F32),
            RasterData::F64(v) => walk!(v, F64),
        }
        Ok(())
    }

    /// Traverse immutable native row slices for one band from north to south.
    pub fn for_each_band_row<F>(&self, band: isize, mut f: F) -> RasterResult<()>
    where
        F: FnMut(isize, RasterRowRef<'_>),
    {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let b = band as usize;
        let band_stride = self.rows * self.cols;
        let start = b * band_stride;
        let end = start + band_stride;
        let cols = self.cols;
        macro_rules! walk {
            ($vec:expr, $variant:ident) => {
                for (row, chunk) in $vec[start..end].chunks(cols).enumerate() {
                    f(row as isize, RasterRowRef::$variant(chunk));
                }
            };
        }
        match &self.data {
            RasterData::U8(v) => walk!(v, U8),
            RasterData::I8(v) => walk!(v, I8),
            RasterData::U16(v) => walk!(v, U16),
            RasterData::I16(v) => walk!(v, I16),
            RasterData::U32(v) => walk!(v, U32),
            RasterData::I32(v) => walk!(v, I32),
            RasterData::U64(v) => walk!(v, U64),
            RasterData::I64(v) => walk!(v, I64),
            RasterData::F32(v) => walk!(v, F32),
            RasterData::F64(v) => walk!(v, F64),
        }
        Ok(())
    }

    // ─── In-place updates ──────────────────────────────────────────────────

    /// Fill all cells with `value`.
    pub fn fill(&mut self, value: f64) {
        for i in 0..self.data.len() {
            self.data.set_f64(i, value);
        }
    }

    /// Fill all cells with the nodata value.
    pub fn fill_nodata(&mut self) {
        let nd = self.nodata;
        self.fill(nd);
    }

    /// Apply a function to every valid (non-nodata) cell value in-place.
    pub fn map_valid<F: Fn(f64) -> f64>(&mut self, f: F) {
        let nd = self.nodata;
        let nodata_nan = nd.is_nan();
        for i in 0..self.data.len() {
            let v = self.data.get_f64(i);
            let is_nd = if nodata_nan { v.is_nan() } else { (v - nd).abs() < 1e-10 * nd.abs().max(1.0) };
            if !is_nd {
                self.data.set_f64(i, f(v));
            }
        }
    }

    /// Apply a function to every valid (non-nodata) cell value in one band in-place.
    pub fn map_valid_band<F: Fn(f64) -> f64>(&mut self, band: isize, f: F) -> RasterResult<()> {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let nd = self.nodata;
        let nodata_nan = nd.is_nan();
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride;
        let end = start + band_stride;
        for i in start..end {
            let v = self.data.get_f64(i);
            let is_nd = if nodata_nan { v.is_nan() } else { (v - nd).abs() < 1e-10 * nd.abs().max(1.0) };
            if !is_nd {
                self.data.set_f64(i, f(v));
            }
        }
        Ok(())
    }

    /// Replace all occurrences of `from` with `to` in the data buffer.
    pub fn replace(&mut self, from: f64, to: f64) {
        for i in 0..self.data.len() {
            let v = self.data.get_f64(i);
            if (v - from).abs() < f64::EPSILON {
                self.data.set_f64(i, to);
            }
        }
    }

    /// Replace all occurrences of `from` with `to` in one band.
    pub fn replace_band(&mut self, band: isize, from: f64, to: f64) -> RasterResult<()> {
        if band < 0 || band >= self.bands as isize {
            return Err(RasterError::OutOfBounds { band, col: 0, row: 0, bands: self.bands, cols: self.cols, rows: self.rows });
        }
        let band_stride = self.rows * self.cols;
        let start = band as usize * band_stride;
        let end = start + band_stride;
        for i in start..end {
            let v = self.data.get_f64(i);
            if (v - from).abs() < f64::EPSILON {
                self.data.set_f64(i, to);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod extent_tests {
    use super::Extent;

    #[test]
    fn extent_of_north_up_grid_is_its_corners() {
        let e = Extent::from_geo_transform(&[100.0, 2.0, 0.0, 200.0, 0.0, -2.0], 10, 5);
        assert_eq!((e.x_min, e.y_min, e.x_max, e.y_max), (100.0, 190.0, 120.0, 200.0));
    }

    #[test]
    fn extent_of_rotated_grid_covers_all_four_corners() {
        let e = Extent::from_geo_transform(&[100.0, 2.0, 1.0, 200.0, 1.0, -2.0], 10, 5);
        assert_eq!((e.x_min, e.y_min, e.x_max, e.y_max), (100.0, 190.0, 125.0, 210.0));
    }
}

#[cfg(test)]
mod band_rows_tests {
    use super::RasterData;

    fn u16s(data: RasterData) -> Vec<u16> {
        let RasterData::U16(v) = data else { panic!("not UInt16") };
        v
    }

    #[test]
    fn rows_of_every_band_are_taken_and_joined_band_after_band() {
        // Two bands of 3 rows of 2 columns: band 0 holds 0..6, band 1 holds 10..16.
        let a = RasterData::U16((0..6).chain(10..16).collect());
        assert_eq!(u16s(a.band_rows(3, 1..3, 2, 2)), [2, 3, 4, 5, 12, 13, 14, 15]);
        // The rows of `a` from row 2 on, then the one row of `b`, in each band.
        let b = RasterData::U16(vec![100, 101, 200, 201]);
        assert_eq!(u16s(RasterData::join_band_rows(&a, 3, 2..3, &b, 1, 2, 2).unwrap()), [4, 5, 100, 101, 14, 15, 200, 201]);
        // Rows of another data type are refused.
        assert!(RasterData::join_band_rows(&a, 3, 2..3, &RasterData::F32(vec![0.0; 4]), 1, 2, 2).is_err());
    }
}
