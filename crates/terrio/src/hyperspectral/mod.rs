// SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Hyperspectral sensor I/O, GLT orthorectification, wavelength selection and spectral extraction.
//!
//! Enabled by the `hyperspectral` Cargo feature (which depends on `netcdf-hdf5`). Supported
//! sensors follow [HyperCoast](https://github.com/opengeos/HyperCoast): EMIT, PACE, NEON AOP,
//! PRISMA, Planet Tanager, AVIRIS (ENVI and NetCDF-4), EnMAP, DESIS and Wyvern.
//!
//! Opening a [`SpectralCube`] reads only metadata (wavelengths, FWHM, georeferencing and sensor
//! attributes). Band selections and spatial crops remain lazy until pixels are materialized by
//! [`SpectralCube::read_f32`], [`SpectralCube::extract_point`], [`SpectralCube::to_raster`] or
//! [`SpectralCube::write_netcdf`].

pub mod glt;
mod sensors;
pub mod tables;

use crate::crs::{SpatialRef, Transformer};
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::multidim::{self, ArrayInfo, Dimension, Group};
use crate::raster::CrsInfo;
use crate::raster::RasterData;
use crate::{DataType, Error, LazyRaster, Raster, RasterDataset, RasterWriteOptions, Result, Window, WindowOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

pub use glt::{Glt, build_emit_quality_mask, unpack_emit_band_mask};

/// Supported hyperspectral sensors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sensor {
    /// NASA EMIT (Earth Surface Mineral Dust Source Investigation) NetCDF-4.
    Emit,
    /// NASA PACE OCI (L2 AOP/BGC) NetCDF-4.
    Pace,
    /// NEON Airborne Observation Platform (AOP) HDF5.
    Neon,
    /// ASI PRISMA L2D HDF-EOS5 (`.he5`).
    Prisma,
    /// Planet Tanager HDF5 (`basic_radiance`, `ortho_radiance`, `basic_sr`, `ortho_sr`).
    Tanager,
    /// NASA AVIRIS Classic/NG (ENVI `.hdr`) or AVIRIS-3/5 (NetCDF-4).
    Aviris,
    /// DLR EnMAP GeoTIFF/COG with companion `*METADATA.xml`.
    Enmap,
    /// DLR DESIS GeoTIFF.
    Desis,
    /// Wyvern Dragonette GeoTIFF.
    Wyvern,
}

impl Sensor {
    /// Canonical lowercase sensor name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Emit => "emit",
            Self::Pace => "pace",
            Self::Neon => "neon",
            Self::Prisma => "prisma",
            Self::Tanager => "tanager",
            Self::Aviris => "aviris",
            Self::Enmap => "enmap",
            Self::Desis => "desis",
            Self::Wyvern => "wyvern",
        }
    }
}

impl fmt::Display for Sensor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Sensor {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "emit" => Ok(Self::Emit),
            "pace" | "pace_aop" | "pace_bgc" => Ok(Self::Pace),
            "neon" | "neon_aop" => Ok(Self::Neon),
            "prisma" => Ok(Self::Prisma),
            "tanager" => Ok(Self::Tanager),
            "aviris" | "aviris_ng" | "aviris3" | "aviris5" => Ok(Self::Aviris),
            "enmap" => Ok(Self::Enmap),
            "desis" => Ok(Self::Desis),
            "wyvern" => Ok(Self::Wyvern),
            other => Err(Error::InvalidArgument(format!(
                "hyperspectral: unknown sensor '{other}' (expected one of emit, pace, neon, prisma, tanager, aviris, enmap, desis, wyvern)"
            ))),
        }
    }
}

/// Strategy for matching requested wavelengths against a cube's band centers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WavelengthMethod {
    /// Select the band whose center wavelength minimizes `|lambda - target|`.
    #[default]
    Nearest,
    /// Require an exact match within `1e-3` nm.
    Exact,
}

impl FromStr for WavelengthMethod {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "nearest" => Ok(Self::Nearest),
            "exact" => Ok(Self::Exact),
            other => {
                Err(Error::InvalidArgument(format!("hyperspectral: unknown wavelength method '{other}' (expected 'nearest' or 'exact')")))
            }
        }
    }
}

/// Options controlling how a hyperspectral scene is opened.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    /// Explicit sensor override; auto-detected from file structure and filename when `None`.
    pub sensor: Option<Sensor>,
    /// Orthorectify EMIT scenes using their GLT arrays (default `true`).
    pub ortho: bool,
    /// Data variable to read (for example `"Rrs"` or `"chlor_a"` for PACE, `"reflectance"` for AVIRIS).
    pub variable: Option<String>,
    /// Product variant hint (for example Tanager `"basic_radiance"`, `"ortho_radiance"`, `"basic_sr"`, `"ortho_sr"`).
    pub product: Option<String>,
    /// Group name hint (for example AVIRIS-3/5 NetCDF `"reflectance"` group).
    pub group: Option<String>,
    /// Explicit band center wavelengths in nanometers (overrides sensor/file wavelengths).
    pub wavelengths: Option<Vec<f64>>,
    /// Explicit band FWHM values in nanometers.
    pub fwhm: Option<Vec<f64>>,
    /// Inline STAC item JSON string providing `eo:bands` metadata (used by Tanager).
    pub stac_item_json: Option<String>,
    /// Optional remote STAC item URL providing `eo:bands` metadata (used by Tanager on native builds with `remote`).
    pub stac_url: Option<String>,
    /// Optional path to an EnMAP `*METADATA.xml` file (or inline XML text starting with `<`).
    pub metadata_xml: Option<String>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            sensor: None,
            ortho: true,
            variable: None,
            product: None,
            group: None,
            wavelengths: None,
            fwhm: None,
            stac_item_json: None,
            stac_url: None,
            metadata_xml: None,
        }
    }
}

/// Spatial georeferencing of a [`SpectralCube`].
#[derive(Debug, Clone)]
pub enum Georeferencing {
    /// Regular grid described by a CRS and GDAL-style 6-element affine geotransform.
    Grid {
        /// Coordinate reference system.
        crs: CrsInfo,
        /// GDAL affine geotransform `[x0, dx, rx, y0, ry, dy]`.
        geo_transform: [f64; 6],
    },
    /// Curvilinear 2-D swath geolocation arrays (`rows * cols`, row-major, in degrees).
    Swath {
        /// Coordinate reference system of the geolocation arrays (typically EPSG:4326).
        crs: CrsInfo,
        /// Per-pixel latitude array (`rows * cols`).
        latitude: Arc<Vec<f64>>,
        /// Per-pixel longitude array (`rows * cols`).
        longitude: Arc<Vec<f64>>,
    },
    /// Ungeoreferenced raw sensor geometry.
    None,
}

/// JSON-serializable metadata summary for a [`SpectralCube`].
#[derive(Debug, Clone, Serialize)]
pub struct CubeInfo {
    /// Sensor identifier.
    pub sensor: Sensor,
    /// Active data variable name (for example `"reflectance"`, `"Rrs"`, `"toa_radiance"`).
    pub variable: String,
    /// Number of bands currently selected.
    pub bands: usize,
    /// Number of rows (`y` / `latitude` / `downtrack`).
    pub rows: usize,
    /// Number of columns (`x` / `longitude` / `crosstrack`).
    pub cols: usize,
    /// Center wavelengths in nanometers for each selected band.
    pub wavelengths_nm: Vec<f64>,
    /// Full width at half maximum in nanometers, when available.
    pub fwhm_nm: Option<Vec<f64>>,
    /// Per-band quality flag (`true` = good wavelength), when available.
    pub good_wavelengths: Option<Vec<bool>>,
    /// CRS string (for example `"EPSG:4326"` or WKT), when available.
    pub crs: Option<String>,
    /// GDAL affine geotransform, for regular grid cubes.
    pub geo_transform: Option<[f64; 6]>,
    /// Whether the cube carries 2-D swath latitude/longitude geolocation arrays.
    pub has_swath_coords: bool,
    /// Whether EMIT GLT orthorectification is active on this cube.
    pub orthorectified: bool,
    /// Declared source nodata/fill value, when known.
    pub nodata: Option<f64>,
    /// Sensor and file attributes.
    pub attributes: Value,
}

/// Spectral signature extracted at a single pixel or geographic point.
#[derive(Debug, Clone, Serialize)]
pub struct SpectralProfile {
    /// Center wavelengths in nanometers.
    pub wavelengths_nm: Vec<f64>,
    /// Spectral values (in `f32`, `NaN` for masked/fill bands).
    pub values: Vec<f32>,
    /// Row index in the cube.
    pub row: usize,
    /// Column index in the cube.
    pub col: usize,
    /// Pixel latitude in WGS 84 degrees (when georeferenced, else `NaN`).
    pub latitude: f64,
    /// Pixel longitude in WGS 84 degrees (when georeferenced, else `NaN`).
    pub longitude: f64,
}

/// Backing pixel storage for a [`SpectralCube`], kept lazy until materialized.
#[derive(Clone)]
pub(crate) enum CubeSource {
    /// Lazy numeric 2-D or 3-D array from `terrio::multidim` (NetCDF-4 / HDF5 / Zarr).
    Multidim {
        array: multidim::Array,
        /// Spectral band axis index, or `None` for lazy 2-D single-variable products (such as PACE BGC `chlor_a`).
        band_axis: Option<usize>,
        row_axis: usize,
        col_axis: usize,
        scale: f64,
        offset: f64,
        fill_value: Option<f64>,
        /// Optional valid raw range `(min_inclusive, max_inclusive)` applied before scaling (used by NEON).
        valid_raw_range: Option<(f64, f64)>,
        /// Optional GLT orthorectification applied lazily to selected bands.
        glt: Option<Arc<Glt>>,
        /// Optional elevation array (EMIT `elev`) for optional retrieval.
        elev: Option<multidim::Array>,
        /// Source row/col window for non-GLT grid crops `(row_off, col_off, rows, cols)`.
        window: Option<(usize, usize, usize, usize)>,
    },
    /// Lazy PRISMA VNIR + SWIR dual-cube storage (reads only selected VNIR/SWIR slices).
    Prisma {
        vnir: multidim::Array,
        swir: multidim::Array,
        vnir_min: f64,
        vnir_max: f64,
        swir_min: f64,
        swir_max: f64,
        fill_value: f64,
        /// Maps each logical sorted band index to `(is_swir, source_band_index)`.
        band_map: Vec<(bool, usize)>,
        window: Option<(usize, usize, usize, usize)>,
    },
    /// GeoTIFF/COG/ENVI raster backing (lazy path or in-memory `RasterDataset`).
    Raster { backing: RasterBacking, scale: f64, offset: f64, fill_value: Option<f64>, window: Option<(usize, usize, usize, usize)> },
}

#[derive(Clone)]
pub(crate) enum RasterBacking {
    Path(String),
    Dataset(Arc<RasterDataset>),
}

/// A lazy hyperspectral data cube with spectral wavelengths, georeferencing and sensor metadata.
#[derive(Clone)]
pub struct SpectralCube {
    pub(crate) sensor: Sensor,
    pub(crate) variable: String,
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    /// Full (or selected) center wavelengths in nanometers.
    pub(crate) wavelengths_nm: Vec<f64>,
    pub(crate) fwhm_nm: Option<Vec<f64>>,
    pub(crate) good_wavelengths: Option<Vec<bool>>,
    /// Source band indices corresponding 1-to-1 with `wavelengths_nm`.
    pub(crate) band_indices: Vec<usize>,
    pub(crate) georef: Georeferencing,
    pub(crate) orthorectified: bool,
    pub(crate) nodata: Option<f64>,
    pub(crate) attributes: Value,
    pub(crate) source: CubeSource,
}

impl fmt::Debug for SpectralCube {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpectralCube")
            .field("sensor", &self.sensor)
            .field("variable", &self.variable)
            .field("shape", &(self.bands(), self.rows, self.cols))
            .field("orthorectified", &self.orthorectified)
            .finish_non_exhaustive()
    }
}

/// Detects the hyperspectral [`Sensor`] of a file path or URL from its structure and filename.
pub fn detect_sensor(path: &str) -> Result<Sensor> {
    sensors::detect_sensor(path)
}

/// Opens a hyperspectral file or remote URL lazily, reading only metadata and coordinate arrays.
pub fn open(path: &str, options: &OpenOptions) -> Result<SpectralCube> {
    sensors::open(path, options)
}

/// Opens a hyperspectral scene from in-memory bytes (for WebAssembly and Python/Rust buffers).
pub fn open_bytes(bytes: Vec<u8>, filename: &str, options: &OpenOptions) -> Result<SpectralCube> {
    sensors::open_bytes(bytes, filename, options)
}

impl SpectralCube {
    /// Returns a JSON-serializable summary of the cube's metadata without reading pixel payloads.
    pub fn info(&self) -> CubeInfo {
        let (crs, geo_transform, has_swath_coords) = match &self.georef {
            Georeferencing::Grid { crs, geo_transform } => (crs_label(crs), Some(*geo_transform), false),
            Georeferencing::Swath { crs, .. } => (crs_label(crs), None, true),
            Georeferencing::None => (None, None, false),
        };
        CubeInfo {
            sensor: self.sensor,
            variable: self.variable.clone(),
            bands: self.bands(),
            rows: self.rows,
            cols: self.cols,
            wavelengths_nm: self.wavelengths_nm.clone(),
            fwhm_nm: self.fwhm_nm.clone(),
            good_wavelengths: self.good_wavelengths.clone(),
            crs,
            geo_transform,
            has_swath_coords,
            orthorectified: self.orthorectified,
            nodata: self.nodata,
            attributes: self.attributes.clone(),
        }
    }

    /// Sensor that produced this cube.
    pub fn sensor(&self) -> Sensor {
        self.sensor
    }

    /// Primary variable name (for example `"reflectance"`, `"Rrs"`, `"toa_radiance"`).
    pub fn variable(&self) -> &str {
        &self.variable
    }

    /// Shape `(bands, rows, cols)` of the cube.
    pub fn shape(&self) -> (usize, usize, usize) {
        (self.bands(), self.rows, self.cols)
    }

    /// Number of selected spectral bands.
    pub fn bands(&self) -> usize {
        self.band_indices.len()
    }

    /// Number of rows (`y` / `latitude` / `downtrack`).
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Number of columns (`x` / `longitude` / `crosstrack`).
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Band center wavelengths in nanometers.
    pub fn wavelengths_nm(&self) -> &[f64] {
        &self.wavelengths_nm
    }

    /// Band full width at half maximum in nanometers, when available.
    pub fn fwhm_nm(&self) -> Option<&[f64]> {
        self.fwhm_nm.as_deref()
    }

    /// Good-wavelength flags (`true` = valid band), when available.
    pub fn good_wavelengths(&self) -> Option<&[bool]> {
        self.good_wavelengths.as_deref()
    }

    /// Spatial georeferencing of this cube.
    pub fn georef(&self) -> &Georeferencing {
        &self.georef
    }

    /// Coordinate reference system, when available.
    pub fn crs(&self) -> Option<&CrsInfo> {
        match &self.georef {
            Georeferencing::Grid { crs, .. } | Georeferencing::Swath { crs, .. } if crs_present(crs) => Some(crs),
            _ => None,
        }
    }

    /// Human-readable CRS label (`"EPSG:xxxx"` or WKT), without constructing full [`CubeInfo`].
    pub fn crs_name(&self) -> Option<String> {
        self.crs().and_then(crs_label)
    }

    /// GDAL affine geotransform `[x0, dx, rx, y0, ry, dy]`, for regular grids.
    pub fn geo_transform(&self) -> Option<[f64; 6]> {
        match self.georef {
            Georeferencing::Grid { geo_transform, .. } => Some(geo_transform),
            _ => None,
        }
    }

    /// 2-D `(latitude, longitude)` swath geolocation arrays (`rows * cols`, row-major), when present.
    pub fn swath_coords(&self) -> Option<(&[f64], &[f64])> {
        match &self.georef {
            Georeferencing::Swath { latitude, longitude, .. } => Some((latitude.as_slice(), longitude.as_slice())),
            _ => None,
        }
    }

    /// 1-D pixel-center `x` (or `longitude`) coordinates for unrotated regular grid cubes.
    pub fn x_coords(&self) -> Option<Vec<f64>> {
        let gt = self.geo_transform()?;
        if gt[2] != 0.0 || gt[4] != 0.0 {
            return None;
        }
        Some((0..self.cols).map(|c| (gt[0] + 0.5 * gt[1]) + (c as f64) * gt[1]).collect())
    }

    /// 1-D pixel-center `y` (or `latitude`) coordinates for unrotated regular grid cubes.
    pub fn y_coords(&self) -> Option<Vec<f64>> {
        let gt = self.geo_transform()?;
        if gt[2] != 0.0 || gt[4] != 0.0 {
            return None;
        }
        Some((0..self.rows).map(|r| (gt[3] + 0.5 * gt[5]) + (r as f64) * gt[5]).collect())
    }

    /// Whether GLT orthorectification is enabled on this cube.
    pub fn orthorectified(&self) -> bool {
        self.orthorectified
    }

    /// Declared source fill/nodata value, when present.
    pub fn nodata(&self) -> Option<f64> {
        self.nodata
    }

    /// Sensor and file attributes.
    pub fn attributes(&self) -> &Value {
        &self.attributes
    }

    /// Reads the per-pixel elevation array (`rows * cols`) when present (for example EMIT `elev`),
    /// orthorectified through the active GLT when [`Self::orthorectified`] is `true`.
    pub fn elevation(&self) -> Result<Option<Vec<f32>>> {
        let CubeSource::Multidim { elev: Some(arr), glt, .. } = &self.source else {
            return Ok(None);
        };
        let buf = arr.read()?;
        let raw = buffer_to_f32(&buf)?;
        let shape = arr.shape();
        if shape.len() != 2 {
            return Ok(None);
        }
        let fill = self.nodata.unwrap_or(-9999.0) as f32;
        if let Some(glt) = glt {
            Ok(Some(glt.apply_2d_f32(&raw, shape[0], shape[1], Some(fill))?))
        } else {
            Ok(Some(raw.into_iter().map(|v| if v == fill { f32::NAN } else { v }).collect()))
        }
    }

    /// Lazily selects zero-based band indices from the current cube without reading pixel payloads.
    pub fn select_band_indices(&self, indices: &[usize]) -> Result<Self> {
        if indices.is_empty() {
            return Err(Error::InvalidArgument("hyperspectral: band selection cannot be empty".into()));
        }
        let n = self.bands();
        for &idx in indices {
            if idx >= n {
                return Err(Error::InvalidArgument(format!("hyperspectral: band index {idx} out of bounds for {n} bands")));
            }
        }
        let mut next = self.clone();
        next.wavelengths_nm =
            if self.wavelengths_nm.len() == n { indices.iter().map(|&i| self.wavelengths_nm[i]).collect() } else { Vec::new() };
        next.fwhm_nm = self.fwhm_nm.as_ref().filter(|v| v.len() == n).map(|v| indices.iter().map(|&i| v[i]).collect());
        next.good_wavelengths = self.good_wavelengths.as_ref().filter(|v| v.len() == n).map(|v| indices.iter().map(|&i| v[i]).collect());
        next.band_indices = indices.iter().map(|&i| self.band_indices[i]).collect();
        Ok(next)
    }

    /// Lazily selects the bands matching `targets_nm` (in nanometers) using `method`.
    pub fn select_wavelengths(&self, targets_nm: &[f64], method: WavelengthMethod) -> Result<Self> {
        if targets_nm.is_empty() {
            return Err(Error::InvalidArgument("hyperspectral: wavelength selection cannot be empty".into()));
        }
        if self.wavelengths_nm.is_empty() {
            return Err(Error::InvalidData("hyperspectral: cube has no wavelengths".into()));
        }
        let mut indices = Vec::with_capacity(targets_nm.len());
        for &target in targets_nm {
            if !target.is_finite() {
                return Err(Error::InvalidArgument("hyperspectral: requested wavelength must be finite".into()));
            }
            let (best_idx, best_diff) = self
                .wavelengths_nm
                .iter()
                .enumerate()
                .filter(|(_, w)| w.is_finite())
                .map(|(i, &w)| (i, (w - target).abs()))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .ok_or_else(|| Error::InvalidData("hyperspectral: cube has no finite wavelengths".into()))?;
            if method == WavelengthMethod::Exact && best_diff > 1e-3 {
                return Err(Error::InvalidArgument(format!(
                    "hyperspectral: no exact wavelength match for {target} nm (nearest is {} nm)",
                    self.wavelengths_nm[best_idx]
                )));
            }
            indices.push(best_idx);
        }
        self.select_band_indices(&indices)
    }

    /// Lazily selects all bands whose center wavelength lies in `[min_nm, max_nm]`.
    pub fn select_wavelength_range(&self, min_nm: f64, max_nm: f64) -> Result<Self> {
        if self.wavelengths_nm.is_empty() {
            return Err(Error::InvalidData("hyperspectral: cube has no wavelengths".into()));
        }
        let (lo, hi) = (min_nm.min(max_nm), min_nm.max(max_nm));
        let indices: Vec<usize> =
            self.wavelengths_nm.iter().enumerate().filter_map(|(i, &w)| (w.is_finite() && w >= lo && w <= hi).then_some(i)).collect();
        if indices.is_empty() {
            return Err(Error::InvalidArgument(format!("hyperspectral: no bands fall in [{lo}, {hi}] nm")));
        }
        self.select_band_indices(&indices)
    }

    /// Lazily crops a georeferenced grid cube to `[xmin, ymin, xmax, ymax]` in the cube's CRS.
    ///
    /// For GLT-backed cubes (such as orthorectified EMIT), this crops the GLT before
    /// orthorectification so only the source swath bounding window is read.
    pub fn crop_bbox(&self, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> Result<Self> {
        let Georeferencing::Grid { crs, geo_transform } = &self.georef else {
            return Err(Error::Unsupported("hyperspectral: crop_bbox is only supported for georeferenced grid cubes".into()));
        };
        if let CubeSource::Multidim {
            array,
            band_axis,
            row_axis,
            col_axis,
            scale,
            offset,
            fill_value,
            valid_raw_range,
            glt: Some(glt),
            elev,
            window: _,
        } = &self.source
        {
            let cropped = Arc::new(glt.crop_bbox(xmin, ymin, xmax, ymax)?);
            let mut next = self.clone();
            next.rows = cropped.rows;
            next.cols = cropped.cols;
            next.georef = Georeferencing::Grid { crs: cropped.crs.clone(), geo_transform: cropped.geo_transform };
            next.source = CubeSource::Multidim {
                array: array.clone(),
                band_axis: *band_axis,
                row_axis: *row_axis,
                col_axis: *col_axis,
                scale: *scale,
                offset: *offset,
                fill_value: *fill_value,
                valid_raw_range: *valid_raw_range,
                glt: Some(cropped),
                elev: elev.clone(),
                window: None,
            };
            return Ok(next);
        }

        let gt = *geo_transform;
        if gt[1] == 0.0 || gt[5] == 0.0 || gt[2] != 0.0 || gt[4] != 0.0 {
            return Err(Error::Unsupported("hyperspectral: crop_bbox requires an unrotated grid geotransform".into()));
        }
        const EPS: f64 = 1e-9;
        let (x0, x1) = (xmin.min(xmax), xmin.max(xmax));
        let (y0, y1) = (ymin.min(ymax), ymin.max(ymax));
        let (c_lo, c_hi) =
            if gt[1] > 0.0 { ((x0 - gt[0]) / gt[1], (x1 - gt[0]) / gt[1]) } else { ((x1 - gt[0]) / gt[1], (x0 - gt[0]) / gt[1]) };
        let c_start = (c_lo + EPS).floor().clamp(0.0, self.cols as f64) as usize;
        let c_end = (c_hi - EPS).ceil().clamp(0.0, self.cols as f64) as usize;

        let (r_lo, r_hi) =
            if gt[5] < 0.0 { ((y1 - gt[3]) / gt[5], (y0 - gt[3]) / gt[5]) } else { ((y0 - gt[3]) / gt[5], (y1 - gt[3]) / gt[5]) };
        let r_start = (r_lo + EPS).floor().clamp(0.0, self.rows as f64) as usize;
        let r_end = (r_hi - EPS).ceil().clamp(0.0, self.rows as f64) as usize;

        if r_start >= r_end || c_start >= c_end {
            return Err(Error::InvalidArgument("hyperspectral: crop bounding box does not intersect the cube".into()));
        }
        let new_rows = r_end - r_start;
        let new_cols = c_end - c_start;
        let new_gt = [gt[0] + (c_start as f64) * gt[1], gt[1], 0.0, gt[3] + (r_start as f64) * gt[5], 0.0, gt[5]];
        let mut next = self.clone();
        next.rows = new_rows;
        next.cols = new_cols;
        next.georef = Georeferencing::Grid { crs: crs.clone(), geo_transform: new_gt };
        match &mut next.source {
            CubeSource::Multidim { window, .. } | CubeSource::Prisma { window, .. } | CubeSource::Raster { window, .. } => {
                let (prev_r, prev_c) = window.map_or((0, 0), |(r, c, _, _)| (r, c));
                *window = Some((prev_r + r_start, prev_c + c_start, new_rows, new_cols));
            }
        }
        Ok(next)
    }

    /// Reads all currently selected bands as a band-major `f32` vector `[bands, rows, cols]`.
    ///
    /// Source fill/nodata values and invalid GLT pixels are returned as `f32::NAN`.
    pub fn read_f32(&self) -> Result<Vec<f32>> {
        self.read_source_bands(&self.band_indices)
    }

    /// Reads a single logical band (`0..self.bands()`) as a row-major `f32` plane `[rows, cols]`.
    pub fn read_band_f32(&self, band_index: usize) -> Result<Vec<f32>> {
        let &src_band = self
            .band_indices
            .get(band_index)
            .ok_or_else(|| Error::InvalidArgument(format!("hyperspectral: band index {band_index} out of bounds")))?;
        self.read_source_bands(&[src_band])
    }

    /// Extracts the spectral profile at pixel `(row, col)` across all selected bands without
    /// materializing the full spatial scene.
    pub fn extract_pixel(&self, row: usize, col: usize) -> Result<SpectralProfile> {
        if row >= self.rows || col >= self.cols {
            return Err(Error::InvalidArgument(format!(
                "hyperspectral: pixel ({row}, {col}) out of bounds for {}x{}",
                self.rows, self.cols
            )));
        }
        let values = self.read_single_pixel(row, col)?;
        let (latitude, longitude) = self.pixel_latlon(row, col);
        Ok(SpectralProfile { wavelengths_nm: self.wavelengths_nm.clone(), values, row, col, latitude, longitude })
    }

    /// Extracts the spectral profile at WGS 84 `(lat, lon)` by projecting into the cube's CRS
    /// (for grid cubes) or finding the nearest pixel in 2-D swath geolocation arrays.
    pub fn extract_point(&self, lat: f64, lon: f64) -> Result<SpectralProfile> {
        if !lat.is_finite() || !lon.is_finite() {
            return Err(Error::InvalidArgument("hyperspectral: point coordinates must be finite".into()));
        }
        let (row, col) = match &self.georef {
            Georeferencing::Grid { crs, geo_transform } => {
                let (x, y) = if !crs_present(crs) || crs.epsg == Some(4326) {
                    (lon, lat)
                } else {
                    let src = SpatialRef::from_epsg(4326)?;
                    let dst = crate::drivers::common::spatial_ref(crs);
                    Transformer::new(&src, &dst)?.transform(lon, lat)?
                };
                let gt = *geo_transform;
                let det = gt[1] * gt[5] - gt[2] * gt[4];
                if det == 0.0 {
                    return Err(Error::InvalidData("hyperspectral: singular geotransform".into()));
                }
                let dx = x - gt[0];
                let dy = y - gt[3];
                let cf = (gt[5] * dx - gt[2] * dy) / det;
                let rf = (-gt[4] * dx + gt[1] * dy) / det;
                if !cf.is_finite() || !rf.is_finite() {
                    return Err(Error::InvalidArgument(format!("hyperspectral: point ({lat}, {lon}) projected to non-finite coordinates")));
                }
                let c = cf.floor() as isize;
                let r = rf.floor() as isize;
                if r < 0 || c < 0 || (r as usize) >= self.rows || (c as usize) >= self.cols {
                    return Err(Error::InvalidArgument(format!(
                        "hyperspectral: point ({lat}, {lon}) falls outside cube bounds ({}x{})",
                        self.rows, self.cols
                    )));
                }
                (r as usize, c as usize)
            }
            Georeferencing::Swath { latitude, longitude, .. } => {
                let cos_lat = lat.to_radians().cos();
                let mut best_idx = None;
                let mut best_d2 = f64::INFINITY;
                for (i, (&la, &lo)) in latitude.iter().zip(longitude.iter()).enumerate() {
                    if !la.is_finite() || !lo.is_finite() {
                        continue;
                    }
                    let dlat = la - lat;
                    let dlon = ((lo - lon + 180.0).rem_euclid(360.0) - 180.0) * cos_lat;
                    let d2 = dlat * dlat + dlon * dlon;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_idx = Some(i);
                    }
                }
                let idx =
                    best_idx.ok_or_else(|| Error::InvalidData("hyperspectral: swath has no finite geolocation coordinates".into()))?;
                (idx / self.cols, idx % self.cols)
            }
            Georeferencing::None => {
                return Err(Error::Unsupported("hyperspectral: cannot extract geographic point from an ungeoreferenced cube".into()));
            }
        };
        let mut prof = self.extract_pixel(row, col)?;
        if !prof.latitude.is_finite() || !prof.longitude.is_finite() {
            prof.latitude = lat;
            prof.longitude = lon;
        }
        Ok(prof)
    }

    /// Converts the selected cube into a band-major `F32` [`RasterDataset`] with CRS,
    /// geotransform, `NaN` nodata and wavelength metadata.
    ///
    /// Returns [`Error::Unsupported`] for 2-D curvilinear swath cubes (such as PACE or
    /// unorthorectified EMIT/Tanager), which do not have a regular grid geotransform.
    pub fn to_raster(&self) -> Result<RasterDataset> {
        let (gt, crs) = match &self.georef {
            Georeferencing::Grid { crs, geo_transform } => (*geo_transform, crs.clone()),
            Georeferencing::Swath { .. } => {
                return Err(Error::Unsupported(
                    "hyperspectral: cannot export a curvilinear swath cube to a regular-grid raster; use write_netcdf/write_zarr or orthorectify first".into(),
                ));
            }
            Georeferencing::None => ([0.0, 1.0, 0.0, 0.0, 0.0, 1.0], CrsInfo::default()),
        };
        let data = self.read_f32()?;
        let mut raster =
            crate::drivers::common::make_raster(self.cols, self.rows, self.bands(), RasterData::F32(data), gt, crs, Some(f64::NAN))?;
        raster.metadata.push(("sensor".into(), self.sensor.as_str().into()));
        raster.metadata.push(("variable".into(), self.variable.clone()));
        if !self.wavelengths_nm.is_empty() {
            raster.metadata.push(("wavelength_units".into(), "nm".into()));
            raster.metadata.push(("wavelength".into(), self.wavelengths_nm.iter().map(|w| format!("{w}")).collect::<Vec<_>>().join(", ")));
            for (i, w) in self.wavelengths_nm.iter().enumerate() {
                raster.metadata.push((format!("band_{}_wavelength", i + 1), format!("{w}")));
                raster.metadata.push((format!("band_{}_name", i + 1), format!("{w} nm")));
            }
        }
        Ok(RasterDataset::with_driver(raster, RasterDriver::GTiff, true))
    }

    /// Writes the selected cube to a raster format (GeoTIFF, COG, ENVI, etc.).
    pub fn write_raster(&self, path: &str, options: &RasterWriteOptions) -> Result<()> {
        let ds = self.to_raster()?;
        crate::write_raster_dataset(&ds, path, options)
    }

    /// Converts the selected cube into a CF-oriented [`multidim::Dataset`] with dimensions
    /// `(wavelength, y, x)` (or `(wavelength, latitude, longitude)` for EPSG:4326 grids),
    /// or `(y, x)` for single-band non-spectral products without wavelengths.
    pub fn to_multidim(&self) -> Result<multidim::Dataset> {
        let values = self.read_f32()?;
        let is_geographic = matches!(&self.georef, Georeferencing::Grid { crs, .. } if crs.epsg == Some(4326));
        let (y_name, x_name) = if is_geographic { ("latitude", "longitude") } else { ("y", "x") };
        let has_wavelength = !self.wavelengths_nm.is_empty() || self.bands() > 1;

        let d_wl = has_wavelength.then(|| Dimension {
            name: "wavelength".into(),
            path: "/wavelength".into(),
            size: self.bands(),
            unlimited: false,
            indexing_variable: (!self.wavelengths_nm.is_empty()).then(|| "/wavelength".into()),
        });
        let has_1d_xy = self.x_coords().is_some();
        let d_y = Dimension {
            name: y_name.into(),
            path: format!("/{y_name}"),
            size: self.rows,
            unlimited: false,
            indexing_variable: has_1d_xy.then(|| format!("/{y_name}")),
        };
        let d_x = Dimension {
            name: x_name.into(),
            path: format!("/{x_name}"),
            size: self.cols,
            unlimited: false,
            indexing_variable: has_1d_xy.then(|| format!("/{x_name}")),
        };

        let mut root = Group::new("/");
        root.attributes = serde_json::json!({
            "Conventions": "CF-1.8",
            "sensor": self.sensor.as_str(),
            "crs": self.crs().and_then(crs_label),
        });
        if let Some(ref dw) = d_wl {
            root.dimensions = vec![dw.clone(), d_y.clone(), d_x.clone()];
        } else {
            root.dimensions = vec![d_y.clone(), d_x.clone()];
        }

        if let Some(ref dw) = d_wl
            && !self.wavelengths_nm.is_empty()
        {
            let wl_bytes: Vec<u8> = self.wavelengths_nm.iter().flat_map(|v| v.to_le_bytes()).collect();
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: "wavelength".into(),
                    path: "/wavelength".into(),
                    data_type: DataType::F64,
                    dimensions: vec![dw.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": "nm", "long_name": "center wavelength"}),
                    coordinates: vec!["/wavelength".into()],
                },
                wl_bytes,
            )?);
        }

        if let (Some(dw), Some(fwhm)) = (&d_wl, &self.fwhm_nm) {
            let fwhm_bytes: Vec<u8> = fwhm.iter().flat_map(|v| v.to_le_bytes()).collect();
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: "fwhm".into(),
                    path: "/fwhm".into(),
                    data_type: DataType::F64,
                    dimensions: vec![dw.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": "nm", "long_name": "full width at half maximum"}),
                    coordinates: vec!["/wavelength".into()],
                },
                fwhm_bytes,
            )?);
        }

        let mut data_coords = vec!["/wavelength".into()];
        if let (Some(xs), Some(ys)) = (self.x_coords(), self.y_coords()) {
            let y_bytes: Vec<u8> = ys.iter().flat_map(|v| v.to_le_bytes()).collect();
            let x_bytes: Vec<u8> = xs.iter().flat_map(|v| v.to_le_bytes()).collect();
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: y_name.into(),
                    path: format!("/{y_name}"),
                    data_type: DataType::F64,
                    dimensions: vec![d_y.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": if is_geographic { "degrees_north" } else { "m" }}),
                    coordinates: vec![format!("/{y_name}")],
                },
                y_bytes,
            )?);
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: x_name.into(),
                    path: format!("/{x_name}"),
                    data_type: DataType::F64,
                    dimensions: vec![d_x.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": if is_geographic { "degrees_east" } else { "m" }}),
                    coordinates: vec![format!("/{x_name}")],
                },
                x_bytes,
            )?);
            data_coords.push(format!("/{y_name}"));
            data_coords.push(format!("/{x_name}"));
        } else if let Georeferencing::Swath { latitude, longitude, .. } = &self.georef {
            let lat_bytes: Vec<u8> = latitude.iter().flat_map(|v| v.to_le_bytes()).collect();
            let lon_bytes: Vec<u8> = longitude.iter().flat_map(|v| v.to_le_bytes()).collect();
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: "latitude".into(),
                    path: "/latitude".into(),
                    data_type: DataType::F64,
                    dimensions: vec![d_y.clone(), d_x.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": "degrees_north"}),
                    coordinates: vec![],
                },
                lat_bytes,
            )?);
            root.arrays.push(multidim::Array::from_bytes(
                ArrayInfo {
                    name: "longitude".into(),
                    path: "/longitude".into(),
                    data_type: DataType::F64,
                    dimensions: vec![d_y.clone(), d_x.clone()],
                    chunks: None,
                    attributes: serde_json::json!({"units": "degrees_east"}),
                    coordinates: vec![],
                },
                lon_bytes,
            )?);
            data_coords.push("/latitude".into());
            data_coords.push("/longitude".into());
        }

        let val_bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let data_dims = if let Some(dw) = d_wl { vec![dw, d_y, d_x] } else { vec![d_y, d_x] };
        let data_coords: Vec<String> =
            if self.wavelengths_nm.is_empty() { data_coords.into_iter().filter(|c| c != "/wavelength").collect() } else { data_coords };
        root.arrays.push(multidim::Array::from_bytes(
            ArrayInfo {
                name: self.variable.clone(),
                path: format!("/{}", self.variable),
                data_type: DataType::F32,
                dimensions: data_dims,
                chunks: None,
                attributes: serde_json::json!({"_FillValue": "NaN"}),
                coordinates: data_coords,
            },
            val_bytes,
        )?);

        Ok(multidim::Dataset { driver: "Memory".into(), root })
    }

    /// Writes the selected cube as a NetCDF-4 file (`.nc`).
    pub fn write_netcdf(&self, path: &str) -> Result<()> {
        self.to_multidim()?.write(path)
    }

    /// Writes the selected cube as a Zarr v2 store (`.zarr`). Requires the `zarr` feature.
    pub fn write_zarr(&self, path: &str) -> Result<()> {
        #[cfg(feature = "zarr")]
        {
            self.to_multidim()?.write(path)
        }
        #[cfg(not(feature = "zarr"))]
        {
            let _ = path;
            Err(Error::disabled("zarr"))
        }
    }

    /// Serializes the selected cube as NetCDF-4 bytes in memory.
    pub fn to_netcdf_bytes(&self) -> Result<Vec<u8>> {
        self.to_multidim()?.to_netcdf_bytes()
    }

    fn pixel_latlon(&self, row: usize, col: usize) -> (f64, f64) {
        match &self.georef {
            Georeferencing::Grid { crs, geo_transform } => {
                let gt = *geo_transform;
                let x = gt[0] + (col as f64 + 0.5) * gt[1] + (row as f64 + 0.5) * gt[2];
                let y = gt[3] + (col as f64 + 0.5) * gt[4] + (row as f64 + 0.5) * gt[5];
                if !crs_present(crs) || crs.epsg == Some(4326) {
                    (y, x)
                } else {
                    let src = crate::drivers::common::spatial_ref(crs);
                    SpatialRef::from_epsg(4326)
                        .and_then(|dst| Transformer::new(&src, &dst))
                        .and_then(|t| t.transform(x, y))
                        .map(|(lo, la)| (la, lo))
                        .unwrap_or((f64::NAN, f64::NAN))
                }
            }
            Georeferencing::Swath { latitude, longitude, .. } => {
                let idx = row * self.cols + col;
                (latitude.get(idx).copied().unwrap_or(f64::NAN), longitude.get(idx).copied().unwrap_or(f64::NAN))
            }
            Georeferencing::None => (f64::NAN, f64::NAN),
        }
    }

    fn read_single_pixel(&self, row: usize, col: usize) -> Result<Vec<f32>> {
        match &self.source {
            CubeSource::Multidim {
                array,
                band_axis: _,
                row_axis,
                col_axis,
                scale,
                offset,
                fill_value,
                valid_raw_range,
                glt,
                window,
                ..
            } => {
                let (src_r, src_c) = if let Some(glt) = glt {
                    match glt.lookup(row, col) {
                        Some(rc) => rc,
                        None => return Ok(vec![f32::NAN; self.band_indices.len()]),
                    }
                } else if let Some((r0, c0, _, _)) = window {
                    (r0 + row, c0 + col)
                } else {
                    (row, col)
                };
                // Slice to 1x1 spatially, reading all bands at that pixel in one hyperslab read.
                let view = array.view().slice_axis(*row_axis, src_r, 1, 1)?.slice_axis(*col_axis, src_c, 1, 1)?;
                let buf = view.read()?;
                let raw = buffer_to_f64(&buf)?;
                let mut out = Vec::with_capacity(self.band_indices.len());
                for &b in &self.band_indices {
                    let v = raw.get(b).copied().unwrap_or(f64::NAN);
                    out.push(scale_and_mask(v, *scale, *offset, *fill_value, *valid_raw_range));
                }
                Ok(out)
            }
            CubeSource::Prisma { vnir, swir, vnir_min, vnir_max, swir_min, swir_max, fill_value, band_map, window } => {
                let (src_r, src_c) = window.map_or((row, col), |(r0, c0, _, _)| (r0 + row, c0 + col));
                // PRISMA cubes have shape (rows, bands, cols).
                let vnir_px = buffer_to_f64(&vnir.view().slice_axis(0, src_r, 1, 1)?.slice_axis(2, src_c, 1, 1)?.read()?)?;
                let swir_px = buffer_to_f64(&swir.view().slice_axis(0, src_r, 1, 1)?.slice_axis(2, src_c, 1, 1)?.read()?)?;
                let mut out = Vec::with_capacity(self.band_indices.len());
                for &b in &self.band_indices {
                    let &(is_swir, src_b) = &band_map[b];
                    let raw = if is_swir { swir_px[src_b] } else { vnir_px[src_b] };
                    let (lo, hi) = if is_swir { (*swir_min, *swir_max) } else { (*vnir_min, *vnir_max) };
                    let scaled = lo + (raw / 65535.0) * (hi - lo);
                    out.push(if (scaled - *fill_value).abs() < 1e-6 || !scaled.is_finite() { f32::NAN } else { scaled as f32 });
                }
                Ok(out)
            }
            CubeSource::Raster { backing, scale, offset, fill_value, window } => {
                let (src_r, src_c) = window.map_or((row, col), |(r0, c0, _, _)| (r0 + row, c0 + col));
                let bands_1based: Vec<usize> = self.band_indices.iter().map(|&b| b + 1).collect();
                let vals = read_raster_window_f64(backing, src_r, src_c, 1, 1, &bands_1based)?;
                Ok(vals.into_iter().map(|v| scale_and_mask(v, *scale, *offset, *fill_value, None)).collect())
            }
        }
    }

    fn read_source_bands(&self, src_bands: &[usize]) -> Result<Vec<f32>> {
        let nb = src_bands.len();
        let dst_plane = fallible::len(&[self.rows, self.cols], "a spectral cube plane")?;
        let dst_total = fallible::len(&[nb, dst_plane], "a spectral cube")?;

        match &self.source {
            CubeSource::Multidim {
                array, band_axis, row_axis, col_axis, scale, offset, fill_value, valid_raw_range, glt, window, ..
            } => {
                let shape = array.shape();
                let full_src_rows = shape[*row_axis];
                let full_src_cols = shape[*col_axis];
                let (r_off, c_off, r_len, c_len) = if let Some(glt) = glt {
                    match glt.source_bounds(full_src_rows, full_src_cols) {
                        Some((r0, r1, c0, c1)) => (r0, c0, r1 - r0, c1 - c0),
                        None => return Ok(fallible::filled(dst_total, f32::NAN, "an empty GLT cube")?),
                    }
                } else if let Some((r0, c0, rl, cl)) = *window {
                    (r0, c0, rl, cl)
                } else {
                    (0, 0, full_src_rows, full_src_cols)
                };

                let src_plane = fallible::len(&[r_len, c_len], "a spectral source plane")?;
                let mut raw_bands =
                    fallible::filled(fallible::len(&[nb, src_plane], "a spectral band buffer")?, f32::NAN, "a spectral cube")?;

                if let Some(band_axis) = *band_axis {
                    // Build permutation mapping (band_axis, row_axis, col_axis) -> (0, 1, 2).
                    let perm = [band_axis, *row_axis, *col_axis];
                    // Fast path: contiguous increasing bands slice in one read.
                    let contiguous = src_bands.windows(2).all(|w| w[1] == w[0] + 1);
                    if contiguous && !src_bands.is_empty() {
                        let view = array
                            .view()
                            .slice_axis(band_axis, src_bands[0], nb, 1)?
                            .slice_axis(*row_axis, r_off, r_len, 1)?
                            .slice_axis(*col_axis, c_off, c_len, 1)?
                            .transpose(&perm)?;
                        let vals = buffer_to_f64(&view.read()?)?;
                        for (dst, v) in raw_bands.iter_mut().zip(vals) {
                            *dst = scale_and_mask(v, *scale, *offset, *fill_value, *valid_raw_range);
                        }
                    } else {
                        for (out_b, &src_b) in src_bands.iter().enumerate() {
                            let view = array
                                .view()
                                .slice_axis(band_axis, src_b, 1, 1)?
                                .slice_axis(*row_axis, r_off, r_len, 1)?
                                .slice_axis(*col_axis, c_off, c_len, 1)?
                                .transpose(&perm)?;
                            let vals = buffer_to_f64(&view.read()?)?;
                            let dst_slice = &mut raw_bands[out_b * src_plane..(out_b + 1) * src_plane];
                            for (dst, v) in dst_slice.iter_mut().zip(vals) {
                                *dst = scale_and_mask(v, *scale, *offset, *fill_value, *valid_raw_range);
                            }
                        }
                    }
                } else if !src_bands.is_empty() {
                    // 2-D lazy variable (such as PACE BGC `chlor_a`): slice (row, col) directly.
                    if src_bands != [0] {
                        return Err(Error::InvalidArgument(format!(
                            "hyperspectral: 2-D variable '{}' only supports band [0], got {src_bands:?}",
                            self.variable
                        )));
                    }
                    let perm = [*row_axis, *col_axis];
                    let view =
                        array.view().slice_axis(*row_axis, r_off, r_len, 1)?.slice_axis(*col_axis, c_off, c_len, 1)?.transpose(&perm)?;
                    let vals = buffer_to_f64(&view.read()?)?;
                    for (dst, &v) in raw_bands[..src_plane].iter_mut().zip(&vals) {
                        *dst = scale_and_mask(v, *scale, *offset, *fill_value, *valid_raw_range);
                    }
                }

                if let Some(glt) = glt { glt.apply_f32(&raw_bands, nb, r_len, c_len, r_off, c_off, None) } else { Ok(raw_bands) }
            }
            CubeSource::Prisma { vnir, swir, vnir_min, vnir_max, swir_min, swir_max, fill_value, band_map, window } => {
                let shape = vnir.shape();
                let (r_off, c_off, r_len, c_len) = window.unwrap_or((0, 0, shape[0], shape[2]));
                let mut out = fallible::filled(dst_total, f32::NAN, "a PRISMA cube")?;
                for (out_b, &logical_b) in src_bands.iter().enumerate() {
                    let &(is_swir, src_b) = &band_map[logical_b];
                    let arr = if is_swir { swir } else { vnir };
                    let (lo, hi) = if is_swir { (*swir_min, *swir_max) } else { (*vnir_min, *vnir_max) };
                    let view = arr.view().slice_axis(0, r_off, r_len, 1)?.isel_axis(1, src_b)?.slice_axis(1, c_off, c_len, 1)?;
                    let raw = buffer_to_f64(&view.read()?)?;
                    let dst_slice = &mut out[out_b * dst_plane..(out_b + 1) * dst_plane];
                    for (dst, v) in dst_slice.iter_mut().zip(raw) {
                        let scaled = lo + (v / 65535.0) * (hi - lo);
                        *dst = if (scaled - *fill_value).abs() < 1e-6 || !scaled.is_finite() { f32::NAN } else { scaled as f32 };
                    }
                }
                Ok(out)
            }
            CubeSource::Raster { backing, scale, offset, fill_value, window } => {
                let (r_off, c_off, r_len, c_len) = window.unwrap_or((0, 0, self.rows, self.cols));
                let bands_1based: Vec<usize> = src_bands.iter().map(|&b| b + 1).collect();
                let raw = read_raster_window_f64(backing, r_off, c_off, r_len, c_len, &bands_1based)?;
                let mut out = fallible::filled(dst_total, f32::NAN, "a raster spectral cube")?;
                for (dst, v) in out.iter_mut().zip(raw) {
                    *dst = scale_and_mask(v, *scale, *offset, *fill_value, None);
                }
                Ok(out)
            }
        }
    }
}

fn scale_and_mask(raw: f64, scale: f64, offset: f64, fill_value: Option<f64>, valid_raw_range: Option<(f64, f64)>) -> f32 {
    if !raw.is_finite() {
        return f32::NAN;
    }
    if let Some(fv) = fill_value {
        if fv.is_nan() {
            if raw.is_nan() {
                return f32::NAN;
            }
        } else if (raw - fv).abs() <= 1e-6 * fv.abs().max(1.0) {
            return f32::NAN;
        }
    }
    if let Some((lo, hi)) = valid_raw_range
        && (raw < lo || raw > hi)
    {
        return f32::NAN;
    }
    let val = raw * scale + offset;
    if val.is_finite() { val as f32 } else { f32::NAN }
}

pub(crate) fn buffer_to_f64(buf: &multidim::Buffer) -> Result<Vec<f64>> {
    Ok(match buf.data()? {
        RasterData::U8(v) => v.into_iter().map(f64::from).collect(),
        RasterData::I8(v) => v.into_iter().map(f64::from).collect(),
        RasterData::U16(v) => v.into_iter().map(f64::from).collect(),
        RasterData::I16(v) => v.into_iter().map(f64::from).collect(),
        RasterData::U32(v) => v.into_iter().map(f64::from).collect(),
        RasterData::I32(v) => v.into_iter().map(f64::from).collect(),
        RasterData::U64(v) => v.into_iter().map(|x| x as f64).collect(),
        RasterData::I64(v) => v.into_iter().map(|x| x as f64).collect(),
        RasterData::F32(v) => v.into_iter().map(f64::from).collect(),
        RasterData::F64(v) => v,
    })
}

pub(crate) fn buffer_to_f32(buf: &multidim::Buffer) -> Result<Vec<f32>> {
    Ok(match buf.data()? {
        RasterData::U8(v) => v.into_iter().map(f32::from).collect(),
        RasterData::I8(v) => v.into_iter().map(f32::from).collect(),
        RasterData::U16(v) => v.into_iter().map(f32::from).collect(),
        RasterData::I16(v) => v.into_iter().map(f32::from).collect(),
        RasterData::U32(v) => v.into_iter().map(|x| x as f32).collect(),
        RasterData::I32(v) => v.into_iter().map(|x| x as f32).collect(),
        RasterData::U64(v) => v.into_iter().map(|x| x as f32).collect(),
        RasterData::I64(v) => v.into_iter().map(|x| x as f32).collect(),
        RasterData::F32(v) => v,
        RasterData::F64(v) => v.into_iter().map(|x| x as f32).collect(),
    })
}

pub(crate) fn buffer_to_i32(buf: &multidim::Buffer) -> Result<Vec<i32>> {
    Ok(match buf.data()? {
        RasterData::U8(v) => v.into_iter().map(i32::from).collect(),
        RasterData::I8(v) => v.into_iter().map(i32::from).collect(),
        RasterData::U16(v) => v.into_iter().map(i32::from).collect(),
        RasterData::I16(v) => v.into_iter().map(i32::from).collect(),
        RasterData::U32(v) => v.into_iter().map(|x| x as i32).collect(),
        RasterData::I32(v) => v,
        RasterData::U64(v) => v.into_iter().map(|x| x as i32).collect(),
        RasterData::I64(v) => v.into_iter().map(|x| x as i32).collect(),
        RasterData::F32(v) => v.into_iter().map(|x| if x.is_finite() { x as i32 } else { 0 }).collect(),
        RasterData::F64(v) => v.into_iter().map(|x| if x.is_finite() { x as i32 } else { 0 }).collect(),
    })
}

fn read_raster_window_f64(
    backing: &RasterBacking,
    r_off: usize,
    c_off: usize,
    r_len: usize,
    c_len: usize,
    bands_1based: &[usize],
) -> Result<Vec<f64>> {
    match backing {
        RasterBacking::Path(path) => {
            if let Ok(mut lazy) = LazyRaster::open(path) {
                let win = Window::new(c_off, r_off, c_len, r_len);
                let opts = WindowOptions { bands: bands_1based.to_vec(), overview: None };
                let r = lazy.read_window(win, &opts)?;
                return Ok(r.raster.data.to_f64_vec());
            }
            let ds = crate::open_raster(path)?;
            slice_raster_f64(&ds.raster, r_off, c_off, r_len, c_len, bands_1based)
        }
        RasterBacking::Dataset(ds) => slice_raster_f64(&ds.raster, r_off, c_off, r_len, c_len, bands_1based),
    }
}

fn slice_raster_f64(raster: &Raster, r_off: usize, c_off: usize, r_len: usize, c_len: usize, bands_1based: &[usize]) -> Result<Vec<f64>> {
    let full = raster.data.to_f64_vec();
    let src_plane = raster.rows * raster.cols;
    let dst_plane = r_len * c_len;
    let mut out = Vec::with_capacity(bands_1based.len() * dst_plane);
    for &b1 in bands_1based {
        let b = b1.checked_sub(1).ok_or_else(|| Error::InvalidArgument("hyperspectral: 1-based band index cannot be 0".into()))?;
        if b >= raster.bands {
            return Err(Error::InvalidArgument(format!("hyperspectral: band {b1} out of bounds for {} bands", raster.bands)));
        }
        for r in 0..r_len {
            let start = b * src_plane + (r_off + r) * raster.cols + c_off;
            out.extend_from_slice(&full[start..start + c_len]);
        }
    }
    Ok(out)
}

pub(crate) fn crs_present(crs: &CrsInfo) -> bool {
    crs.epsg.is_some() || crs.wkt.as_deref().is_some_and(|s| !s.is_empty()) || crs.proj4.as_deref().is_some_and(|s| !s.is_empty())
}

pub(crate) fn crs_label(crs: &CrsInfo) -> Option<String> {
    if let Some(code) = crs.epsg {
        Some(format!("EPSG:{code}"))
    } else if let Some(wkt) = crs.wkt.as_deref().filter(|s| !s.is_empty()) {
        Some(wkt.to_string())
    } else {
        crs.proj4.as_deref().filter(|s| !s.is_empty()).map(str::to_string)
    }
}
