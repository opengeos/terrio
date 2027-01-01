// SPDX-FileCopyrightText: Copyright (c) 1998, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2008-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.12.1:
//     port/cpl_vsisimple.cpp
//
// Written to match the behavior of:
//   GDAL v3.12.1:
//     frmts/gtiff/gtiffdataset_write.cpp
// No code is translated from these sources.

//! Opening, reading and writing datasets.

use crate::crs::SpatialRef;
use crate::formats::{RasterDriver, VectorDriver, extension};
use crate::ops::vector_schema::OgrType;
use crate::raster::Raster;
use crate::vector::Layer;
use crate::vfs;
use crate::{Error, Result};
use std::collections::BTreeMap;
use std::path::Path;

/// A raster dataset read into memory.
#[derive(Debug, Clone)]
pub struct RasterDataset {
    /// The pixels and georeferencing.
    pub raster: Raster,
    /// The driver that read it.
    pub driver: RasterDriver,
    /// Whether the file declares a nodata value (the raster always carries one).
    pub has_nodata: bool,
    /// Per-band nodata in band order, when the bands of a file declare different ones (GRIB, PAM);
    /// empty means the shared raster value applies. A nonempty vector overrides
    /// has_nodata/raster.nodata, including explicit None. Clear or update this vector when
    /// changing the shared nodata fields.
    pub band_nodata: Vec<Option<f64>>,
    /// Exact 64-bit integer nodata when the declared nodata is a 64-bit signed or unsigned integer
    /// (preserving values whose `f64` projection rounds). Used when `band_integer_nodata` and
    /// [`Self::band_nodata`] are empty, and only when `(v as f64) == nodata`.
    pub(crate) integer_nodata: Option<i128>,
    /// Per-band exact 64-bit integer nodata in band order, parallel to [`Self::band_nodata`].
    /// When non-empty, each entry applies only when its `f64` projection matches
    /// [`Self::band_nodata`].
    pub(crate) band_integer_nodata: Vec<Option<i128>>,
    /// Descriptive band properties (description, metadata, colour interpretation), in band order;
    /// empty entries use driver defaults.
    pub band_metadata: Vec<BandMetadata>,
    /// Ground control points in the raster CRS, retained instead of inventing an affine grid.
    pub gcps: Vec<Gcp>,
    /// The geotransform of a rotated or south-up raster, which the raster's origin and cell sizes
    /// cannot hold (they then hold the extent of its footprint); `None` for north-up rasters.
    /// Set it with [`RasterDataset::set_geo_transform`].
    pub affine: Option<[f64; 6]>,
    /// Whether the source explicitly reports an affine geotransform. `None` for an in-memory
    /// raster or a driver that does not report presence separately from its fallback pixel grid.
    /// GDAL-backed whole reads preserve this distinction; setting a transform marks it present.
    /// `Some(false)` writes GeoTIFF, COG, JPEG 2000, PNG, JPEG and WebP outputs without one.
    pub geotransform_present: Option<bool>,
    /// Whether the bands hold complex numbers, as GDAL's `CInt16`, `CInt32`, `CFloat32` and
    /// `CFloat64` bands: each complex band is two bands of `raster`, its real parts then its
    /// imaginary parts, of the parts' type (`Int16` for `CInt16`). Band `k` (from 0) of the
    /// dataset is bands `2k` and `2k + 1` of the raster.
    pub complex: bool,
    /// Geolocation arrays, as GDAL's `GEOLOCATION` metadata: for swaths and other rasters
    /// georeferenced by a longitude and a latitude per pixel rather than a geotransform.
    pub geolocation: Option<Geolocation>,
    /// Metadata domains other than the default one, as GDAL reports them (`IMAGE_STRUCTURE`), for
    /// drivers that report them (JPEG 2000): the band (from 0, `None` for the dataset), the domain
    /// and its items, in GDAL's order.
    pub metadata_domains: Vec<MetadataDomain>,
    /// The color table of the first band, `(red, green, blue, alpha)` entries from index 0, for
    /// drivers that read one (GeoTIFFs, Imagine `.img`, paletted PNGs, and PAM `.aux.xml`
    /// sidecars); empty otherwise. GeoTIFF and COG writes of the dataset carry it, as GDAL's
    /// `CreateCopy` does.
    pub color_table: Vec<[u8; 4]>,
}

/// A metadata domain other than the default one: the band (from 0, `None` for the dataset), the
/// domain and its items (see [`RasterDataset::metadata_domains`]).
pub type MetadataDomain = (Option<usize>, String, Vec<(String, String)>);

/// Whether samples of `data_type` can be stored packed narrower than the type and report `NBITS`
/// (GDAL 3.13.3): the unsigned Byte, UInt16 and UInt32 containers, the ones the GeoTIFF writer's
/// `NBITS` supports too, so reading and writing agree (a UInt64 container never reports NBITS).
pub(crate) fn nbits_capable(data_type: crate::raster::DataType) -> bool {
    matches!(data_type, crate::raster::DataType::U8 | crate::raster::DataType::U16 | crate::raster::DataType::U32)
}

/// Select and renumber per-band packing metadata without retaining unrelated source domains.
pub(crate) fn selected_nbits(domains: &[MetadataDomain], bands: &[usize]) -> Vec<MetadataDomain> {
    bands
        .iter()
        .enumerate()
        .flat_map(|(output, &input)| {
            domains.iter().filter(move |(band, domain, _)| *band == Some(input - 1) && domain == "IMAGE_STRUCTURE").filter_map(
                move |(_, domain, items)| {
                    let items: Vec<_> = items.iter().filter(|(key, _)| key == "NBITS").cloned().collect();
                    (!items.is_empty()).then(|| (Some(output), domain.clone(), items))
                },
            )
        })
        .collect()
}

/// Where the longitude and latitude of each pixel of a raster are, as GDAL describes geolocation
/// arrays (its `GEOLOCATION` metadata domain, RFC 4): two rasters (`x_dataset`, `y_dataset`),
/// sampled every `pixel_step` columns from `pixel_offset` and every `line_step` rows from
/// `line_offset`.
#[derive(Debug, Clone, PartialEq)]
pub struct Geolocation {
    /// The CRS of the arrays' coordinates, as WKT (WGS 84 for swaths).
    pub srs: String,
    /// The dataset of the x coordinates (longitudes), as GDAL names it (`HDF5:"f.h5"://...`).
    pub x_dataset: String,
    /// Its band, from 1.
    pub x_band: usize,
    /// The dataset of the y coordinates (latitudes).
    pub y_dataset: String,
    /// Its band, from 1.
    pub y_band: usize,
    /// The column of the raster that the arrays' first column is for.
    pub pixel_offset: f64,
    /// The number of raster columns per column of the arrays.
    pub pixel_step: f64,
    /// The row of the raster that the arrays' first row is for.
    pub line_offset: f64,
    /// The number of raster rows per row of the arrays.
    pub line_step: f64,
    /// Whether the coordinates are those of pixel centers (`GEOREFERENCING_CONVENTION`
    /// `PIXEL_CENTER`) rather than of their top left corners.
    pub pixel_center: bool,
}

impl Geolocation {
    /// The metadata items GDAL lists in its `GEOLOCATION` domain, in `gdalinfo`'s order.
    pub fn items(&self) -> Vec<(String, String)> {
        let n = |v: f64| if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") };
        let mut items = vec![
            ("SRS".to_string(), self.srs.clone()),
            ("X_DATASET".to_string(), self.x_dataset.clone()),
            ("X_BAND".to_string(), self.x_band.to_string()),
            ("Y_DATASET".to_string(), self.y_dataset.clone()),
            ("Y_BAND".to_string(), self.y_band.to_string()),
            ("PIXEL_OFFSET".to_string(), n(self.pixel_offset)),
            ("PIXEL_STEP".to_string(), n(self.pixel_step)),
            ("LINE_OFFSET".to_string(), n(self.line_offset)),
            ("LINE_STEP".to_string(), n(self.line_step)),
        ];
        if self.pixel_center {
            items.push(("GEOREFERENCING_CONVENTION".to_string(), "PIXEL_CENTER".to_string()));
        }
        items
    }

    /// Geolocation from GDAL's `GEOLOCATION` metadata items; `None` without the datasets.
    pub fn from_items(items: &[(String, String)]) -> Option<Self> {
        let get = |k: &str| items.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v.trim());
        let num = |k: &str, default: f64| get(k).and_then(|v| v.parse().ok()).unwrap_or(default);
        Some(Self {
            srs: get("SRS").unwrap_or_default().to_string(),
            x_dataset: get("X_DATASET")?.to_string(),
            x_band: num("X_BAND", 1.0) as usize,
            y_dataset: get("Y_DATASET")?.to_string(),
            y_band: num("Y_BAND", 1.0) as usize,
            pixel_offset: num("PIXEL_OFFSET", 0.0),
            pixel_step: num("PIXEL_STEP", 1.0),
            line_offset: num("LINE_OFFSET", 0.0),
            line_step: num("LINE_STEP", 1.0),
            pixel_center: get("GEOREFERENCING_CONVENTION").is_some_and(|v| v.eq_ignore_ascii_case("PIXEL_CENTER")),
        })
    }
}

/// Unified metadata carrier for a [`RasterDataset`]'s sidecar properties.
///
/// Centralizes driver, nodata (shared, per-band, and exact 64-bit integer), band metadata,
/// per-band color tables, dataset/non-default metadata domains, GCPs, georeferencing
/// (`affine`, `geotransform_present`, `geolocation`), complex-band layout, and optional
/// per-dataset validity masks so operations derive and apply output metadata explicitly
/// rather than rebuilding fields piecemeal.
#[derive(Debug, Clone)]
pub(crate) struct RasterProfile {
    /// Source raster driver.
    pub(crate) driver: RasterDriver,
    /// Whether the dataset declares a shared nodata value.
    pub(crate) has_nodata: bool,
    /// Shared nodata value carried on `Raster::nodata`.
    pub(crate) nodata: f64,
    /// Per-band nodata values in band order (empty when shared nodata applies).
    pub(crate) band_nodata: Vec<Option<f64>>,
    /// Dataset-wide exact 64-bit integer nodata (when shared nodata applies).
    pub(crate) integer_nodata: Option<i128>,
    /// Per-band exact 64-bit integer nodata values in band order.
    pub(crate) band_integer_nodata: Vec<Option<i128>>,
    /// Per-band descriptive metadata (description, metadata items, color interpretation, color table).
    pub(crate) band_metadata: Vec<BandMetadata>,
    /// Ground control points in the raster CRS.
    pub(crate) gcps: Vec<Gcp>,
    /// Non-north-up affine geotransform, when present.
    pub(crate) affine: Option<[f64; 6]>,
    /// Explicit presence/absence of a source geotransform.
    pub(crate) geotransform_present: Option<bool>,
    /// Whether the raster stores complex bands as real/imaginary pairs.
    pub(crate) complex: bool,
    /// Geolocation arrays metadata, when present.
    pub(crate) geolocation: Option<Geolocation>,
    /// Non-default metadata domains (such as per-band `IMAGE_STRUCTURE/NBITS`).
    pub(crate) metadata_domains: Vec<MetadataDomain>,
    /// Band 1 RGBA color table entries from index 0.
    pub(crate) color_table: Vec<[u8; 4]>,
    /// Dataset default-domain metadata items (`Raster::metadata`).
    pub(crate) dataset_metadata: Vec<(String, String)>,
    /// Optional per-dataset validity mask (`GMF_PER_DATASET`, 0 = invalid, 255 = valid).
    pub(crate) dataset_mask: Option<Vec<u8>>,
}

impl Default for RasterProfile {
    fn default() -> Self {
        Self {
            driver: RasterDriver::GTiff,
            has_nodata: false,
            nodata: -9999.0,
            band_nodata: Vec::new(),
            integer_nodata: None,
            band_integer_nodata: Vec::new(),
            band_metadata: Vec::new(),
            gcps: Vec::new(),
            affine: None,
            geotransform_present: None,
            complex: false,
            geolocation: None,
            metadata_domains: Vec::new(),
            color_table: Vec::new(),
            dataset_metadata: Vec::new(),
            dataset_mask: None,
        }
    }
}

impl RasterProfile {
    /// Preserves all sidecar metadata for a full-grid, same-type copy of a dataset.
    pub(crate) fn preserve_for_copy(&self) -> Self {
        self.clone()
    }

    /// Derives metadata for a 1-based band subset `bands` (such as `translate -b`).
    ///
    /// Renumbers per-band nodata, exact integer nodata, band metadata, color tables,
    /// band-scoped dataset metadata items, and per-band `IMAGE_STRUCTURE/NBITS` (dropping
    /// unrelated source domains), preserving the invariant that band 1's color table lives
    /// in [`Self::color_table`] and bands 2+ live in [`BandMetadata::color_table`], and
    /// clears `complex` because band selection can split real/imaginary pairs.
    pub(crate) fn derive_for_band_subset(&self, bands: &[usize]) -> Self {
        let band_nodata = if self.band_nodata.is_empty() {
            Vec::new()
        } else {
            bands.iter().map(|&b| b.checked_sub(1).and_then(|i| self.band_nodata.get(i).copied().flatten())).collect()
        };
        let (has_nodata, nodata) = if band_nodata.is_empty() {
            (self.has_nodata, self.nodata)
        } else {
            let first = band_nodata.first().copied().flatten();
            (first.is_some(), first.unwrap_or(self.nodata))
        };
        let band_integer_nodata = if self.band_integer_nodata.is_empty() {
            Vec::new()
        } else {
            bands.iter().map(|&b| b.checked_sub(1).and_then(|i| self.band_integer_nodata.get(i).copied().flatten())).collect()
        };
        let integer_nodata = if self.band_nodata.is_empty() { self.integer_nodata } else { band_integer_nodata.first().copied().flatten() };
        let mut band_metadata = if self.band_metadata.is_empty() {
            Vec::new()
        } else {
            bands.iter().map(|&b| b.checked_sub(1).and_then(|i| self.band_metadata.get(i).cloned()).unwrap_or_default()).collect()
        };
        let src_table = |src_band: usize| -> Vec<[u8; 4]> {
            if src_band == 1 {
                self.color_table.clone()
            } else {
                src_band.checked_sub(1).and_then(|i| self.band_metadata.get(i)).map(|m| m.color_table.clone()).unwrap_or_default()
            }
        };
        let mut color_table = Vec::new();
        for (out_idx, &src_band) in bands.iter().enumerate() {
            let table = src_table(src_band);
            if out_idx == 0 {
                color_table = table;
                if let Some(first) = band_metadata.first_mut() {
                    first.color_table.clear();
                }
            } else if !table.is_empty() {
                if band_metadata.len() <= out_idx {
                    band_metadata.resize_with(out_idx + 1, BandMetadata::default);
                }
                band_metadata[out_idx].color_table = table;
            } else if let Some(md) = band_metadata.get_mut(out_idx) {
                md.color_table.clear();
            }
        }
        let metadata_domains = selected_nbits(&self.metadata_domains, bands);
        let dataset_metadata = crate::ops::translate::select_band_items(&self.dataset_metadata, bands);
        Self {
            driver: self.driver,
            has_nodata,
            nodata,
            band_nodata,
            integer_nodata,
            band_integer_nodata,
            band_metadata,
            gcps: self.gcps.clone(),
            affine: self.affine,
            geotransform_present: self.geotransform_present,
            complex: false,
            geolocation: self.geolocation.clone(),
            metadata_domains,
            color_table,
            dataset_metadata,
            dataset_mask: self.dataset_mask.clone(),
        }
    }

    /// Derives metadata for a 1-based real/imaginary band subset of a complex dataset.
    ///
    /// Preserves `complex = true` only when `out_type` is a valid complex component type
    /// (`I16`, `I32`, `F32`, or `F64`) and `bands` consists exclusively of contiguous
    /// `(2k - 1, 2k)` real/imaginary pairs; maps each complex pair (or individual selected
    /// component when split) back to its source complex band's metadata, and retains only
    /// matching per-band `IMAGE_STRUCTURE/NBITS` entries.
    pub(crate) fn derive_for_complex_subset(&self, bands: &[usize], out_type: crate::raster::DataType) -> Self {
        let complex = stays_complex(bands, out_type);
        let band_metadata = if complex {
            bands.as_chunks::<2>().0.iter().map(|pair| self.band_metadata.get((pair[0] - 1) / 2).cloned().unwrap_or_default()).collect()
        } else {
            bands.iter().map(|&b| self.band_metadata.get((b - 1) / 2).cloned().unwrap_or_default()).collect()
        };
        let metadata_domains = selected_nbits(&self.metadata_domains, bands);
        Self {
            driver: self.driver,
            has_nodata: self.has_nodata,
            nodata: self.nodata,
            band_nodata: self.band_nodata.clone(),
            integer_nodata: self.integer_nodata,
            band_integer_nodata: self.band_integer_nodata.clone(),
            band_metadata,
            gcps: self.gcps.clone(),
            affine: self.affine,
            geotransform_present: self.geotransform_present,
            complex,
            geolocation: self.geolocation.clone(),
            metadata_domains,
            color_table: self.color_table.clone(),
            dataset_metadata: self.dataset_metadata.clone(),
            dataset_mask: self.dataset_mask.clone(),
        }
    }

    /// Derives metadata for a spatial crop or pixel-window resize: strips stale statistics,
    /// shifts and scales GCPs (or clears them when `!keep_gcps`), shifts geolocation offsets
    /// on pure crops (clearing them on rescaling), and drops the uncropped dataset mask.
    pub(crate) fn derive_for_crop(&self, x_off: f64, y_off: f64, x_scale: f64, y_scale: f64, keep_gcps: bool) -> Self {
        let mut out = self.clone();
        out.strip_statistics();
        out.gcps = if keep_gcps {
            self.gcps
                .iter()
                .cloned()
                .map(|mut g| {
                    g.pixel = (g.pixel - x_off) * x_scale;
                    g.line = (g.line - y_off) * y_scale;
                    g
                })
                .collect()
        } else {
            Vec::new()
        };
        if (x_scale - 1.0).abs() <= f64::EPSILON && (y_scale - 1.0).abs() <= f64::EPSILON {
            if let Some(geoloc) = &mut out.geolocation {
                geoloc.pixel_offset -= x_off;
                geoloc.line_offset -= y_off;
            }
        } else {
            out.geolocation = None;
        }
        out.dataset_mask = None;
        out
    }

    /// Derives metadata for a warped/reprojected output: clears source GCPs, geolocation arrays,
    /// source affine/geotransform flags, `NBITS` packing domains, exact integer nodata, and
    /// stale statistics; drops source `.prj` text when `reprojected` is true; retains color
    /// tables only when `keep_color_table` is true and `out_type` is `U8` or `U16`.
    pub(crate) fn derive_for_warp(&self, out_type: crate::raster::DataType, reprojected: bool, keep_color_table: bool) -> Self {
        use crate::raster::DataType::{F32, F64, I16, I32, U8, U16};
        let mut out = self.clone();
        out.strip_statistics();
        out.gcps.clear();
        out.geolocation = None;
        out.affine = None;
        out.geotransform_present = None;
        out.metadata_domains.clear();
        out.integer_nodata = None;
        out.band_integer_nodata.clear();
        out.dataset_mask = None;
        if reprojected {
            out.dataset_metadata.retain(|(k, _)| !k.ends_with("_prj_text"));
        }
        if !keep_color_table || !matches!(out_type, U8 | U16) {
            out.clear_color_tables();
        }
        if out.complex && !matches!(out_type, I16 | I32 | F32 | F64) {
            out.complex = false;
        }
        out
    }

    /// Derives metadata for a pixel data-type cast from `src_type` to `out_type`.
    ///
    /// When the type changes, strips stale statistics, clears color tables (converting
    /// `Palette` to `Gray`), clears `NBITS` packing domains and exact 64-bit integer nodata,
    /// and clears `complex` if `out_type` cannot hold complex components.
    pub(crate) fn derive_for_type_cast(&self, src_type: crate::raster::DataType, out_type: crate::raster::DataType) -> Self {
        use crate::raster::DataType::{F32, F64, I16, I32};
        let mut out = self.clone();
        if out_type != src_type {
            out.strip_statistics();
            out.clear_color_tables();
            out.metadata_domains.clear();
            out.integer_nodata = None;
            out.band_integer_nodata.clear();
            if out.complex && !matches!(out_type, I16 | I32 | F32 | F64) {
                out.complex = false;
            }
        }
        out
    }

    /// Strips stale `STATISTICS_*` items from both dataset and per-band metadata.
    pub(crate) fn strip_statistics(&mut self) {
        self.dataset_metadata.retain(|(k, _)| !k.starts_with("STATISTICS_"));
        strip_band_statistics(&mut self.band_metadata);
    }

    /// Strips stale `STATISTICS_*` items from per-band metadata.
    pub(crate) fn strip_band_statistics(&mut self) {
        strip_band_statistics(&mut self.band_metadata);
    }

    /// Clears band color tables and converts `Palette` band color interpretations to `Gray`.
    pub(crate) fn clear_color_tables(&mut self) {
        self.color_table.clear();
        for band in &mut self.band_metadata {
            band.color_table.clear();
            if band.color_interp.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("Palette")) {
                band.color_interp = Some("Gray".into());
            }
        }
    }

    /// Replaces per-band nodata and keeps `has_nodata` and `nodata` synchronized.
    pub(crate) fn set_band_nodata(&mut self, band_nodata: Vec<Option<f64>>, fallback: f64) {
        let first = band_nodata.first().copied().flatten();
        self.has_nodata = first.is_some();
        self.nodata = first.unwrap_or(fallback);
        self.band_nodata = band_nodata;
    }

    /// Clears all nodata declarations on the profile.
    pub(crate) fn clear_nodata(&mut self) {
        self.has_nodata = false;
        self.band_nodata.clear();
        self.integer_nodata = None;
        self.band_integer_nodata.clear();
    }

    /// Applies derived band/domain/GCP/nodata/color-table metadata onto an output
    /// [`RasterDataset`] whose grid (`affine`, `geotransform_present`) was already set by the
    /// operation.
    pub(crate) fn apply_to(self, ds: &mut RasterDataset) {
        ds.driver = self.driver;
        ds.complex = self.complex;
        ds.band_metadata = self.band_metadata;
        ds.color_table = self.color_table;
        ds.metadata_domains = self.metadata_domains;
        ds.gcps = self.gcps;
        ds.has_nodata = self.has_nodata;
        ds.raster.nodata = self.nodata;
        ds.band_nodata = self.band_nodata;
        ds.integer_nodata = self.integer_nodata;
        ds.band_integer_nodata = self.band_integer_nodata;
    }

    /// Applies all profile fields—including georeferencing (`affine`, `geotransform_present`,
    /// `geolocation`) and dataset default-domain metadata—onto a same-grid output
    /// [`RasterDataset`].
    pub(crate) fn apply_same_grid_to(self, ds: &mut RasterDataset) {
        let affine = self.affine;
        let geotransform_present = self.geotransform_present;
        let geolocation = self.geolocation.clone();
        let dataset_metadata = self.dataset_metadata.clone();
        self.apply_to(ds);
        ds.affine = affine;
        ds.geotransform_present = geotransform_present;
        ds.geolocation = geolocation;
        ds.raster.metadata = dataset_metadata;
    }
}

/// Whether the 1-based real/imaginary `bands` of a complex dataset are whole complex bands, and
/// `out_type` can hold them.
pub(crate) fn stays_complex(bands: &[usize], out_type: crate::raster::DataType) -> bool {
    use crate::raster::DataType::{F32, F64, I16, I32};
    matches!(out_type, I16 | I32 | F32 | F64)
        && bands.len().is_multiple_of(2)
        && bands.as_chunks::<2>().0.iter().all(|pair| pair[0] % 2 == 1 && pair[1] == pair[0] + 1)
}

fn strip_band_statistics(bands: &mut [BandMetadata]) {
    for b in bands {
        b.items.retain(|(k, _)| !k.starts_with("STATISTICS_"));
    }
}

impl RasterDataset {
    /// Extracts this dataset's sidecar metadata into a [`RasterProfile`].
    pub(crate) fn profile(&self) -> RasterProfile {
        RasterProfile {
            driver: self.driver,
            has_nodata: self.has_nodata,
            nodata: self.raster.nodata,
            band_nodata: self.band_nodata.clone(),
            integer_nodata: self.integer_nodata,
            band_integer_nodata: self.band_integer_nodata.clone(),
            band_metadata: self.band_metadata.clone(),
            gcps: self.gcps.clone(),
            affine: self.affine,
            geotransform_present: self.geotransform_present,
            complex: self.complex,
            geolocation: self.geolocation.clone(),
            metadata_domains: self.metadata_domains.clone(),
            color_table: self.color_table.clone(),
            dataset_metadata: self.raster.metadata.clone(),
            dataset_mask: None,
        }
    }

    /// A band's declared stored width, from IMAGE_STRUCTURE (band from zero; GDAL 3.13.3).
    pub(crate) fn band_sample_bits(&self, band: usize) -> Option<u16> {
        self.metadata_domains
            .iter()
            .filter(|(index, domain, _)| *index == Some(band) && domain == "IMAGE_STRUCTURE")
            .find_map(|(_, _, items)| items.iter().find(|(key, _)| key == "NBITS").and_then(|(_, value)| value.parse().ok()))
    }

    /// Retain packed unsigned widths in IMAGE_STRUCTURE, as GDAL 3.13.3 reports NBITS.
    /// Zero clears inherited NBITS when the stored width is unknown.
    pub(crate) fn set_sample_bits(&mut self, bits: u16) {
        // A selected overview or an AUTO read can replace the base image's stored width.
        for (band, domain, items) in &mut self.metadata_domains {
            if band.is_some() && domain == "IMAGE_STRUCTURE" {
                items.retain(|(key, _)| key != "NBITS");
            }
        }
        self.metadata_domains.retain(|(band, domain, items)| !(band.is_some() && domain == "IMAGE_STRUCTURE" && items.is_empty()));
        if nbits_capable(self.raster.data_type) && bits > 0 && usize::from(bits) < self.raster.data_type.size_bytes() * 8 {
            for band in 0..self.raster.bands {
                let item = ("NBITS".into(), bits.to_string());
                if let Some((_, _, items)) =
                    self.metadata_domains.iter_mut().find(|(index, domain, _)| *index == Some(band) && domain == "IMAGE_STRUCTURE")
                {
                    items.push(item);
                } else {
                    self.metadata_domains.push((Some(band), "IMAGE_STRUCTURE".into(), vec![item]));
                }
            }
        }
    }

    /// Wraps a raster created in memory.
    pub fn new(raster: Raster, has_nodata: bool) -> Self {
        Self::with_driver(raster, RasterDriver::GTiff, has_nodata)
    }

    /// The raster with this geotransform (see [`RasterDataset::set_geo_transform`]): its pixels.
    fn with_geo_transform(mut self, gt: [f64; 6]) -> Raster {
        self.set_geo_transform(gt);
        self.raster
    }

    /// Sets the geotransform: a north-up one goes to the raster's origin and cell sizes; a rotated
    /// or south-up one is kept in [`RasterDataset::affine`], the raster's origin and cell sizes
    /// then describing the bounding box of its footprint. Clears any inherited GCPs.
    pub fn set_geo_transform(&mut self, gt: [f64; 6]) {
        self.geotransform_present = Some(true);
        self.gcps.clear();
        let r = &mut self.raster;
        if is_north_up(&gt) {
            r.x_min = gt[0];
            r.cell_size_x = gt[1];
            r.cell_size_y = -gt[5];
            r.y_min = gt[3] + gt[5] * r.rows as f64;
            self.affine = None;
            return;
        }
        let (w, h) = (r.cols as f64, r.rows as f64);
        let e = crate::raster::Extent::from_geo_transform(&gt, r.cols, r.rows);
        let (min_x, min_y, max_x, max_y) = (e.x_min, e.y_min, e.x_max, e.y_max);
        r.x_min = min_x;
        r.y_min = min_y;
        r.cell_size_x = if r.cols > 0 { (max_x - min_x) / w } else { gt[1].hypot(gt[4]) };
        r.cell_size_y = if r.rows > 0 { (max_y - min_y) / h } else { gt[2].hypot(gt[5]) };
        self.affine = Some(gt);
    }

    /// This raster, on the pixel grid of `source`: without a geotransform when `source` reports
    /// none ([`geotransform_present`](Self::geotransform_present) `Some(false)`), so that the
    /// fallback unit-pixel grid of an unreferenced raster is not written as if it were one.
    pub(crate) fn unreferenced_as(mut self, source: &Self) -> Self {
        if source.geotransform_present == Some(false) {
            self.geotransform_present = Some(false);
        }
        self
    }

    /// Wraps a raster read by a driver: real-valued bands, without geolocation arrays.
    pub fn with_driver(raster: Raster, driver: RasterDriver, has_nodata: bool) -> Self {
        Self {
            raster,
            driver,
            has_nodata,
            band_nodata: Vec::new(),
            integer_nodata: None,
            band_integer_nodata: Vec::new(),
            band_metadata: Vec::new(),
            gcps: Vec::new(),
            affine: None,
            geotransform_present: None,
            complex: false,
            geolocation: None,
            metadata_domains: Vec::new(),
            color_table: Vec::new(),
        }
    }

    /// The number of bands as GDAL counts them: complex bands count once.
    pub fn band_count(&self) -> usize {
        if self.complex { self.raster.bands / 2 } else { self.raster.bands }
    }

    /// GDAL's name of the bands' data type: `Int16`, `Float32`... and `CInt16`, `CFloat32`...
    /// for complex bands.
    pub fn data_type_name(&self) -> String {
        let name = crate::info::gdal_type_name(self.raster.data_type);
        if self.complex { format!("C{name}") } else { name.to_string() }
    }

    /// The CRS.
    pub fn crs(&self) -> SpatialRef {
        SpatialRef::from_raster_crs(&self.raster.crs)
    }

    /// The GDAL-style geotransform: `[x_origin, pixel_width, row_rotation, y_origin,
    /// column_rotation, pixel_height]`, `[x_origin, pixel_width, 0, y_origin, 0, -pixel_height]` for
    /// north-up rasters.
    pub fn geo_transform(&self) -> [f64; 6] {
        self.affine.unwrap_or_else(|| geo_transform(&self.raster))
    }

    /// Marks `options` for writing this raster to `path` without a geotransform when its source
    /// reported none ([`geotransform_present`](Self::geotransform_present) `Some(false)`), as
    /// [`crate::LazyRaster::keep_unreferenced`] does for a raster read by window.
    pub fn keep_unreferenced(&self, options: &mut RasterWriteOptions, path: &str) {
        crate::drivers::common::keep_unreferenced(options, path, self.geotransform_present != Some(false));
    }

    /// The nodata value of a band, numbered from one.
    pub fn band_nodata(&self, band: usize) -> Option<f64> {
        if band == 0 || band > self.raster.bands {
            return None;
        }
        self.band_nodata.get(band - 1).copied().unwrap_or_else(|| self.nodata())
    }

    /// Effective per-band nodata for each band when `band_nodata` is non-empty, resolving omitted
    /// trailing entries via [`Self::band_nodata`].
    pub(crate) fn resolved_band_nodata(&self) -> Vec<Option<f64>> {
        if self.band_nodata.is_empty() { Vec::new() } else { (1..=self.raster.bands).map(|b| self.band_nodata(b)).collect() }
    }

    /// The color interpretation of a one-based band, as GDAL names it.
    pub fn band_color_interp(&self, band: usize) -> &str {
        if band == 0 || band > self.band_count() {
            return "Undefined";
        }
        self.band_metadata.get(band - 1).and_then(|b| b.color_interp.as_deref()).unwrap_or({
            if self.raster.bands == 1 && matches!(self.driver, RasterDriver::GTiff | RasterDriver::Cog) { "Gray" } else { "Undefined" }
        })
    }

    /// The color table of a one-based band, `(red, green, blue, alpha)` entries from index 0, as
    /// GDAL's `GetColorTable` reports it; empty when the band has none.
    ///
    /// Band 1's single source of truth is [`RasterDataset::color_table`]; bands 2+ store their
    /// tables in [`BandMetadata::color_table`].
    pub fn band_color_table(&self, band: usize) -> &[[u8; 4]] {
        if band == 0 || band > self.band_count() {
            return &[];
        }
        if band == 1 {
            return &self.color_table;
        }
        self.band_metadata.get(band - 1).map_or(&[], |b| b.color_table.as_slice())
    }

    /// Category names of a one-based band, indexed from 0, as GDAL's `GetCategoryNames` reports
    /// them; empty when the band has none.
    pub fn band_categories(&self, band: usize) -> &[String] {
        if band == 0 || band > self.band_count() {
            return &[];
        }
        self.band_metadata.get(band - 1).map_or(&[], |b| b.categories.as_slice())
    }

    /// The raster attribute table of a one-based band, as GDAL's `GetDefaultRAT` reports it.
    pub fn band_rat(&self, band: usize) -> Option<&crate::RasterAttributeTable> {
        if band == 0 || band > self.band_count() {
            return None;
        }
        self.band_metadata.get(band - 1)?.rat.as_ref()
    }

    /// The first band's nodata value. Explicit band_nodata takes precedence
    /// over has_nodata and raster.nodata.
    pub fn nodata(&self) -> Option<f64> {
        self.band_nodata.first().copied().unwrap_or_else(|| self.has_nodata.then_some(self.raster.nodata))
    }

    /// Exact 64-bit integer nodata for 1-based `band`, if the band's declared nodata is backed
    /// by an exact `i64`/`u64` value matching its `f64` projection.
    pub fn band_integer_nodata(&self, band: usize) -> Option<i128> {
        if band == 0
            || band > self.raster.bands
            || !matches!(self.raster.data_type, crate::raster::DataType::I64 | crate::raster::DataType::U64)
        {
            return None;
        }
        let native = if !self.band_integer_nodata.is_empty() {
            self.band_integer_nodata.get(band - 1).copied().flatten()
        } else if self.band_nodata.is_empty() {
            self.integer_nodata
        } else {
            None
        };
        exact_nodata_for_type(native, self.band_nodata(band), self.raster.data_type)
    }

    /// Exact 64-bit integer nodata for the first band, matching [`Self::nodata`].
    pub fn integer_nodata(&self) -> Option<i128> {
        if self.raster.bands == 0 {
            exact_nodata_for_type(self.integer_nodata, self.nodata(), self.raster.data_type)
        } else {
            self.band_integer_nodata(1)
        }
    }

    /// Sets a dataset-wide exact 64-bit integer nodata value, updating `has_nodata` and
    /// `raster.nodata` and clearing any per-band overrides.
    pub fn set_integer_nodata(&mut self, value: Option<i128>) {
        self.integer_nodata = value;
        self.band_integer_nodata.clear();
        self.band_nodata.clear();
        match value {
            Some(v) => {
                self.has_nodata = true;
                self.raster.nodata = v as f64;
            }
            None => {
                self.has_nodata = false;
            }
        }
    }
}

/// The exact Int64/UInt64 nodata `native` when it is the value the float `nodata` was rounded
/// from, else `None`.
pub(crate) fn exact_nodata(native: Option<i128>, nodata: Option<f64>) -> Option<i128> {
    native.filter(|&v| nodata == Some(v as f64))
}

/// [`exact_nodata`] additionally constrained to values representable in `dt` (`I64` or `U64`).
pub(crate) fn exact_nodata_for_type(native: Option<i128>, nodata: Option<f64>, dt: crate::raster::DataType) -> Option<i128> {
    exact_nodata(native, nodata).filter(|&v| match dt {
        crate::raster::DataType::I64 => i64::try_from(v).is_ok(),
        crate::raster::DataType::U64 => u64::try_from(v).is_ok(),
        _ => false,
    })
}

/// Whether a geotransform is north-up: no rotation, a positive pixel width and a negative pixel
/// height.
pub fn is_north_up(gt: &[f64; 6]) -> bool {
    gt[2] == 0.0 && gt[4] == 0.0 && gt[1] > 0.0 && gt[5] < 0.0
}

/// The GDAL-style geotransform of a raster (north-up: see [`RasterDataset::geo_transform`] for
/// rotated ones).
pub fn geo_transform(r: &Raster) -> [f64; 6] {
    [r.x_min, r.cell_size_x, 0.0, r.y_max(), 0.0, -r.cell_size_y]
}

/// A vector dataset read into memory: one or more layers.
#[derive(Debug, Clone)]
pub struct VectorDataset {
    /// The layers.
    pub layers: Vec<Layer>,
    /// The driver that read it.
    pub driver: VectorDriver,
    /// The shared styles a KML or KMZ document defines, as GDAL's `GetStyleTable` gives them: each
    /// id with its OGR style string. Features using one have `@id` in their `OGR_STYLE` field.
    /// Empty for other formats. Hand it to [`VectorWriteOptions::style_table`] to write it back.
    pub style_table: Vec<(String, String)>,
    /// The OGR types of the fields that hold lists, by layer name, then field name: GeoJSON and
    /// GeoJSONSeq properties that GDAL's GeoJSON reader types `IntegerList`, `Integer64List`,
    /// `RealList`, `StringList` or `IntegerList` of the `Boolean` subtype, and GML properties
    /// that GDAL's GML reader types so (declared with `maxOccurs` other than 1 in the `.xsd`, or
    /// repeated in a feature without one), OGC API Features properties holding arrays of scalars
    /// (typed as GeoJSON's), GeoParquet and Parquet list columns of booleans, integers, reals,
    /// decimals and strings (typed as GDAL's Parquet driver types them), and the list fields of
    /// datasets read through the GDAL fallback, with GDAL's subtype. Their values are JSON arrays
    /// of that type ([`crate::vector::FieldType::Json`] text, null for a null list): 32-bit or
    /// 64-bit integers, booleans, reals or strings, converted as GDAL converts them (a GeoJSON
    /// scalar to a list of one, a null element to 0; GML text as C's `atoi`, `atoll` and
    /// `CPLAtof` read it; a real that is not finite to null). Other fields of JSON text, and the
    /// lists of other formats, are not listed. Read a field's type with [`Self::ogr_type`].
    pub list_types: BTreeMap<String, BTreeMap<String, OgrType>>,
}

impl VectorDataset {
    /// A dataset of layers, without a style table or list fields.
    pub fn new(layers: Vec<Layer>, driver: VectorDriver) -> Self {
        Self { layers, driver, style_table: Vec::new(), list_types: BTreeMap::new() }
    }

    /// The OGR type of field `i` of `layer`, a layer of this dataset or one made from it that keeps
    /// its name and fields (filtered or reprojected): the list type [`Self::list_types`] records
    /// for a field of JSON text, otherwise [`crate::ops::vector_schema::ogr_type`]'s.
    pub fn ogr_type(&self, layer: &Layer, i: usize) -> OgrType {
        typed_field(self.list_types.get(&layer.name), layer, i)
    }

    /// Records the list fields of the layers an open read (see
    /// [`crate::drivers::vector::geojson::with_list_types`]): by name, or the one layer read
    /// when the dataset renamed it. A field of layers sharing a name keeps a type only when they
    /// agree on it.
    pub(crate) fn with_list_types(mut self, lists: crate::drivers::vector::geojson::ListTypes) -> Self {
        let single = (self.layers.len() == 1 && lists.len() == 1).then(|| self.layers[0].name.clone());
        let mut conflicts = Vec::new();
        for (name, fields) in lists {
            let name = match single.clone() {
                Some(only) => only,
                None if self.layers.iter().any(|l| l.name == name) => name,
                None => continue,
            };
            let entry = self.list_types.entry(name.clone()).or_default();
            for (field, t) in fields {
                match entry.get(&field) {
                    Some(old) if *old != t => conflicts.push((name.clone(), field)),
                    _ => {
                        entry.insert(field, t);
                    }
                }
            }
        }
        for (name, field) in conflicts {
            if let Some(fields) = self.list_types.get_mut(&name) {
                fields.remove(&field);
            }
        }
        self.list_types.retain(|_, fields| !fields.is_empty());
        self
    }

    /// Replaces each `@id` in the layers' `OGR_STYLE` fields with its definition in the style
    /// table, for output that has no style table of its own to refer to. References the table does
    /// not define stay as they are.
    pub fn resolve_styles(&mut self) {
        crate::drivers::vector::kml_style::resolve_references(&mut self.layers, &self.style_table);
    }

    /// The layers with their style references resolved: see [`Self::resolve_styles`].
    pub fn into_resolved_layers(mut self) -> Vec<Layer> {
        self.resolve_styles();
        self.layers
    }
}

/// A dataset of either kind.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Dataset {
    /// A raster.
    Raster(RasterDataset),
    /// A vector dataset.
    Vector(VectorDataset),
}

/// Options for opening vector datasets.
#[derive(Debug, Clone, Default)]
pub struct VectorOpenOptions {
    /// Only these layers (by name). Empty means all. A single layer also answers to the
    /// source file's stem; this alias does not rename it. Every requested name must match.
    pub layers: Vec<String>,
    /// How to read CSV files.
    pub csv: crate::drivers::vector::csv::CsvOptions,
    /// How to read shapefiles: how the rings of a polygon record make polygons.
    pub shapefile: crate::drivers::vector::shapefile::ShapefileOptions,
    /// A rectangle `(min_x, min_y, max_x, max_y)` in the layer's CRS: keeps only features whose
    /// geometry envelope intersects it, boundary included, dropping features without a geometry
    /// (`OGRLayer::SetSpatialFilterRect` of GDAL 3.13.3). Drivers with spatial indexes
    /// (GeoParquet's bounding-box covering column and row group statistics, GeoPackage's R-tree,
    /// FlatGeobuf's R-tree, Shapefile's `.qix` quadtree and record bounding boxes) also skip
    /// non-matching records before reading. A CSV or XLSX layer without coordinates, or a
    /// GeoPackage table without a geometry column, has no geometry field and keeps every feature, as GDAL refuses the filter there; an attribute-only
    /// GeoParquet, FlatGeobuf or Shapefile layer comes back empty, where GDAL keeps its rows. The remote
    /// GeoParquet, FlatGeobuf and Shapefile reads, KML/KMZ, remote GML, MVT and tile archives rely
    /// on their own filtering, if any. Callers that need exact geometry intersection rather than envelope
    /// intersection still filter the returned features.
    pub spatial_filter: Option<(f64, f64, f64, f64)>,
    /// How to read tile archives (PMTiles, MBTiles, MVT): the zoom level, clipping.
    pub tiles: crate::tiles::TileOpenOptions,
    /// Live features to skip at the start of each layer, in file order. Deleted Shapefile
    /// slots are excluded while FIDs still identify physical slots. On files without deleted
    /// rows this matches pyogrio's `skip_features` and GDAL's `SetNextByIndex`; their Shapefile
    /// fast-seek paths can count physical slots when records are deleted instead.
    /// The Shapefile driver reads deletion flags without skipped geometry/attributes;
    /// GeoPackage walks only the requested records (after spatial matching, when filtered).
    /// Other local drivers read every feature and keep the range.
    pub skip_features: usize,
    /// At most this many live features per layer after the skipped ones; `None` reads to the end.
    /// Unlike pyogrio, `Some(0)` returns no features rather than treating zero as unlimited.
    pub max_features: Option<usize>,
    /// Whether to read a feature-service query's following pages (`FEATURE_SERVER_PAGING`, as in
    /// GDAL's ESRIJSON driver). By default, unless its URL gives a `resultOffset`.
    pub feature_server_paging: Option<bool>,
    /// Native WFS paging and retained-data budgets.
    pub wfs: crate::drivers::vector::wfs::WfsOpenOptions,
    /// Native and portable OGC API Features options.
    pub oapif: crate::drivers::vector::oapif::OapifOpenOptions,
    /// How to read HEC-RAS geometry and plan HDF files: meshes and the stored values to join.
    pub hecras: crate::drivers::vector::hecras_options::HecRasOpenOptions,
    /// How to read XLSX workbooks: header rows, field types and geometry columns.
    pub xlsx: crate::drivers::vector::xlsx_options::XlsxOptions,
    /// How to read GML documents: axis order, field types and the application schema.
    pub gml: crate::drivers::vector::gml::GmlOpenOptions,
}

impl VectorOpenOptions {
    /// Sets a driver open option by its GDAL name (`KEY`, `VALUE`): the CSV options (see
    /// [`CsvOptions::set`](crate::CsvOptions::set)), the shapefile options
    /// ([`ShapefileOptions::set`](crate::ShapefileOptions::set)), the tile archive options
    /// ([`TileOpenOptions::set`](crate::tiles::TileOpenOptions::set)) and the HECRAS options
    /// ([`HecRasOpenOptions::set`](crate::HecRasOpenOptions::set)), the XLSX options
    /// ([`XlsxOptions::set`](crate::XlsxOptions::set)) and the GML options
    /// ([`GmlOpenOptions::set`](crate::GmlOpenOptions::set)). Returns `false` for a name none of
    /// them knows.
    ///
    /// ```
    /// let mut options = terrio::VectorOpenOptions::default();
    /// assert!(options.set("CELL_SUMMARIES", "Maximum Water Surface")?);
    /// assert!(!options.set("NO_SUCH_OPTION", "1")?);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        if key.eq_ignore_ascii_case("OAPIF_MAX_FEATURES") || key.eq_ignore_ascii_case("OAPIF_SKIP_FEATURES") {
            let number = value.parse::<usize>().map_err(|_| Error::InvalidArgument(format!("{key} must be a nonnegative integer")))?;
            self.oapif.configured = true;
            if key.eq_ignore_ascii_case("OAPIF_MAX_FEATURES") {
                self.max_features = Some(number);
            } else {
                self.skip_features = number;
            }
            return Ok(true);
        }
        if key.eq_ignore_ascii_case("FEATURE_SERVER_PAGING") {
            self.feature_server_paging = Some(crate::tiles::parse_bool(value)?);
            return Ok(true);
        }
        // The XLSX options share the names of CSV's geometry options, and each format keeps its own.
        let known = self.csv.set(key, value)?
            || self.shapefile.set(key, value)?
            || self.tiles.set(key, value)?
            || self.hecras.set(key, value)?
            || self.wfs.set(key, value)?
            || self.oapif.set(key, value)?
            || self.gml.set(key, value)?;
        Ok(self.xlsx.set(key, value)? || known)
    }

    /// Sets driver open options, `(key, value)` pairs, with [`set`](Self::set).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an unrecognized option name, a duplicate option name
    /// (case-insensitive), or an invalid value. Leaves `self` unchanged on error.
    pub fn set_open_options<K: AsRef<str>, V: AsRef<str>>(&mut self, options: impl IntoIterator<Item = (K, V)>) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        let mut set = self.clone();
        for (key, value) in options {
            let key = key.as_ref();
            if !names.insert(key.trim().to_ascii_uppercase()) {
                return Err(Error::InvalidArgument(format!("duplicate open option '{key}' (names are case-insensitive)")));
            }
            if !set.set(key, value.as_ref())? {
                return Err(Error::InvalidArgument(format!("unknown open option '{key}'")));
            }
        }
        *self = set;
        Ok(())
    }

    /// Emits GDAL-style warnings for driver-specific open options that do not apply to `driver`.
    pub(crate) fn warn_unsupported_for_driver(&self, driver: VectorDriver) {
        self.warn_unsupported(driver.name(), Some(driver), false);
    }

    /// Emits GDAL-style warnings for vector-only open options passed to a raster tile archive.
    pub(crate) fn warn_unsupported_for_raster_tile(&self, driver_name: &str) {
        self.warn_unsupported(driver_name, None, true);
    }

    fn warn_unsupported(&self, driver_name: &str, driver: Option<VectorDriver>, raster_tile: bool) {
        let warn = |group: &str| {
            crate::warnings::warn(format!("driver {driver_name} ignores unsupported {group} open option"));
        };
        let is_csv = driver == Some(VectorDriver::CSV);
        let is_xlsx = driver == Some(VectorDriver::XLSX);
        let is_tile = raster_tile || matches!(driver, Some(VectorDriver::MBTiles | VectorDriver::PMTiles | VectorDriver::MVT));
        // CSV and XLSX share geometry-column open option names when populated via `set()`.
        if is_csv {
            if self.xlsx.has_xlsx_only_open_options() {
                warn("XLSX");
            }
        } else if is_xlsx {
            if self.csv.separator.is_some() || !self.csv.autodetect_type {
                warn("CSV");
            }
        } else {
            if self.csv.has_open_options() {
                warn("CSV");
            } else if self.xlsx.has_open_options() {
                warn("XLSX");
            }
        }
        if self.shapefile != Default::default() && driver != Some(VectorDriver::Shapefile) {
            warn("Shapefile");
        }
        if self.tiles != Default::default() && !is_tile {
            warn("tile archive");
        }
        if self.hecras != Default::default() && driver != Some(VectorDriver::HECRAS) {
            warn("HECRAS");
        }
        if self.wfs != Default::default() && driver != Some(VectorDriver::WFS) {
            warn("WFS");
        }
        if (self.oapif.configured || self.oapif != Default::default()) && driver != Some(VectorDriver::OAPIF) {
            warn("OAPIF");
        }
        if self.gml != Default::default() && driver != Some(VectorDriver::GML) {
            warn("GML");
        }
        if self.feature_server_paging.is_some() && !matches!(driver, Some(VectorDriver::ESRIJSON | VectorDriver::GeoJSON)) {
            crate::warnings::warn(format!("driver {driver_name} ignores unsupported open option FEATURE_SERVER_PAGING"));
        }
    }

    /// Whether a feature range is asked for.
    pub(crate) fn has_range(&self) -> bool {
        self.skip_features > 0 || self.max_features.is_some()
    }

    /// Keeps the requested range of a layer's features.
    pub(crate) fn keep_range(&self, layer: &mut Layer) {
        if !self.has_range() {
            return;
        }
        let start = self.skip_features.min(layer.features.len());
        let end = self.max_features.map_or(layer.features.len(), |m| start.saturating_add(m).min(layer.features.len()));
        layer.features.truncate(end);
        layer.features.drain(..start);
        layer.extent = None;
    }
}

/// Opens a dataset, raster or vector, detecting its format.
///
/// With the `gdal` feature, paths starting with `GDAL:` are opened by GDAL, and so are those
/// terrio's own drivers cannot open (see `gdal_backend`).
///
/// ```no_run
/// match terrio::open("countries.gpkg")? {
///     terrio::Dataset::Raster(r) => println!("{} x {} pixels", r.raster.cols, r.raster.rows),
///     terrio::Dataset::Vector(v) => println!("{} layers", v.layers.len()),
/// }
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn open(path: &str) -> Result<Dataset> {
    typed_lists_of(|| open_untyped(path, &mut None))
}

/// A dataset of either kind read into memory, a raster with its per-dataset mask, which a
/// [`RasterDataset`] does not hold.
#[allow(clippy::large_enum_variant)]
pub enum WholeDataset {
    /// A raster.
    Raster(Box<crate::LazyRaster>),
    /// A vector dataset.
    Vector(VectorDataset),
}

/// [`open`], keeping the mask of a raster, as [`crate::LazyRaster::open_whole`] does.
pub fn open_whole(path: &str) -> Result<WholeDataset> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    crate::formats::check_allowed(path, None)?;
    if let Some(raster) = open_windowed_whole(path) {
        return raster.map(|r| WholeDataset::Raster(Box::new(r)));
    }
    let mut copy = None;
    Ok(match typed_lists_of(|| open_untyped(path, &mut copy))? {
        Dataset::Raster(ds) => WholeDataset::Raster(Box::new(with_file_mask(ds, path, copy)?)),
        Dataset::Vector(ds) => WholeDataset::Vector(ds),
    })
}

/// [`open`] without the types of a vector dataset's list fields, giving in `copy` the local file
/// it read, if a single one.
fn open_untyped(path: &str, copy: &mut Option<vfs::LocalPath>) -> Result<Dataset> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    crate::formats::check_allowed(path, None)?;
    #[cfg(feature = "gdal")]
    if let Some(rest) = crate::gdal_backend::strip_prefix(path) {
        return crate::gdal_backend::open(rest);
    }
    if let Some(result) = open_remote_vector(path, &VectorOpenOptions::default()) {
        return result.map(Dataset::Vector);
    }
    let result = open_native(path, copy);
    #[cfg(feature = "gdal")]
    let result = gdal_fallback(path, result, |path| {
        *copy = None;
        crate::gdal_backend::open(path)
    });
    result
}

/// [`open`] with terrio's own drivers: a raster it opens declaring more than the options allow
/// (see [`crate::declared`]) is refused, after it is read when its reader reads it whole at once.
pub(crate) fn open_native(path: &str, copy: &mut Option<vfs::LocalPath>) -> Result<Dataset> {
    let ds = open_native_unchecked(path, copy)?;
    if let Dataset::Raster(r) = &ds {
        crate::declared::check_dataset(r)?;
    } else if let Dataset::Vector(v) = &ds {
        check_archive_layers(path, &v.layers)?;
    }
    Ok(ds)
}

/// Identifies a VRT by its location's filename, excluding remote queries and fragments.
pub(crate) fn is_vrt_location(path: &str) -> bool {
    if crate::ops::vrt::subdataset_parts(path).ok().flatten().is_some() {
        return false;
    }
    RasterDriver::for_extension(&vfs::Location::parse(path).file_name()) == Some(RasterDriver::VRT)
}

fn open_native_unchecked(path: &str, copy: &mut Option<vfs::LocalPath>) -> Result<Dataset> {
    if let Some(result) = crate::catalog::open_lazy(path) {
        return read_lazy_whole(result?).map(Dataset::Raster);
    }
    if let Some(result) = crate::stac::open(path) {
        return result;
    }
    if let Some(result) = crate::drivers::open_subdataset(path) {
        return result.map(Dataset::Raster);
    }
    // Selectors take precedence over extensions. Keep the original VRT location so the
    // remote source policy and redirect-relative source base survive eager opens.
    if is_vrt_location(path) {
        return crate::ops::vrt::read_vrt(path).map(Dataset::Raster);
    }
    if let Some(result) = crate::drivers::open_in_place(path) {
        return result.map(Dataset::Raster);
    }
    // Tile archives, local or remote, are read in place.
    if is_tile_archive(path) {
        return open_tile_archive(path, &VectorOpenOptions::default());
    }
    #[cfg(remote)]
    check_remote_copy(path, true)?;
    let local = vfs::resolve(path)?;
    let ds = open_local(local.as_str(), &VectorOpenOptions::default()).map_err(|e| naming_resolved_dataset(e, path, &local))?;
    *copy = Some(local);
    Ok(ds)
}

/// Opens a raster dataset, reading it into memory.
///
/// A GeoTIFF the process cannot hold (more than [`crate::usable_memory`]) is refused with
/// [`Error::ResourceLimit`] before its buffer is allocated. A raster that declares more than the
/// options `TERRIO_MAX_DECLARED_BYTES` (width x height x bands x bytes per sample) or
/// `TERRIO_MAX_BANDS` allow, when they are set, is refused with [`Error::ResourceLimit`] naming
/// the option, from its headers where its reader reads them first, else once it is read.
///
/// With the `gdal` feature, paths starting with `GDAL:` are opened by GDAL, and so are those
/// terrio's own drivers cannot open.
///
/// ```no_run
/// let dem = terrio::open_raster("dem.tif")?;
/// println!("{:?} nodata {:?}", dem.geo_transform(), dem.nodata());
/// let elevation = dem.raster.band_view(0); // band-major pixels, as f64
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn open_raster(path: &str) -> Result<RasterDataset> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Raster))?;
    #[cfg(feature = "gdal")]
    if let Some(rest) = crate::gdal_backend::strip_prefix(path) {
        return crate::gdal_backend::open_raster(rest);
    }
    open_raster_and_copy(path).map(|(ds, _)| ds)
}

/// [`open_raster`] past its checks, with the local file it read `path` from, if a single one.
fn open_raster_and_copy(path: &str) -> Result<(RasterDataset, Option<vfs::LocalPath>)> {
    // A missing file, or a directory, is named in the error.
    let result = open_raster_native(path).map_err(|e| e.naming_local_file(path));
    #[cfg(feature = "gdal")]
    let result = gdal_fallback(path, result, |path| Ok((crate::gdal_backend::open_raster(path)?, None)));
    result
}

/// [`crate::LazyRaster::open_whole`].
pub(crate) fn open_raster_whole(path: &str) -> Result<crate::LazyRaster> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Raster))?;
    #[cfg(feature = "gdal")]
    if crate::gdal_backend::strip_prefix(path).is_some() {
        return open_raster(path).map(crate::LazyRaster::from);
    }
    if let Some(raster) = open_windowed_whole(path) {
        return raster;
    }
    let (ds, copy) = open_raster_and_copy(path)?;
    with_file_mask(ds, path, copy)
}

/// A raster that [`open_raster`] too reads through its windowed reader, which knows its mask:
/// a catalog, or a VRT unless that reader refuses it.
fn open_windowed_whole(path: &str) -> Option<Result<crate::LazyRaster>> {
    if let Some(catalog) = crate::catalog::open_lazy(path) {
        return Some(catalog.and_then(|catalog| {
            crate::declared::check_lazy(&catalog)?;
            catalog.into_memory()
        }));
    }
    if !is_vrt_location(path) {
        return None;
    }
    crate::LazyRaster::open(path).ok().map(crate::LazyRaster::into_memory)
}

/// `ds`, read whole from `path`, with the mask of that file, or of `copy`, the local one it was
/// read from.
fn with_file_mask(ds: RasterDataset, path: &str, copy: Option<vfs::LocalPath>) -> Result<crate::LazyRaster> {
    if let Some(copy) = &copy
        && matches!(ds.driver, RasterDriver::GTiff | RasterDriver::Cog)
    {
        return match tiff_mask(path, copy)? {
            Some(mask) => crate::LazyRaster::from_masked_dataset(ds, mask),
            None => Ok(ds.into()),
        };
    }
    let mut raster = crate::LazyRaster::from(ds);
    raster.find_sidecar_mask(path)?;
    raster.into_memory()
}

/// The mask of the TIFF at `path`, whose local file is `copy`: the whole read of a TIFF leaves it
/// out, and a second look at the header finds it. A file only that read accepts is opened all the
/// same, with a warning.
pub(crate) fn tiff_mask(path: &str, copy: &vfs::LocalPath) -> Result<Option<Vec<u8>>> {
    match crate::LazyRaster::open(copy.as_str()) {
        // A mask that is there but cannot be read is an error: its pixels would pass for valid.
        Ok(mut file) => {
            file.read_mask(crate::Window::full(file.width(), file.height()), None).map_err(|e| naming_resolved_dataset(e, path, copy))
        }
        Err(e) if e.is_resource_refusal() => Err(e),
        Err(e) => {
            let e = naming_resolved_dataset(e, path, copy);
            crate::warnings::warn(format!("the raster is opened without its mask, if any, whose reader refused it: {e}"));
            Ok(None)
        }
    }
}

/// Reads a native TIFF dataset into memory with an explicit decoder limit.
///
/// Use this for TIFF tiles or strips larger than the default 256 MiB. Local paths,
/// URLs and archive members are resolved as for [`open_raster`]. Both the initial
/// decoder and parallel chunk decoders use the selected limit. This TIFF-specific
/// entry point does not fall back to GDAL or dispatch to other raster formats.
pub fn open_raster_with_tiff_limits(path: &str, limits: crate::TiffReadLimits) -> Result<RasterDataset> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    let local = vfs::resolve(path)?;
    crate::geotiff::check_tiff_allowed(local.path(), path)?;
    crate::geotiff::read_geotiff_with_limits(Path::new(local.as_str()), limits)
}

fn open_raster_native(path: &str) -> Result<(RasterDataset, Option<vfs::LocalPath>)> {
    let mut copy = None;
    let ds = read_raster_native(path, &mut copy)?;
    crate::declared::check_dataset(&ds)?;
    Ok((ds, copy))
}

/// A raster opened to be read by window (an indexed raster catalog, a STAC mosaic or tiled item),
/// read whole once what it declares is allowed (see [`crate::declared`]).
pub(crate) fn read_lazy_whole(mut r: crate::LazyRaster) -> Result<RasterDataset> {
    crate::declared::check_lazy(&r)?;
    r.read()
}

/// Reads a raster whole, giving in `copy` the local file it was read from, if a single one.
fn read_raster_native(path: &str, copy: &mut Option<vfs::LocalPath>) -> Result<RasterDataset> {
    if let Some(result) = crate::catalog::open_lazy(path) {
        return read_lazy_whole(result?);
    }
    if let Some(result) = crate::stac::open_raster(path) {
        return match result? {
            Dataset::Raster(r) => Ok(r),
            Dataset::Vector(_) => Err(Error::Unsupported(format!("'{path}' is a vector, not a raster dataset"))),
        };
    }
    if let Some(result) = crate::drivers::open_subdataset(path) {
        return result;
    }
    if is_vrt_location(path) {
        return crate::ops::vrt::read_vrt(path);
    }
    if let Some(result) = crate::drivers::open_in_place(path) {
        return result;
    }
    if is_tile_archive(path) {
        return match open_tile_archive(path, &VectorOpenOptions::default())? {
            Dataset::Raster(r) => Ok(r),
            Dataset::Vector(_) => Err(Error::Unsupported(format!("'{path}' holds vector tiles, not a raster"))),
        };
    }
    #[cfg(remote)]
    check_remote_copy(path, false)?;
    let local = vfs::resolve(path)?;
    let ds = read_raster_local(local.as_str()).map_err(|e| naming_resolved_dataset(e, path, &local))?;
    *copy = Some(local);
    Ok(ds)
}

/// Refuses a remote file that [`vfs::resolve`] would download whole for the whole read of a raster
/// ([`read_raster_local`]) or, `generic`, of a dataset of either kind ([`open_local`]), when that
/// read finds the format by content alone ([`judged_by_content`]) and the file's first bytes show
/// none it takes under the file's name ([`crate::drivers::takes_lone_file`]). The bytes judged are
/// those the open reads anyway ([`crate::http::FIRST_READ`], from the process-wide cache); a file
/// they show to be taken is downloaded whole, as before. GDAL refuses such files after identifying
/// them from their first bytes (49,152 of them), where terrio downloaded them whole to refuse them
/// after: 49,999,930 bytes of a 50,000,000-byte GeoJSON document named `x`, `x.dat` or
/// `dir.json/x`, and the whole of a PNG, a JPEG or a STAC item so named, or of a TIFF for the whole
/// read of a raster (a lazy open reads a TIFF by range whatever its name). A file they show to be
/// taken by a driver the process-wide allow-list leaves out ([`crate::drivers::lone_file_driver`])
/// is refused too, as the read would refuse it once downloaded.
#[cfg(remote)]
fn check_remote_copy(path: &str, generic: bool) -> Result<()> {
    let loc = vfs::Location::parse(path);
    let Some(remote) = loc.remote() else { return Ok(()) };
    let name = loc.file_name();
    if !judged_by_content(&name, generic) {
        return Ok(());
    }
    let (head, len) = crate::http::head_and_len(&remote, crate::http::FIRST_READ)?;
    // Taken by its content (or, for an SRTM tile, its name and size): refused here, before the rest
    // is downloaded, when the process-wide allow-list leaves out the driver the read takes it with.
    if let Some(driver) = crate::drivers::lone_file_driver(&name, &head, len) {
        return crate::formats::check_driver_allowed(driver.name(), path.trim(), crate::formats::Kind::Raster);
    }
    let shown = match crate::formats::sniff(&head) {
        Some(format) if crate::formats::read_under_own_names(format, generic) => {
            format!("hold {format} data, which terrio does not read whole under this name")
        }
        Some(format) => format!("hold {format} data"),
        None => "show no known format".to_string(),
    };
    Err(Error::Unsupported(format!(
        "'{}' not recognized as being in a supported {} format: its first {} bytes {shown}",
        path.trim().split(['?', '#']).next().unwrap_or(path),
        if generic { "file" } else { "raster" },
        head.len()
    )))
}

/// Whether the whole read of a remote file named `name` ([`read_raster_local`], or, `generic`,
/// [`open_local`]) finds the file's format by content alone, so that its first bytes tell whether
/// the read takes it: under a name of no driver, and under those of the labelled raw rasters
/// (ENVI's `.dat`, EHdr's `.bil`), which terrio reads with their `.hdr`, never fetched for a remote
/// file. Not under a name of no driver with `TERRIO_WBRASTER_FALLBACK=YES` or, `generic`,
/// `TERRIO_WBVECTOR_FALLBACK=YES`: their detection reads the whole file. Names the generic read
/// takes by name (vector drivers', vector tiles', tile archives') are not judged.
#[cfg(remote)]
fn judged_by_content(name: &str, generic: bool) -> bool {
    let vector = generic
        && (VectorDriver::for_extension(name).is_some()
            || crate::tiles::archive_kind(name).is_some()
            || name.to_ascii_lowercase().ends_with(".mvt.gz"));
    match RasterDriver::for_extension(name) {
        Some(RasterDriver::ENVI | RasterDriver::EHdr) => !vector,
        Some(_) => false,
        None => !(vector || wbraster_fallback_allowed() || (generic && wbvector_fallback_allowed())),
    }
}

/// An error reading `local`, the copy of `path` that [`vfs::resolve`] made (a remote file
/// downloaded, an archive member extracted, to a temporary directory), naming the dataset as the
/// caller gave it rather than the copy, whose path means nothing to the caller and would show a
/// server's directories to the clients of a service that passes the message on. The copy's path
/// is replaced with the dataset's name (remote queries omitted, literal local archive punctuation
/// retained); a message
/// that names neither starts with it. The variant is kept, but for the format libraries' errors,
/// which become [`Error::InvalidData`] (the Python class they already map to).
#[cfg(test)]
fn naming_dataset(e: Error, path: &str, local: &str) -> Error {
    naming_dataset_copy(e, path, local, None)
}

pub(crate) fn naming_resolved_dataset(e: Error, path: &str, local: &vfs::LocalPath) -> Error {
    naming_dataset_copy(e, path, local.as_str(), local.temporary_directory().and_then(Path::to_str))
}

/// `e`, an error of the remote file at `path` read in place, naming it without its query. A
/// failed request a reader passed on as an I/O error is the request's error again (its message
/// names the file without its query), as a download gives it.
pub(crate) fn naming_remote_dataset(e: Error, path: &str) -> Error {
    match e {
        Error::Io(io) if crate::error::is_http_io(&io) => match io.into_inner().map(|inner| inner.downcast::<Error>()) {
            Some(Ok(error)) => *error,
            _ => Error::Http(format!(
                "a request for '{}' failed",
                crate::vsi::redact_diagnostic_location(path.trim().split(['?', '#']).next().unwrap_or(path))
            )),
        },
        e => naming_dataset_copy(e, path, path, None),
    }
}

fn naming_dataset_copy(e: Error, path: &str, local: &str, directory: Option<&str>) -> Error {
    let loc = vfs::Location::parse(path);
    if loc.is_local() {
        return e;
    }
    let local_backed = loc.is_local_backed();
    let shown = if local_backed {
        crate::vsi::redact_diagnostic_location(path.trim())
    } else {
        crate::vsi::redact_diagnostic_location(path.trim().split(['?', '#']).next().unwrap_or(path))
    };
    let replace = |m: String| {
        let m = m.replace(local, &shown);
        if let Some(directory) = directory { m.replace(directory, &shown) } else { m }
    };
    let named = |m: String| {
        let m = replace(m);
        if m.contains(shown.as_ref()) { m } else { format!("'{shown}': {m}") }
    };
    match e {
        Error::Unsupported(m) => Error::Unsupported(named(m)),
        Error::ResourceLimit(m) => Error::ResourceLimit(named(m)),
        Error::InvalidData(m) => Error::InvalidData(named(m)),
        // Option/layer-selection errors need no source prefix, but must not retain a copy's path.
        Error::InvalidArgument(m) => Error::InvalidArgument(replace(m)),
        Error::Raster(e) => Error::InvalidData(named(e.to_string())),
        Error::Vector(e) => Error::InvalidData(named(e.to_string())),
        Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), named(e.to_string()))),
        e => e,
    }
}

/// Opens a vector dataset, reading its layers into memory.
///
/// With the `gdal` feature, paths starting with `GDAL:` are opened by GDAL, and so are those
/// terrio's own drivers cannot open.
///
/// ```no_run
/// let options = terrio::VectorOpenOptions { layers: vec!["countries".into()], ..Default::default() };
/// let ds = terrio::open_vector("countries.gpkg", &options)?;
/// for feature in &ds.layers[0].features {
///     println!("{:?}", feature.attributes);
/// }
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn open_vector(path: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    typed_lists(|| open_vector_untyped(path, options))
}

/// The OGR type of field `i` of `layer`: its type in `lists` (the layer's list fields) when it
/// holds JSON text, otherwise [`crate::ops::vector_schema::ogr_type`]'s.
pub(crate) fn typed_field(lists: Option<&BTreeMap<String, OgrType>>, layer: &Layer, i: usize) -> OgrType {
    layer
        .schema
        .fields()
        .get(i)
        .filter(|f| f.field_type == crate::vector::FieldType::Json)
        .and_then(|f| lists?.get(&f.name).copied())
        .unwrap_or_else(|| crate::ops::vector_schema::ogr_type(layer, i))
}

/// Runs an open of a vector dataset, recording in it the list fields of the GeoJSON layers it
/// reads.
pub(crate) fn typed_lists(open: impl FnOnce() -> Result<VectorDataset>) -> Result<VectorDataset> {
    let (ds, lists) = crate::drivers::vector::geojson::with_list_types(open);
    ds.map(|ds| ds.with_list_types(lists))
}

/// [`typed_lists`] for an open of a raster or vector dataset.
pub(crate) fn typed_lists_of(open: impl FnOnce() -> Result<Dataset>) -> Result<Dataset> {
    let (ds, lists) = crate::drivers::vector::geojson::with_list_types(open);
    ds.map(|ds| match ds {
        Dataset::Vector(v) => Dataset::Vector(v.with_list_types(lists)),
        raster => raster,
    })
}

/// [`open_vector`] without its list fields' types.
fn open_vector_untyped(path: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    let _asset_scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    options.oapif.validate_source(path)?;
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    #[cfg(feature = "gdal")]
    if let Some(rest) = crate::gdal_backend::strip_prefix(path) {
        return crate::gdal_backend::open_vector(rest, options);
    }
    if let Some(result) = open_remote_vector(path, options) {
        return result.inspect(|ds| options.warn_unsupported_for_driver(ds.driver));
    }
    let result = open_vector_native(path, options);
    #[cfg(feature = "gdal")]
    let result = gdal_fallback(path, result, |p| crate::gdal_backend::open_vector(p, options));
    result.inspect(|ds| options.warn_unsupported_for_driver(ds.driver))
}

/// The `(has_z, has_m)` a header declares for each layer of a dataset, by position; a missing
/// entry declares nothing.
pub(crate) type DeclaredDims = Vec<Option<(bool, bool)>>;

/// [`open_vector`], with the Z and M each layer's header declares: `(has_z, has_m)` for the layer
/// of a FlatGeobuf, read from the header the open parses (a local file, an archive's member, a
/// remote file's download), so the file is not opened again. Empty for other drivers, and for a
/// FlatGeobuf whose header terrio's reader did not parse (a `gdal:` path): the dimensions of those
/// layers are found from their features.
pub(crate) fn open_vector_declared(path: &str, options: &VectorOpenOptions) -> Result<(VectorDataset, DeclaredDims)> {
    with_declared_dims(|| open_vector(path, options))
}

/// Runs `open`, an open of one vector dataset (a path, or bytes in memory), and returns its dataset
/// with the Z and M its layers' headers declare, as [`open_vector_declared`] does.
pub(crate) fn with_declared_dims(open: impl FnOnce() -> Result<VectorDataset>) -> Result<(VectorDataset, DeclaredDims)> {
    #[cfg(feature = "flatgeobuf")]
    {
        let (ds, headers) = crate::drivers::vector::flatgeobuf::with_declared_dims(open);
        let ds = ds?;
        // An open that parsed a second header would lose the declared pair to the feature scan without
        // a word: in a debug build, it says so.
        debug_assert!(
            ds.driver != VectorDriver::FlatGeobuf || headers.len() <= 1,
            "a FlatGeobuf open parsed {} headers: its declared Z and M would be dropped",
            headers.len()
        );
        // A FlatGeobuf has one layer, read from the one header parsed.
        let declared = match headers[..] {
            [dims] if ds.driver == VectorDriver::FlatGeobuf && ds.layers.len() == 1 => vec![Some(dims)],
            _ => Vec::new(),
        };
        Ok((ds, declared))
    }
    #[cfg(not(feature = "flatgeobuf"))]
    Ok((open()?, Vec::new()))
}

/// A vector response or feature-service query: opaque remote GeoJSON/GML names, and URLs with
/// the signs of a service that answers ESRI JSON or its protocol
/// buffer, or one named by the `ESRIJSON:` or `ESRIPBF:` prefix, which also names a local file. Read
/// before the other readers and before GDAL: a query's answer is made per request, and many ArcGIS
/// servers ignore ranges; and an answer recognized here and found wrong (a service's error, a page
/// with other fields, a service that ignores the offset) is an error, not something for GDAL to read
/// what it can of without a word. Other paths (`None`) go on as usual, as do URLs whose request
/// fails before their answer is recognized, which report their own errors.
pub(crate) fn open_remote_vector(path: &str, options: &VectorOpenOptions) -> Option<Result<VectorDataset>> {
    if let Some(target) = crate::drivers::vector::oapif::service_target(path) {
        #[cfg(remote)]
        return Some(crate::drivers::vector::oapif::open(target, options));
        #[cfg(not(remote))]
        {
            let _ = target;
            return Some(Err(crate::drivers::vector::oapif::transport_required()));
        }
    }
    if let Some(target) = crate::drivers::vector::wfs::service_target(path) {
        // The service reader does not apply the GML options yet: refuse them rather than read
        // coordinates or types other than those asked for.
        if let Some(name) = options.gml.first_set() {
            return Some(Err(Error::InvalidArgument(format!("the GML open option {name} does not apply to WFS services yet"))));
        }
        #[cfg(remote)]
        return Some(crate::drivers::vector::wfs::open(target, options));
        #[cfg(not(remote))]
        {
            let _ = target;
            return Some(Err(Error::disabled("remote")));
        }
    }
    let prefixed = [("ESRIJSON:", VectorDriver::ESRIJSON), ("ESRIPBF:", VectorDriver::ESRIPBF)]
        .into_iter()
        .find(|(prefix, _)| path.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix)));
    let target = match prefixed {
        Some((prefix, _)) => path.get(prefix.len()..)?,
        None => path,
    };
    let named = prefixed.map(|(_, driver)| driver);
    if let Some(driver) = named
        && !(target.starts_with("http://") || target.starts_with("https://"))
    {
        return Some(vfs::resolve(target).and_then(|local| read_vector_local(local.as_str(), driver, options)));
    }
    if let Some(result) = open_query(target, named, options) {
        return Some(result);
    }
    #[cfg(remote)]
    if named.is_none() {
        return open_remote_vector_response(target, options);
    }
    None
}

/// A single remote GeoJSON/GML document under an opaque name. Reuse the normal bounded range
/// probe and cache so raster and unknown-format reads retain their existing I/O behavior.
#[cfg(remote)]
fn open_remote_vector_response(url: &str, options: &VectorOpenOptions) -> Option<Result<VectorDataset>> {
    let loc = vfs::Location::parse(url);
    let remote = loc.remote()?;
    if crate::stac::may_be_stac(url)
        || crate::drivers::vector::wfs::is_feature_request(url)
        || crate::drivers::vector::featureservice::is_query_url(url)
        || !judged_by_content(&loc.file_name(), true)
    {
        return None;
    }
    let (head, _) = match crate::http::head_and_len(&remote, crate::http::FIRST_READ) {
        Ok(header) => header,
        Err(error) if error.is_resource_refusal() => return Some(Err(error)),
        Err(_) => return None,
    };
    let driver = remote_vector_response_driver(&head)?;
    let result = crate::formats::check_driver_allowed(driver.name(), url, crate::formats::Kind::Vector)
        .and_then(|()| crate::http::get_file(&remote, crate::http::Redirects::for_reads()))
        .and_then(|bytes| read_vector_answer(url, bytes, driver, options));
    #[cfg(feature = "gdal")]
    let result = gdal_fallback(url, result, |path| crate::gdal_backend::open_vector(path, options));
    Some(result)
}

#[cfg(remote)]
fn remote_vector_response_driver(head: &[u8]) -> Option<VectorDriver> {
    match crate::inspection::identify_bytes_unjudged(head, "response")?.driver.as_str() {
        "GeoJSON" => Some(VectorDriver::GeoJSON),
        "GML" => Some(VectorDriver::GML),
        _ => None,
    }
}

/// [`open_remote_vector`] for a URL, in a build that has no network: one named for a driver says
/// so.
#[cfg(not(remote))]
fn open_query(_url: &str, named: Option<VectorDriver>, _options: &VectorOpenOptions) -> Option<Result<VectorDataset>> {
    named.map(|_| Err(Error::disabled("remote")))
}

/// [`open_remote_vector`] for a URL.
#[cfg(remote)]
fn open_query(url: &str, named: Option<VectorDriver>, options: &VectorOpenOptions) -> Option<Result<VectorDataset>> {
    use crate::drivers::vector::{esrijson, esripbf, featureservice};
    use std::io::Read;
    let wfs = crate::drivers::vector::wfs::is_feature_request(url);
    if named.is_none() && !featureservice::is_query_url(url) && !wfs {
        return None;
    }
    // Without a driver that reads the answer here, it could only be refused: the URL is left to the
    // other readers without a request (an `ESRIJSON:` or `ESRIPBF:` name has been judged by its
    // driver before).
    if named.is_none() && !crate::formats::query_answer_allowed() {
        return None;
    }
    let mut recognized = named;
    let answer = crate::http::with_reader_status(&crate::http::Remote::Url(url.to_string()), wfs, |status, reader| {
        let cap = crate::http::json_max_size();
        let mut bytes = Vec::new();
        let head_bytes = if wfs { crate::http::FIRST_READ } else { esrijson::HEAD_BYTES as u64 };
        (&mut *reader).take(head_bytes).read_to_end(&mut bytes)?;
        if wfs && !(200..300).contains(&status) {
            recognized = Some(VectorDriver::WFS);
            (&mut *reader).take(cap.saturating_sub(bytes.len() as u64).saturating_add(1)).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > cap {
                return Err(crate::http::over_cap(url, cap));
            }
            return Err(if crate::drivers::vector::wfs::is_exception(&bytes) {
                crate::drivers::vector::wfs::feature_exception(&bytes)
            } else {
                Error::Http(format!("{}: status {status}", crate::vsi::redact_diagnostic_location(url)))
            });
        }
        // Asked for the protocol buffer, a service answers a query it refuses with nothing, or with
        // its error in JSON, and one for a count, ids or an extent with that answer, which the reader
        // refuses by name: all of them this driver's to report.
        let pbf = featureservice::asks_for_pbf(url);
        let refused = bytes.is_empty() && featureservice::is_query_path(url);
        recognized = recognized.or_else(|| {
            if wfs && crate::drivers::vector::wfs::is_exception(&bytes) {
                Some(VectorDriver::WFS)
            } else if pbf && (refused || esrijson::is_esrijson(&bytes) || esripbf::is_query_answer(&bytes)) {
                Some(VectorDriver::ESRIPBF)
            } else if esrijson::is_esrijson(&bytes) {
                Some(VectorDriver::ESRIJSON)
            } else if esripbf::is_esripbf(&bytes) {
                Some(VectorDriver::ESRIPBF)
            } else {
                remote_vector_response_driver(&bytes)
            }
        });
        if let Some(driver @ (VectorDriver::GeoJSON | VectorDriver::GML)) = recognized {
            crate::formats::check_driver_allowed(driver.name(), url, crate::formats::Kind::Vector)?;
        }
        if recognized.is_none() {
            return Ok(None);
        }
        reader.take(cap.saturating_sub(bytes.len() as u64).saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > cap {
            return Err(crate::http::over_cap(url, cap));
        }
        Ok(Some(bytes))
    });
    match (answer, recognized) {
        // Its first bytes showed ESRI JSON's signs, but a root `type` further on can say GeoJSON:
        // read the same bytes as that, without asking again.
        (Ok(Some(bytes)), Some(VectorDriver::ESRIJSON | VectorDriver::ESRIPBF))
            if named.is_none()
                && esripbf::is_json(&bytes)
                && std::str::from_utf8(&bytes).is_ok_and(|text| !esrijson::is_esrijson_document(text)) =>
        {
            Some(read_vector_answer(url, bytes, VectorDriver::GeoJSON, options))
        }
        (Ok(Some(bytes)), Some(VectorDriver::ESRIPBF))
            if bytes.is_empty() && featureservice::is_query_path(url) && featureservice::asks_for_pbf(url) =>
        {
            Some(Err(Error::InvalidData("ESRIPBF: the answer is empty: a service refuses a query this way, and f=json shows why".into())))
        }
        (Ok(Some(bytes)), Some(driver @ (VectorDriver::GeoJSON | VectorDriver::GML))) => {
            Some(read_vector_answer(url, bytes, driver, options))
        }
        (Ok(Some(bytes)), Some(VectorDriver::WFS)) => Some(Err(crate::drivers::vector::wfs::feature_exception(&bytes))),
        (Ok(Some(bytes)), Some(driver)) => Some(read_feature_service(url, &bytes, driver, options)),
        (Err(e), _) if e.is_resource_refusal() => Some(Err(e)),
        (Err(e), Some(_)) => Some(Err(e)),
        _ => None,
    }
}

/// A URL's vector answer, from its bytes; keep signed queries out of layer names and diagnostics.
#[cfg(remote)]
fn read_vector_answer(url: &str, bytes: Vec<u8>, driver: VectorDriver, options: &VectorOpenOptions) -> Result<VectorDataset> {
    let shown = url.trim().split(['?', '#']).next().unwrap_or(url);
    let layers = crate::drivers::vector::read_bytes(bytes, shown, driver, options)?
        .ok_or_else(|| Error::Unsupported(format!("the {} driver cannot read from memory", driver.name())))?;
    let mut layers = select_layers(layers, shown, options)?;
    layers.iter_mut().for_each(|l| options.keep_range(l));
    Ok(finish_vector(layers, shown, driver))
}

/// A feature-service query from its first page's bytes, with the pages after it.
#[cfg(remote)]
fn read_feature_service(url: &str, first: &[u8], driver: VectorDriver, options: &VectorOpenOptions) -> Result<VectorDataset> {
    use crate::drivers::vector::{esrijson, esripbf, featureservice};
    let allowed = || crate::formats::check_driver_allowed(driver.name(), url, crate::formats::Kind::Vector);
    if driver != VectorDriver::ESRIPBF {
        allowed()?;
    }
    let decode = |page: &[u8]| {
        if driver != VectorDriver::ESRIPBF {
            return esrijson::page(page, driver.name());
        }
        // Each page by what it holds: `page` reports a service's JSON error under any list, and
        // checks JSON features as ESRI JSON.
        if !esripbf::is_json(page) {
            allowed()?;
        }
        esripbf::page(page, driver.name(), url)
    };
    let stop_at = options.max_features.map(|max| options.skip_features.saturating_add(max));
    let layer = featureservice::read_pages(url, first, options.feature_server_paging, stop_at, &decode)?;
    let mut layers = select_layers(vec![layer], url, options)?;
    layers.iter_mut().for_each(|l| options.keep_range(l));
    Ok(finish_vector(layers, url, driver))
}

pub(crate) fn open_vector_native(path: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    options.oapif.validate_source(path)?;
    if let Some(result) = crate::stac::open_vector(path, options) {
        return match result? {
            Dataset::Vector(v) => Ok(v),
            Dataset::Raster(_) => Err(Error::Unsupported(format!("'{path}' is a raster, not a vector dataset"))),
        };
    }
    if is_tile_archive(path) {
        return match open_tile_archive(path, options)? {
            Dataset::Vector(v) => Ok(v),
            Dataset::Raster(_) => Err(Error::Unsupported(format!("'{path}' holds raster tiles, not vector tiles"))),
        };
    }
    // A remote GeoParquet file is read in place, by range requests, not downloaded whole.
    #[cfg(all(remote, feature = "parquet"))]
    if let Some(stream) = crate::drivers::vector::geoparquet::open_remote(path, options.spatial_filter, 65536)? {
        let mut layers = select_layers(vec![stream.read_all()?], path, options)?;
        layers.iter_mut().for_each(|l| options.keep_range(l));
        return Ok(finish_vector(layers, path, VectorDriver::Parquet));
    }
    // A remote FlatGeobuf with a spatial index is read with a bbox by range requests: the index
    // nodes on the way and the features found, not the whole file.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    if let Some(bbox) = options.spatial_filter
        && let Some(layer) = crate::drivers::vector::flatgeobuf::read_remote(path, bbox)?
    {
        let mut layers = select_layers(vec![layer], path, options)?;
        layers.iter_mut().for_each(|l| options.keep_range(l));
        return Ok(finish_vector(layers, path, VectorDriver::FlatGeobuf));
    }
    // Any other read of a remote FlatGeobuf whose features are all wanted (without a bbox, or an
    // indexed file with one that contains its extent) is read as its features arrive, in place, as
    // `open_layers` reads it: the layer is decoded from the stream, so the file is neither
    // downloaded nor held in memory beside the layer. An unindexed file read with a bbox is not
    // (`remote_covers` needs an index): it takes the copy below.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    if crate::stream::remote_flatgeobuf(path, options) {
        let layer = crate::stream::open_remote_flatgeobuf(path, options, 65536)?.read_all()?;
        return Ok(VectorDataset::new(vec![layer], VectorDriver::FlatGeobuf));
    }
    // A remote GeoPackage whose R-trees find few rows in a bbox is read by range requests, as
    // `open_layers` reads it: the nodes on the way and the pages of the rows found, not the file.
    #[cfg(all(remote, feature = "sqlite"))]
    if let Some(layers) = crate::stream::read_remote_gpkg_in(path, options)? {
        return Ok(finish_vector(layers, path, VectorDriver::GPKG));
    }
    // A remote shapefile with a spatial index is read with a bbox by range requests: the index
    // nodes, then the records found and their attribute rows, not the whole files. Its skip and
    // max apply there.
    #[cfg(remote)]
    if let Some(bbox) = options.spatial_filter
        && let Some(layer) = crate::drivers::vector::shapefile_remote::read_filtered(
            path,
            bbox,
            options.skip_features,
            options.max_features,
            &options.shapefile,
        )?
    {
        let shown = path.trim().split(['?', '#']).next().unwrap_or(path);
        let layers = select_layers(vec![layer], shown, options)?;
        return Ok(finish_vector(layers, shown, VectorDriver::Shapefile));
    }
    // Any other remote shapefile is read as its `.shp` and `.dbf` arrive, as GDAL 3.13.3 reads one
    // without a `.qix`, rather than from a download of its files.
    #[cfg(remote)]
    if let Some(reader) = crate::stream::open_remote_shapefile(path, options, 65536)? {
        let shown = path.trim().split(['?', '#']).next().unwrap_or(path);
        return Ok(finish_vector(vec![reader.read_all()?], shown, VectorDriver::Shapefile));
    }
    // Any other read of a remote FlatGeobuf (an unindexed file with a bbox, or an indexed one whose
    // bbox read above returned `None` for another reason) is read from a copy, which leaves out the
    // spatial index (see `stream::flatgeobuf_copy`). The download's parse of the header is
    // not the open's: the read of the copy declares the layer's Z and M.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    let local = if !crate::stream::feature_service(path) && crate::drivers::vector::flatgeobuf::is_remote(path) {
        crate::drivers::vector::flatgeobuf::with_declared_dims(|| crate::stream::flatgeobuf_copy(path)).0?
    } else {
        vfs::resolve(path)?
    };
    #[cfg(not(all(remote, feature = "flatgeobuf")))]
    let local = vfs::resolve(path)?;
    match open_local(local.as_str(), options).map_err(|e| naming_resolved_dataset(e, path, &local))? {
        Dataset::Vector(v) => {
            check_archive_layers(path, &v.layers)?;
            Ok(v)
        }
        Dataset::Raster(_) => Err(Error::Unsupported(format!("'{path}' is a raster, not a vector dataset"))),
    }
}

/// The layer names of a vector dataset, without reading the features when the format allows it.
pub fn list_layers(path: &str) -> Result<Vec<String>> {
    let _scope = crate::stac::AssetReadPolicy::enter_nested(path)?;
    crate::formats::check_allowed(path, Some(crate::formats::Kind::Vector))?;
    if let Some(target) = crate::drivers::vector::oapif::service_target(path) {
        #[cfg(remote)]
        return crate::drivers::vector::oapif::list_layers(target);
        #[cfg(not(remote))]
        {
            let _ = target;
            return Err(Error::disabled("remote"));
        }
    }
    if let Some(target) = crate::drivers::vector::wfs::service_target(path) {
        #[cfg(remote)]
        return crate::drivers::vector::wfs::list_layers(target);
        #[cfg(not(remote))]
        {
            let _ = target;
            return Err(Error::disabled("remote"));
        }
    }
    #[cfg(feature = "gdal")]
    if let Some(rest) = crate::gdal_backend::strip_prefix(path) {
        return crate::gdal_backend::list_layers(rest);
    }
    if let Some(result) = open_remote_vector(path, &VectorOpenOptions { feature_server_paging: Some(false), ..Default::default() }) {
        return result.map(|v| v.layers.into_iter().map(|l| l.name).collect());
    }
    let result = list_layers_native(path);
    #[cfg(feature = "gdal")]
    let result = gdal_fallback(path, result, crate::gdal_backend::list_layers);
    result
}

fn list_layers_native(path: &str) -> Result<Vec<String>> {
    if let Some(result) = crate::stac::list_layers(path) {
        return result;
    }
    if is_tile_archive(path) {
        #[cfg(feature = "tiles")]
        return crate::tiles::layer_names(path);
        #[cfg(not(feature = "tiles"))]
        return Err(Error::disabled("tiles"));
    }
    // A shapefile at a URL has one layer, named after its file: only its first bytes are requested.
    #[cfg(remote)]
    if let Some(name) = crate::drivers::vector::shapefile_remote::layer_name(path)? {
        return Ok(vec![name]);
    }
    // Nor is a GeoParquet file read past its footer. What it cannot open is the full read's to report.
    #[cfg(all(remote, feature = "parquet"))]
    if let Ok(Some(stream)) = crate::drivers::vector::geoparquet::open_remote(path, None, 65536) {
        return Ok(vec![stream.layer.name]);
    }
    // Nor a FlatGeobuf file past its header, which names its one layer as the read names it: the
    // stream asks for its features only when they are read.
    #[cfg(all(remote, feature = "flatgeobuf"))]
    if crate::stream::remote_flatgeobuf(path, &VectorOpenOptions::default()) {
        return Ok(vec![crate::stream::open_remote_flatgeobuf(path, &VectorOpenOptions::default(), 1)?.layer().name.clone()]);
    }
    let local = vfs::resolve(path)?;
    #[cfg(feature = "parquet")]
    if let Some(name) = crate::drivers::vector::geoparquet::layer_name(local.as_str()) {
        return Ok(vec![name]);
    }
    if VectorDriver::for_extension(local.as_str()) == Some(VectorDriver::GPKG) {
        #[cfg(feature = "sqlite")]
        {
            let names =
                crate::drivers::vector::gpkg_read::list_layers(local.as_str()).map_err(|e| naming_resolved_dataset(e, path, &local))?;
            if names.is_empty() {
                check_archive_layers(path, &[])?;
            }
            return Ok(names);
        }
        #[cfg(not(feature = "sqlite"))]
        return Err(Error::disabled("sqlite"));
    }
    let dataset =
        open_vector_native(local.as_str(), &VectorOpenOptions::default()).map_err(|e| naming_resolved_dataset(e, path, &local))?;
    Ok(dataset.layers.into_iter().map(|l| l.name).collect())
}

const NO_ARCHIVE_DATASET: &str = "no dataset found in ";
const NO_ARCHIVE_LAYERS: &str = ": selected document has no layers";

/// Refuses an archive whose selected document provides no dataset layers.
fn check_archive_layers(path: &str, layers: &[Layer]) -> Result<()> {
    let location = vfs::Location::parse(path);
    if layers.is_empty() && (matches!(location, vfs::Location::Zip { .. }) || VectorDriver::for_extension(path) == Some(VectorDriver::KMZ))
    {
        return Err(Error::Unsupported(format!("{NO_ARCHIVE_DATASET}'{}'{NO_ARCHIVE_LAYERS}", location.file_name())));
    }
    Ok(())
}

/// When terrio's own drivers could not open `path`, tries GDAL; if GDAL cannot either, terrio's
/// error is kept, except for GDAL's resource refusals. Missing local files and invalid arguments
/// are not retried, nor are network errors, resource-limit refusals, native MIF header
/// recognition failures, native document-kind/syntax refusals, or native Zarr position-selector
/// refusals. MIF geometry errors remain eligible for fallback.
#[cfg(feature = "gdal")]
pub(crate) fn gdal_fallback<T>(path: &str, result: Result<T>, gdal: impl FnOnce(&str) -> Result<T>) -> Result<T> {
    let Err(e) = result else { return result };
    // GDAL would send a `user:password@` before a bucket to the store, in the path of its request.
    if crate::vsi::listing::holds_store_userinfo(path) {
        return Err(e);
    }
    // A second pointer parser could bypass native STAC asset-consent and local-file policies.
    // Individual raster assets can still use GDAL through their own ordinary opens.
    if path.split_once(':').is_some_and(|(prefix, _)| ["STAC", "STACIT", "STACTA"].iter().any(|name| prefix.eq_ignore_ascii_case(name))) {
        return Err(e);
    }
    // An opaque VRT parser could follow sources that the remote document policy forbids.
    if is_vrt_location(path) && crate::stac::AssetReadPolicy::for_document(path)?.is_some() {
        return Err(e);
    }
    let retry = match &e {
        Error::InvalidArgument(_) | Error::Http(_) | Error::Tls(_) => false,
        error if crate::drivers::vector::geojson::is_crs_refusal(error) => false,
        Error::InvalidData(message) if message.ends_with(crate::drivers::vector::kml::AMBIGUOUS_KMZ) => false,
        Error::InvalidData(message) if message.ends_with(vfs::AMBIGUOUS_ZIP) => false,
        Error::InvalidData(message) if message.contains(crate::drivers::vector::mapinfo::INVALID_HEADER) => false,
        e if e.is_resource_refusal() => false,
        // A missing file, unless the path is one of GDAL's dataset names (`HDF5:"f.h5"://x`).
        Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => vfs::is_gdal_name(path),
        Error::Io(io) if crate::error::is_http_io(io) => false,
        error if crate::drivers::vector::is_document_error(error) => false,
        error if crate::drivers::vector::gml::keeps_native(error) => false,
        #[cfg(feature = "zarr")]
        error if crate::drivers::zarr::keeps_native(path, error) => false,
        // VFS uses the same leading words for archives containing only unsupported formats.
        // Those remain eligible for GDAL (for example a zipped File Geodatabase).
        Error::Unsupported(message) if message.starts_with(NO_ARCHIVE_DATASET) && message.ends_with(NO_ARCHIVE_LAYERS) => false,
        _ => true,
    };
    if !retry {
        return Err(e);
    }
    // Check consent and transport restrictions before inspecting any remote fallback bytes.
    crate::stac::check_gdal_asset_read()?;
    crate::gdal_backend::check_redirect_policy()?;
    // GDAL can identify VRTs by content under extensionless or misleading names. Native
    // refusals of those documents must not hand their sources to a second pointer parser.
    if !matches!(&e, Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
        && crate::stac::AssetReadPolicy::for_document(path)?.is_some()
        && crate::formats::remote_may_be_vrt(path)
    {
        return Err(e);
    }
    gdal(path).map_err(|gdal_error| if gdal_error.is_resource_refusal() { gdal_error } else { e })
}

#[cfg(all(test, feature = "gdal"))]
mod fallback_tests {
    #[test]
    fn wrapped_http_and_tls_refusals_do_not_reopen_through_gdal() {
        for cause in [super::Error::Http("network refused".into()), super::Error::Tls("certificate refused".into())] {
            let result: super::Result<()> = super::gdal_fallback("input.tif", Err(std::io::Error::other(cause).into()), |_| {
                panic!("wrapped transport refusal retried through GDAL")
            });
            assert!(matches!(result, Err(super::Error::Io(_))));
        }
    }

    use super::*;

    #[cfg(remote)]
    #[test]
    fn remote_fallback_refuses_unavailable_document_headers() {
        let (base, seen) = crate::http::test_routes(vec![
            ("/opaque".into(), 400, Vec::new(), Vec::new()),
            ("/archive.zip".into(), 400, Vec::new(), Vec::new()),
        ]);
        for path in [format!("{base}/opaque"), format!("/vsizip/{{{base}/archive.zip}}/opaque")] {
            let called = std::cell::Cell::new(false);
            let result = gdal_fallback(&path, Err(Error::Unsupported("native document refusal".into())), |_| {
                called.set(true);
                Ok(())
            });
            assert!(!called.get(), "a failed prefix inspection must not invoke an opaque parser");
            assert!(matches!(result, Err(Error::Unsupported(_))));
        }
        assert_eq!(seen.lock().unwrap().len(), 2, "inspect each prefix once, without a fallback request");
    }

    #[test]
    fn named_terminal_parser_refusals_are_not_retried() {
        let path = "/vsizip/input.zip/data";
        for message in ["GeoJSON: invalid crs member {}", crate::drivers::vector::mapinfo::INVALID_HEADER] {
            let error = naming_dataset(Error::InvalidData(message.into()), path, "/private/copy");
            let result: Result<()> = gdal_fallback(path, Err(error), |_| panic!("terminal parser refusal retried through GDAL"));
            assert!(matches!(result, Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn wrong_document_refusals_are_not_retried() {
        let error = crate::drivers::vector::kml::parse_styled("<html/>", "input").unwrap_err();
        for path in ["input.kml", "https://example.test/input.kml?signature=secret"] {
            let named = naming_dataset(Error::InvalidData(error.to_string()), path, "input.kml");
            let result: Result<()> = gdal_fallback(path, Err(named), |_| panic!("wrong-document refusal retried through GDAL"));
            assert!(result.is_err_and(|error| crate::drivers::vector::is_document_error(&error)));
        }
    }

    #[test]
    fn archives_without_layers_are_not_retried() {
        let error = check_archive_layers("empty.kmz", &[]).unwrap_err();
        assert_eq!(error.to_string(), "no dataset found in 'empty.kmz': selected document has no layers");
        let result: Result<()> = gdal_fallback("empty.kmz", Err(error), |_| panic!("empty archive retried through GDAL"));
        assert!(matches!(result, Err(Error::Unsupported(message)) if message.starts_with(NO_ARCHIVE_DATASET)));
    }

    #[test]
    fn unrecognized_archive_contents_remain_eligible_for_gdal() {
        let result = gdal_fallback("parcels.gdb.zip", Err(Error::Unsupported("no dataset found in 'parcels.gdb.zip'".into())), |_| Ok(()));
        assert!(result.is_ok());
    }

    #[test]
    fn missing_windows_files_are_not_retried() {
        for path in [r"C:\data\missing.tif", "C:/data/missing.tif", "C:missing.tif", r"\\?\C:\data\missing.tif"] {
            let result: Result<()> = gdal_fallback(path, Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()), |_| {
                panic!("missing local file retried through GDAL: {path}")
            });
            assert!(matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound));
        }
    }

    #[test]
    fn missing_gdal_names_are_retried() {
        for path in [
            "/vsimem/example.grb",
            "/vsizip/archive.zip/input.tif",
            "gdal:input.tif",
            "HDF5:\"input.h5\"://dataset",
            "s3://bucket/input.tif",
        ] {
            let result = gdal_fallback(path, Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()), |name| {
                assert_eq!(name, path);
                Ok(())
            });
            assert!(result.is_ok(), "{path}");
        }
    }

    #[test]
    fn stac_pointer_refusals_are_not_reinterpreted_by_gdal() {
        for name in ["STAC:item.json:data", "STACIT:item.json", "STACTA:item.json"] {
            let result: Result<()> = gdal_fallback(name, Err(Error::InvalidData("invalid pointer metadata".into())), |_| {
                panic!("STAC policy bypassed by a second pointer parser")
            });
            assert!(matches!(result, Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn ambiguous_kmz_archives_are_not_retried() {
        for path in ["input.kmz", "https://example.test/input.kmz?signature=secret"] {
            let error = naming_dataset(Error::InvalidData(crate::drivers::vector::kml::AMBIGUOUS_KMZ.into()), path, "input.kmz");
            let result: Result<()> = gdal_fallback(path, Err(error), |_| panic!("duplicate-entry refusal retried through GDAL"));
            assert!(matches!(result, Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn ambiguous_zip_archives_are_not_retried() {
        for path in ["input.zip", "input.xlsx", "https://example.test/input.zip?signature=secret"] {
            let error = naming_dataset(Error::InvalidData(vfs::AMBIGUOUS_ZIP.into()), path, "input.zip");
            let result: Result<()> = gdal_fallback(path, Err(error), |_| panic!("duplicate-entry refusal retried through GDAL"));
            assert!(matches!(result, Err(Error::InvalidData(_))));
        }
    }

    #[test]
    fn origin_only_reads_do_not_use_opaque_gdal_fallbacks() {
        crate::config::with_options(&[("TERRIO_HTTP_FOLLOW_CROSS_ORIGIN", "NO")], || {
            for error in [Error::InvalidData("wrapped remote read failure".into()), std::io::Error::other("remote read failure").into()] {
                let result: Result<()> = gdal_fallback("local.vrt", Err(error), |_| panic!("origin policy bypassed through GDAL"));
                assert!(matches!(result, Err(Error::InvalidArgument(ref message)) if message.contains("TERRIO_HTTP_FOLLOW_CROSS_ORIGIN")));
            }
            let result = crate::gdal_backend::open_raster("GDAL:local.vrt");
            assert!(matches!(result, Err(Error::InvalidArgument(ref message)) if message.contains("TERRIO_HTTP_FOLLOW_CROSS_ORIGIN")));
        });
    }

    #[test]
    fn resource_refusals_are_not_retried() {
        for error in
            [Error::DecodedLimitExceeded { resource: "VSI file", limit: 8 }, Error::ResourceLimit("document cells exceed budget".into())]
        {
            let result: Result<()> = gdal_fallback("input.tif", Err(error), |_| panic!("limit refusal retried through GDAL"));
            assert!(matches!(result, Err(Error::DecodedLimitExceeded { .. } | Error::ResourceLimit(_))));
        }
    }
    #[test]
    fn allocation_refusals_are_not_retried() {
        let allocation = fallible::filled(usize::MAX, 0u8, "a raster buffer").unwrap_err();
        assert_eq!(allocation.kind(), std::io::ErrorKind::OutOfMemory);
        let result: Result<()> = gdal_fallback("input.tif", Err(allocation.into()), |_| panic!("allocation refusal retried through GDAL"));
        assert!(matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::OutOfMemory));
    }

    #[test]
    fn gdal_resource_refusal_is_not_hidden_by_the_native_error() {
        let native = || Error::Unsupported("no native driver".into());
        let result: Result<()> = gdal_fallback("input", Err(native()), |_| Err(Error::ResourceLimit("GDAL budget".into())));
        assert!(matches!(result, Err(Error::ResourceLimit(_))));
        let result: Result<()> = gdal_fallback("input", Err(native()), |_| Ok(()));
        assert!(result.is_ok());
        let result: Result<()> = gdal_fallback("input", Err(native()), |_| Err(Error::InvalidData("GDAL parse error".into())));
        assert!(matches!(result, Err(Error::Unsupported(_))));
        let result: Result<()> = gdal_fallback("input", Err(native()), |_| Err(Error::InvalidArgument("no layer named missing".into())));
        assert!(matches!(result, Err(Error::Unsupported(_))));
    }

    /// GDAL would send what stands before the bucket to the store.
    #[cfg(feature = "gdal")]
    #[test]
    fn a_user_name_before_a_bucket_is_not_passed_on_to_gdal() {
        for path in
            ["/vsis3/user:FAKE@bucket/a.tif", "/vsis3_streaming/user:FAKE@bucket/a.tif", "NETCDF:\"/vsigs/user:FAKE@bucket/a.nc\":v"]
        {
            for error in [Error::Io(std::io::ErrorKind::NotFound.into()), Error::Unsupported("unknown format".into())] {
                gdal_fallback::<()>(path, Err(error), |_| panic!("{path} was passed on to GDAL")).unwrap_err();
            }
        }
    }

    #[cfg(feature = "zarr")]
    #[test]
    fn zarr_position_refusals_do_not_reopen_through_gdal() {
        let refusals = [
            (r#"ZARR:"/tmp/s.zarr":/a:"#, "Zarr: /tmp/s.zarr/a:: no array of two or more dimensions"),
            (r#"ZARR:"/tmp/s.zarr":/a::1:2"#, "Zarr: /tmp/s.zarr/a::1:2: no array of two or more dimensions"),
            (
                r#"ZARR:"https://example.com/s.zarr":/a:"#,
                "Zarr: https://example.com/s.zarr/a:: no array of two or more dimensions (or no consolidated metadata listing its arrays: name the array)",
            ),
            (r#"ZARR:"/tmp/s.zarr":/a:1:2:0"#, "Zarr: too many positions (3) for the dimensions other than x and y: t (2), z (3)"),
            (r#"ZARR:"/tmp/s.zarr":/a:2"#, "Zarr: position 2 is past the 2 of dimension t"),
        ];
        for (path, message) in refusals {
            let result: Result<()> = gdal_fallback(path, Err(Error::InvalidData(message.into())), |_| {
                panic!("Zarr position refusal retried through GDAL: {path}")
            });
            assert!(matches!(result, Err(Error::InvalidData(ref m)) if m == message), "{path}: {result:?}");
        }
        // Unsupported codecs/dtypes on a positioned array and store/group opens without `:` still fall back.
        let unsupported =
            gdal_fallback(r#"ZARR:"/tmp/s.zarr":/a:1:2"#, Err(Error::Unsupported("Zarr codec 'custom' is not supported".into())), |_| {
                Ok(())
            });
        assert!(unsupported.is_ok());
        let group_open = gdal_fallback(
            r#"ZARR:"/tmp/s.zarr":/group"#,
            Err(Error::InvalidData("Zarr: /tmp/s.zarr/group: no array of two or more dimensions".into())),
            |_| Ok(()),
        );
        assert!(group_open.is_ok());
    }
}

/// Whether a path names a PMTiles or MBTiles archive (not inside a zip archive).
fn is_tile_archive(path: &str) -> bool {
    let loc = vfs::Location::parse(path);
    !matches!(loc, vfs::Location::Zip { .. } | vfs::Location::Subfile { .. }) && crate::tiles::archive_kind(&loc.file_name()).is_some()
}

/// Opens a PMTiles or MBTiles archive, local or remote, in place.
#[cfg_attr(not(feature = "tiles"), allow(unused_variables))]
fn open_tile_archive(path: &str, options: &VectorOpenOptions) -> Result<Dataset> {
    #[cfg(feature = "tiles")]
    return crate::tiles::open_named_dataset(path, options);
    #[cfg(not(feature = "tiles"))]
    Err(Error::disabled("tiles"))
}

pub(crate) fn open_local(path: &str, options: &VectorOpenOptions) -> Result<Dataset> {
    if crate::tiles::archive_kind(path).is_some() {
        return open_tile_archive(path, options);
    }
    #[cfg(feature = "tiles")]
    if let Some(layers) = crate::tiles::open_mvt_local(path, options) {
        return layers.and_then(|layers| {
            let mut layers = select_layers(layers, path, options)?;
            layers.iter_mut().for_each(|layer| options.keep_range(layer));
            Ok(Dataset::Vector(finish_vector(layers, path, VectorDriver::MVT)))
        });
    }
    if !Path::new(path).exists() {
        let shown = vfs::shown_local_path(path);
        return Err(Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("'{shown}' does not exist"))));
    }
    let ext = extension(path).unwrap_or_default();
    // GeoPackages hold vector layers, raster tiles or both: prefer the vector layers.
    if ext == "gpkg" {
        #[cfg(feature = "sqlite")]
        return crate::drivers::gpkg::open(path, options);
        #[cfg(not(feature = "sqlite"))]
        return Err(Error::disabled("sqlite"));
    }
    // The error of the reader of a GeoJSON or GML document that goes on to the `wbvector` fallback
    // below: reported if the fallback cannot read the document either.
    #[cfg_attr(target_family = "wasm", allow(unused_mut))]
    let mut reader_error = None;
    // A file whose name points to no driver is identified by a bounded probe of its root, as a
    // remote response under such a name is (`open_remote_vector_response`); so is `.pbf`, which a
    // query's protocol buffer shares with OpenStreetMap. The probe sees only allowed drivers; with
    // the `gdal` feature, what a reader refuses goes to GDAL from the entry points.
    #[cfg(not(target_family = "wasm"))]
    let pbf =
        VectorDriver::for_extension(path) == Some(VectorDriver::OSM) && ext == "pbf" && !path.to_ascii_lowercase().ends_with(".osm.pbf");
    #[cfg(not(target_family = "wasm"))]
    if (VectorDriver::for_extension(path).is_none() || pbf) && RasterDriver::for_extension(path).is_none() && !Path::new(path).is_dir() {
        let identified = crate::inspection::identify(path, false).ok().flatten();
        let found = identified.as_ref().map(|identified| identified.driver.as_str());
        let driver = found.and_then(|found| match found {
            "ESRIPBF" => Some(VectorDriver::ESRIPBF),
            _ if pbf => None,
            "CityGML" => Some(VectorDriver::CityGML),
            "INTERLIS" => Some(VectorDriver::Interlis),
            "CityJSON" => Some(VectorDriver::CityJSON),
            // Its first bytes show ESRI JSON, but a root `type` further on can say GeoJSON: the JSON
            // reader decides on the whole document.
            "ESRIJSON" => Some(VectorDriver::GeoJSON),
            "GeoJSON" => Some(VectorDriver::GeoJSON),
            "GML" => Some(VectorDriver::GML),
            _ => None,
        });
        if let Some(driver) = driver {
            let result = read_vector_local(path, driver, options);
            // A GeoJSON or GML document its reader refuses goes on to the `wbvector` fallback when
            // that is allowed; GML only under default GML options, which the fallback ignores.
            let to_fallback = (found == Some("GeoJSON") || (found == Some("GML") && options.gml.first_set().is_none()))
                && wbvector_fallback_allowed()
                && result.as_ref().is_err_and(|e| !e.is_resource_refusal() && !crate::drivers::vector::geojson::is_crs_refusal(e));
            match result {
                Err(e) if to_fallback => reader_error = Some(e),
                result => return result.map(Dataset::Vector),
            }
        }
        // Its name also names this driver, which an allow-list may have let it through for: the
        // driver that reads it is the one to judge.
        if pbf {
            crate::formats::check_driver_allowed(VectorDriver::OSM.name(), path, crate::formats::Kind::Vector)?;
        }
    }
    if let Some(driver) = VectorDriver::for_extension(path) {
        return read_vector_local(path, driver, options).map(Dataset::Vector);
    }
    // HEC-RAS geometry and plan files are HDF5 files that hold vector layers: recognized by
    // content before the raster drivers claim them (`open_raster` still reads them as HDF5).
    #[cfg(feature = "hecras")]
    if crate::drivers::hecras::driver::is_hecras(path) {
        return read_vector_local(path, VectorDriver::HECRAS, options).map(Dataset::Vector);
    }
    if RasterDriver::for_extension(path).is_some() || Path::new(path).is_dir() {
        return read_raster_local(path).map(Dataset::Raster);
    }
    // Unknown extension: let the drivers sniff the content.
    let raster = read_raster_local(path);
    if raster.as_ref().is_err_and(Error::is_resource_refusal) {
        return raster.map(Dataset::Raster);
    }
    // GDAL recognizes formats more reliably than the vector library's guess (which reads any
    // SQLite database as a GeoPackage).
    #[cfg(feature = "gdal")]
    if raster.is_err()
        && let Ok(ds) = crate::gdal_backend::open_with(path, options)
    {
        return Ok(ds);
    }
    match raster {
        Ok(r) => Ok(Dataset::Raster(r)),
        Err(raster_err) if !wbvector_fallback_allowed() => Err(unrecognized_local_format_error(path, &raster_err, true)),
        // GeoParquet by its magic number, with terrio's own driver: wbvector is built without it.
        #[cfg(feature = "parquet")]
        Err(_) if has_parquet_magic(path) => {
            crate::formats::check_driver_allowed(VectorDriver::Parquet.name(), path, crate::formats::Kind::Vector)?;
            read_vector_local(path, VectorDriver::Parquet, options).map(Dataset::Vector)
        }
        // A zip archive, found as KMZ: read only if the KMZ driver is allowed, and by that driver,
        // as if it were named `.kmz`, so the layer documents `doc.kml` links to are read too.
        Err(_) if is_wbvector_kmz(path) => {
            crate::formats::check_driver_allowed(VectorDriver::KMZ.name(), path, crate::formats::Kind::Vector)?;
            read_vector_local(path, VectorDriver::KMZ, options).map(Dataset::Vector)
        }
        Err(raster_err) => match detect_fallback_vector_driver(path) {
            Some((driver, resolved_path)) => {
                // Found by its content (an XML element anywhere in its first 4 KiB, a SQLite
                // database as a GeoPackage...): read only if the driver of that format is allowed.
                if let Err(refused) = crate::formats::check_driver_allowed(driver.name(), path, crate::formats::Kind::Vector) {
                    return Err(reader_error.unwrap_or(refused));
                }
                let result = if driver == VectorDriver::GML && reader_error.is_some() {
                    crate::drivers::vector::gml::read_permissive_fallback(&resolved_path).and_then(|layers| {
                        let mut layers = select_layers(layers, &resolved_path, options)?;
                        layers.iter_mut().for_each(|l| options.keep_range(l));
                        Ok(VectorDataset::new(layers, VectorDriver::GML))
                    })
                } else {
                    read_vector_local(&resolved_path, driver, options)
                };
                match result {
                    Ok(ds) => Ok(Dataset::Vector(ds)),
                    Err(e) => Err(reader_error.unwrap_or(e)),
                }
            }
            None => Err(reader_error.unwrap_or_else(|| unrecognized_local_format_error(path, &raster_err, false))),
        },
    }
}

/// Formats the unrecognized-format error for a local path, keeping `raster_err`'s message as it is
/// when it already names `shown` rather than duplicating the path or exposing location credentials.
fn unrecognized_local_format_error(path: &str, raster_err: &Error, with_fallback_hint: bool) -> Error {
    let shown = vfs::shown_local_path(path);
    let message = raster_err.to_string();
    let already_named = message.contains(&format!("'{shown}': format not recognized"));
    // No fallback reads a format that needs a vendor's SDK.
    let with_fallback_hint = with_fallback_hint && crate::formats::vendor_sdk_note(path).is_empty();
    Error::Unsupported(match (with_fallback_hint, already_named) {
        (true, true) => format!("{message}; TERRIO_WBVECTOR_FALLBACK=YES enables content-based vector fallback detection"),
        (true, false) => format!(
            "'{shown}': format not recognized ({message}; TERRIO_WBVECTOR_FALLBACK=YES enables content-based vector fallback detection)"
        ),
        (false, true) => message,
        (false, false) => format!("'{shown}': format not recognized ({message})"),
    })
}

/// Sniffs a local file with an unrecognized extension for the vector formats that
/// `TERRIO_WBVECTOR_FALLBACK=YES` detects by content (FlatGeobuf, GeoPackage/SQLite, Shapefile,
/// KML, GPX, GML, MapInfo MIF, GeoJSON, TopoJSON, or an extensionless shapefile base path).
fn detect_fallback_vector_driver(path: &str) -> Option<(VectorDriver, String)> {
    use std::io::Read;
    let p = Path::new(path);
    if p.extension().is_none() {
        let shp = p.with_extension("shp");
        if shp.exists() {
            return Some((VectorDriver::Shapefile, shp.to_string_lossy().into_owned()));
        }
    }
    if !p.is_file() {
        return None;
    }
    let mut f = std::fs::File::open(p).ok()?;
    let mut buf = vec![0u8; 4096];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.len() >= 8 && buf[..3] == *b"fgb" && buf[4..7] == *b"fgb" {
        return Some((VectorDriver::FlatGeobuf, path.to_string()));
    }
    if buf.starts_with(b"SQLite format 3\0") {
        return Some((VectorDriver::GPKG, path.to_string()));
    }
    if buf.len() >= 4 && buf[..4] == [0x00, 0x00, 0x27, 0x0A] {
        return Some((VectorDriver::Shapefile, path.to_string()));
    }
    let txt = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    if txt.contains("<kml") {
        return Some((VectorDriver::KML, path.to_string()));
    }
    if txt.contains("<gpx") {
        return Some((VectorDriver::GPX, path.to_string()));
    }
    if txt.contains("<gml") || txt.contains("opengis.net/gml") {
        return Some((VectorDriver::GML, path.to_string()));
    }
    let trimmed = txt.trim_start();
    if trimmed.starts_with("version") && (trimmed.contains("columns") || trimmed.contains("\ndata")) {
        return Some((VectorDriver::MapInfo, path.to_string()));
    }
    if trimmed.starts_with('{') && trimmed.contains("\"type\"") {
        if trimmed.contains("\"topology\"") {
            return Some((VectorDriver::TopoJSON, path.to_string()));
        }
        const GEOJSON_TYPES: &[&str] = &[
            "\"featurecollection\"",
            "\"feature\"",
            "\"point\"",
            "\"linestring\"",
            "\"polygon\"",
            "\"multipoint\"",
            "\"multilinestring\"",
            "\"multipolygon\"",
            "\"geometrycollection\"",
        ];
        if GEOJSON_TYPES.iter().any(|t| trimmed.contains(t)) {
            return Some((VectorDriver::GeoJSON, path.to_string()));
        }
    }
    None
}

/// The dataset of a layer read by the optional fallback: the range of features `options` asks
/// for (`skip_features`, `max_features`), as a driver's read keeps it, and the driver of the format
/// the fallback found.
#[cfg(test)]
fn wbvector_dataset(mut layer: Layer, path: &str, options: &VectorOpenOptions, driver: VectorDriver) -> Result<Dataset> {
    // The optional reader does not assign GeoJSON's default. Keep its established behavior
    // here, without overwriting an explicit null CRS returned by the native JSON readers.
    if driver == VectorDriver::GeoJSON && layer.crs_epsg().is_none() && layer.crs_wkt().is_none() {
        layer.set_crs_epsg(Some(4326));
    }
    let mut layers = select_layers(vec![layer], path, options)?;
    layers.iter_mut().for_each(|l| options.keep_range(l));
    Ok(Dataset::Vector(finish_vector(layers, path, driver)))
}

/// Whether the `wbvector` fallback reads a file as KMZ: a zip archive, whatever its name (a zip
/// archive is never XML, even named `.xml`), unless it is a path without an extension beside a
/// `.shp` file, which `wbvector` reads as that shapefile.
fn is_wbvector_kmz(path: &str) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    let zip = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"PK\x03\x04";
    let path = Path::new(path);
    zip && !(path.extension().is_none() && path.with_extension("shp").exists())
}

/// Whether a file starts with Parquet's magic number.
#[cfg(feature = "parquet")]
fn has_parquet_magic(path: &str) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"PAR1"
}

/// Whether a raster that neither its extension nor terrio's own drivers recognise may be handed
/// to `wbraster`'s format detection: only with the option `TERRIO_WBRASTER_FALLBACK=YES` (see
/// [`crate::config`]). Unknown files fail closed otherwise, as with a driver allow-list: the
/// detection reaches formats no allow-list names (CSF `.map` rasters by content, Esri binary
/// grids, Zarr stores terrio's driver declines) through decoders with known advisories (`ruzstd`
/// 0.8, RUSTSEC-2026-0344).
fn wbraster_fallback_allowed() -> bool {
    option_enabled("TERRIO_WBRASTER_FALLBACK")
}

/// Whether a file that neither its extension nor terrio's own drivers recognise, raster or
/// vector, may be handed to `wbvector`'s format detection: only with the option
/// `TERRIO_WBVECTOR_FALLBACK=YES`, as for `wbraster`'s ([`wbraster_fallback_allowed`]). The
/// detection reads content no allow-list names: zip archives as KMZ (with terrio's KMZ driver),
/// SQLite databases as GeoPackages, FlatGeobuf, GeoParquet, GML, GPX, KML.
fn wbvector_fallback_allowed() -> bool {
    option_enabled("TERRIO_WBVECTOR_FALLBACK")
}

/// Whether the option `key` is `YES` (or `TRUE`, `ON`, `1`), see [`crate::config`].
fn option_enabled(key: &str) -> bool {
    crate::config::get(key).is_some_and(|v| crate::config::is_yes(v.trim()))
}

fn read_legacy_raster(path: &str, driver: RasterDriver, fallback_ascii: bool) -> Result<(Raster, Option<bool>)> {
    match driver {
        RasterDriver::AIG => crate::drivers::aig::read_with_nodata(path).map(|(r, h)| (r, Some(h))).map_err(Into::into),
        RasterDriver::GRASSASCIIGrid => crate::drivers::grass_ascii::read_with_nodata(path).map(|(r, h)| (r, Some(h))).map_err(Into::into),
        RasterDriver::PCRaster => crate::drivers::pcraster::read(path).map(|r| (r, None)).map_err(Into::into),
        RasterDriver::DTED => crate::drivers::dted::read(path).map(|r| (r, None)).map_err(Into::into),
        RasterDriver::GSBG => crate::drivers::surfer_legacy::read(path).map(|r| (r, None)),
        RasterDriver::AAIGrid if fallback_ascii => {
            crate::drivers::esri_ascii_legacy::read_with_nodata(path).map(|(r, h)| (r, Some(h))).map_err(Into::into)
        }
        _ => {
            let shown = vfs::shown_local_path(path);
            Err(Error::Unsupported(format!("'{shown}': no {} reader in this build", driver.name())))
        }
    }
}

fn read_raster_local(path: &str) -> Result<RasterDataset> {
    if is_vrt_location(path) {
        return crate::ops::vrt::read_vrt(path);
    }
    if let Some(result) = crate::drivers::read(path) {
        return result;
    }
    if RasterDriver::for_extension(path) == Some(RasterDriver::GTiff) {
        return crate::geotiff::read_geotiff(Path::new(path));
    }
    let unrecognized = || {
        let (shown, note) = (vfs::shown_local_path(path), crate::formats::vendor_sdk_note(path));
        Error::Unsupported(format!("'{shown}': format not recognized by terrio's drivers{note}"))
    };
    let ((raster, declared), driver) = match RasterDriver::for_extension(path) {
        Some(driver)
            if matches!(
                driver,
                RasterDriver::AIG | RasterDriver::GRASSASCIIGrid | RasterDriver::PCRaster | RasterDriver::DTED | RasterDriver::GSBG
            ) =>
        {
            crate::drivers::declared_header::check_fallback(Path::new(path), driver)?;
            (read_legacy_raster(path, driver, false)?, driver)
        }
        Some(driver) => {
            let shown = vfs::shown_local_path(path);
            return Err(Error::Unsupported(format!("'{shown}': no {} reader in this build", driver.name())));
        }
        None if wbraster_fallback_allowed() => {
            let driver = crate::drivers::declared_header::detect_legacy(path)?.ok_or_else(|| {
                if !crate::formats::vendor_sdk_note(path).is_empty() {
                    return unrecognized();
                }
                crate::raster::RasterError::UnknownFormat(format!(".{}", crate::formats::extension(path).unwrap_or_default())).into()
            })?;
            // Found by its content or the files beside it: read only if its driver is allowed.
            crate::drivers::check_recognised(driver, path)?;
            crate::drivers::declared_header::check_fallback(Path::new(path), driver)?;
            (read_legacy_raster(path, driver, true)?, driver)
        }
        None => return Err(unrecognized()),
    };
    let mut ds = crate::drivers::nodata::finish(path, driver, raster, declared);
    crate::drivers::nodata::apply_pam(path, &mut ds);
    Ok(ds)
}

fn read_vector_local(path: &str, driver: VectorDriver, options: &VectorOpenOptions) -> Result<VectorDataset> {
    // A GML feature collection is read a feature at a time, rather than as a document tree many
    // times its size; CityGML models and documents the stream does not take are read whole.
    if driver == VectorDriver::GML
        && let Some(layers) = read_gml_stream(path, options).map_err(|e| crate::drivers::vector::gml::keep_native(e, &options.gml))?
    {
        return Ok(finish_vector(layers, path, driver));
    }
    // A GeoJSON FeatureCollection is read from the file too. Its root type tells it from CityJSON and
    // ESRI JSON; any other document is read whole below, which also reports the errors.
    if driver == VectorDriver::GeoJSON
        && crate::formats::check_driver_allowed(driver.name(), path, crate::formats::Kind::Vector).is_ok()
        && let Some(layer) = crate::drivers::vector::geojson::read_collection(path)?
    {
        let mut layers = select_layers(crate::drivers::vector::keep_in_filter(vec![layer], driver, options), path, options)?;
        layers.iter_mut().for_each(|l| options.keep_range(l));
        return Ok(finish_vector(layers, path, driver));
    }
    // `.json` is shared with GeoJSON. The root type may follow megabytes of vertices or
    // CityObjects, beyond the bounded identifier. These formats already require a whole
    // document read; inspect those same bytes rather than opening the file twice.
    let (driver, preloaded) = if matches!(driver, VectorDriver::GeoJSON | VectorDriver::GML) {
        let bytes =
            if driver == VectorDriver::GML { crate::drivers::vector::citygml::read_path_bytes(path, true)? } else { std::fs::read(path)? };
        let text = if driver == VectorDriver::GeoJSON {
            Some(std::str::from_utf8(&bytes).map_err(|e| Error::InvalidData(format!("JSON input is not UTF-8: {e}")))?)
        } else {
            None
        };
        let city = text.is_some_and(|text| {
            crate::inspection::root_json_type(text.trim_start_matches('\u{feff}').trim_start()).as_deref() == Some("CityJSON")
        });
        let driver = if city {
            VectorDriver::CityJSON
        } else if driver == VectorDriver::GML && crate::drivers::vector::citygml::looks_like(&bytes) {
            VectorDriver::CityGML
        } else if matches!(crate::formats::extension(path).as_deref(), Some("json") | None)
            && text.is_some_and(crate::drivers::vector::esrijson::is_esrijson_document)
        {
            VectorDriver::ESRIJSON
        } else {
            driver
        };
        crate::formats::check_driver_allowed(driver.name(), path, crate::formats::Kind::Vector)?;
        (driver, Some(bytes))
    } else {
        (driver, None)
    };
    driver.ensure_built()?;
    #[cfg(feature = "sqlite")]
    if driver == VectorDriver::GPKG {
        let layers = crate::drivers::vector::gpkg_read::read(path, options)?;
        return Ok(finish_vector(layers, path, driver));
    }
    if matches!(driver, VectorDriver::KML | VectorDriver::KMZ) {
        let (layers, style_table) = match preloaded {
            Some(bytes) => crate::drivers::vector::read_kml_bytes(bytes, path, driver)?,
            None if driver == VectorDriver::KML => crate::drivers::vector::kml::read_styled(path)?,
            None => crate::drivers::vector::kml::read_kmz_styled(path)?,
        };
        let mut layers = select_layers(layers, path, options)?;
        layers.iter_mut().for_each(|l| options.keep_range(l));
        return Ok(VectorDataset { style_table, ..finish_vector(layers, path, driver) });
    }
    let native = match preloaded {
        Some(bytes) if driver == VectorDriver::GML => {
            let layers = crate::drivers::vector::gml::parse_path_bytes(&bytes, path, &options.gml)
                .map_err(|e| crate::drivers::vector::gml::keep_native(e, &options.gml))?;
            Some(crate::drivers::vector::keep_in_filter(layers, driver, options))
        }
        Some(bytes) => crate::drivers::vector::read_bytes(bytes, path, driver, options)?,
        None => crate::drivers::vector::read(path, driver, options)?,
    };
    let mut layers = if let Some(layers) = native {
        select_layers(layers, path, options)?
    } else {
        return Err(Error::Unsupported(format!("the {} driver cannot read", driver.name())));
    };
    // Shapefile reads apply their range directly; other drivers keep the range here.
    if driver != VectorDriver::Shapefile {
        layers.iter_mut().for_each(|l| options.keep_range(l));
    }
    Ok(finish_vector(layers, path, driver))
}

/// The layers of a local GML file [`crate::drivers::vector::gml::open_stream`] reads as streams,
/// those `options` selects, with their range kept; `None` when the file is read whole.
fn read_gml_stream(path: &str, options: &VectorOpenOptions) -> Result<Option<Vec<Layer>>> {
    let Some(streams) = gml_streams(path, options)? else { return Ok(None) };
    let mut layers = Vec::new();
    for mut stream in streams {
        let mut layer = stream.layer;
        loop {
            let features = stream.features.next_features(4096, 8 << 20)?;
            if features.is_empty() {
                break;
            }
            layer.features.extend(features);
        }
        // Filter, then keep the range, before the next layer is read, so a layer's discarded
        // features are released before the next one is held.
        let mut kept = crate::drivers::vector::keep_in_filter(vec![layer], VectorDriver::GML, options);
        kept.iter_mut().for_each(|l| options.keep_range(l));
        layers.extend(kept);
    }
    Ok(Some(layers))
}

/// The layers of a local GML file opened as streams, those `options` selects; `None` when the
/// file is read whole (see [`crate::drivers::vector::gml::open_stream`]).
pub(crate) fn gml_streams(path: &str, options: &VectorOpenOptions) -> Result<Option<Vec<crate::drivers::vector::gml::GmlLayerStream>>> {
    let Some(streams) = crate::drivers::vector::gml::open_stream(path, &options.gml)? else { return Ok(None) };
    let names: Vec<&str> = streams.iter().map(|s| s.layer.name.as_str()).collect();
    let selected = layer_selection(&options.layers, &names, Some(path), false)?;
    Ok(Some(streams.into_iter().zip(selected).filter_map(|(stream, keep)| keep.then_some(stream)).collect()))
}

/// A vector dataset of layers a driver read, normalized.
pub(crate) fn finish_vector(layers: Vec<Layer>, path: &str, driver: VectorDriver) -> VectorDataset {
    let layers = layers.into_iter().map(|l| fix_layer(l, path, driver)).collect();
    VectorDataset::new(layers, driver)
}

/// Keeps the layers `options` asks for (all when it names none).
pub(crate) fn select_layers(layers: Vec<Layer>, path: &str, options: &VectorOpenOptions) -> Result<Vec<Layer>> {
    let names: Vec<&str> = layers.iter().map(|l| l.name.as_str()).collect();
    let selected = layer_selection(&options.layers, &names, Some(path), false)?;
    Ok(layers.into_iter().zip(selected).filter_map(|(layer, keep)| keep.then_some(layer)).collect())
}

/// Selects from the complete source inventory before features are read. Empty requests keep
/// all layers; a single layer also answers to the source file's stem, without being renamed.
/// Missing requests use one diagnostic across readers and operations. Unlike GDAL 3.13.3,
/// Terrio also accepts this file-stem alias. SQLite table lookup remains case-insensitive.
pub(crate) fn layer_selection(requested: &[String], available: &[&str], path: Option<&str>, ignore_case: bool) -> Result<Vec<bool>> {
    // A remote file's name, as a download names it: without its query or fragment (a signed query may
    // hold a `/`). A location with no file name (a trailing `/`) keeps the path.
    let name = path.map(|p| {
        let location = crate::vfs::Location::parse(p);
        match location.file_name() {
            n if !location.is_local_backed() && !n.is_empty() => n,
            _ => p.to_string(),
        }
    });
    let stem = name.as_deref().and_then(|p| Path::new(p).file_stem()).and_then(|s| s.to_str()).filter(|s| !s.is_empty());
    let matches = |layer: &str, name: &str| {
        layer == name || (ignore_case && layer.eq_ignore_ascii_case(name)) || (available.len() == 1 && stem == Some(name))
    };
    if let Some(missing) = requested.iter().find(|n| !available.iter().any(|l| matches(l, n))) {
        return Err(Error::InvalidArgument(format!("no layer named {missing} (layers: {})", available.join(", "))));
    }
    let selected: Vec<bool> = available.iter().map(|l| requested.is_empty() || requested.iter().any(|n| matches(l, n))).collect();
    // The list types recorded for the layers left out are not those of the layers kept, which a
    // dataset of one layer would otherwise take (see `VectorDataset::with_list_types`).
    let kept = |name: &str| available.iter().zip(&selected).any(|(l, keep)| *keep && *l == name);
    let dropped: Vec<String> =
        available.iter().zip(&selected).filter(|(l, keep)| !**keep && !kept(l)).map(|(l, _)| l.to_string()).collect();
    crate::drivers::vector::geojson::forget_list_types(&dropped);
    Ok(selected)
}

/// Normalizes what drivers leave inconsistent: the layer name and the CRS of formats that are
/// WGS 84 by definition.
pub(crate) fn fix_layer(mut layer: Layer, path: &str, driver: VectorDriver) -> Layer {
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    // A GeoPackage table or a worksheet may be named "layer"; other drivers use it as a placeholder.
    if layer.name.is_empty() || (layer.name == "layer" && !matches!(driver, VectorDriver::GPKG | VectorDriver::XLSX)) {
        layer.name = stem.to_string();
    }
    // Re-identify the EPSG code of stored WKT (such as a shapefile's ESRI .prj) the way GDAL does,
    // unless the WKT is the registry's own definition of the code the layer has.
    let registry = layer.crs_epsg().and_then(|code| crate::raster::CrsInfo::from_epsg(code).wkt);
    // HEC-RAS layers keep the stored projection text without an EPSG code: the engine never
    // asserts one, and the CRS of a hydraulic model is not re-identified.
    if driver != VectorDriver::HECRAS
        // The file's text, which ends at its first NUL as GDAL reads it.
        && let Some(wkt) = layer.crs_wkt().map(|w| terrio_crs::until_nul(w).to_string())
        && registry.as_deref() != Some(wkt.as_str())
        && let Some(code) = crate::crs::identify_epsg(&wkt)
    {
        layer.set_crs_epsg(Some(code));
    }
    let wgs84_by_definition = matches!(driver, VectorDriver::KML | VectorDriver::KMZ | VectorDriver::GPX);
    if wgs84_by_definition && layer.crs_epsg().is_none() && layer.crs_wkt().is_none() {
        layer.set_crs_epsg(Some(4326));
    }
    layer
}

/// Options for writing rasters.
#[derive(Debug, Clone, Default)]
pub struct RasterWriteOptions {
    /// The output format. By default, chosen from the output path's extension.
    pub driver: Option<RasterDriver>,
    /// GeoTIFF/COG compression: `NONE`, `LZW`, `DEFLATE`, `ZSTD`, `PACKBITS`, `JPEG`, `WEBP`. GeoTIFFs
    /// default to `NONE`, COGs to `LZW`, as in GDAL. Zarr: `NONE`, `ZLIB` (v2), `GZIP`, `ZSTD`.
    /// GeoPackage tiles of Byte rasters: `PNG` (the default) or `JPEG`.
    pub compression: Option<String>,
    /// Write GeoTIFF tiles of this size (COG tiles default to 512).
    pub tile_size: Option<u32>,
    /// Force BigTIFF (GeoTIFF and COG), whatever the `BIGTIFF` creation option says: the same as
    /// `BIGTIFF=YES` (see [`RasterWriteOptions::bigtiff_policy`]).
    pub bigtiff: bool,
    /// Format-specific creation options, as GDAL names them (`KEY`, `VALUE`): Zarr
    /// `FORMAT=ZARR_V2|ZARR_V3`, `COMPRESS=NONE|GZIP|ZSTD` (and `ZLIB`, alias `DEFLATE`, in v2);
    /// netCDF `FORMAT=NC|NC2|NC5`; GeoTIFF `TILED=YES`,
    /// `BLOCKXSIZE`, `BLOCKYSIZE`, `INTERLEAVE=PIXEL|BAND`, `PHOTOMETRIC=MINISBLACK|RGB|PALETTE`,
    /// `ALPHA=YES`, `BIGTIFF=YES|NO|IF_NEEDED|IF_SAFER` ([`BigTiffPolicy`]), `COMPRESS`, and
    /// terrio's `GEOREFERENCED=NO` (no geotransform).
    pub creation_options: Vec<(String, String)>,
    /// Descriptive metadata of each band (GeoTIFF: written to the `GDAL_METADATA` tag).
    pub band_metadata: Vec<BandMetadata>,
    /// A color table for a single-band Byte or UInt16 GeoTIFF: `(red, green, blue, alpha)`
    /// entries from index 0. Empty for none.
    pub color_table: Vec<[u8; 4]>,
    /// GeoTIFF overviews to build, as decimation factors such as `[2, 4, 8]`.
    pub overviews: Vec<usize>,
    /// GeoTIFF or COG overviews written as they are, from the largest: as GDAL's COG driver writes
    /// a source's existing overviews (`OVERVIEWS=AUTO` or `FORCE_USE_EXISTING`), and its GTiff
    /// driver with `COPY_SRC_OVERVIEWS=YES`, without a source file to hold them. Only their
    /// pixels are read: each has the raster's bands and data type, and is smaller than the level
    /// before it (no larger in either dimension), as `gdaladdo`'s `ceil(n / factor)` sizes and
    /// the COG driver's halved ones are. Neither overview factors ([`Self::overviews`]) nor a
    /// resampling apply to them; a COG with `OVERVIEWS=IGNORE_EXISTING` or `NONE` refuses them.
    /// They are written whole, not in rows, and only by the GeoTIFF and COG writers.
    pub overview_data: Vec<std::sync::Arc<Raster>>,
    /// Dataset metadata items (GDAL's default domain) set over the raster's own, as
    /// `gdal_translate -mo` sets them: GeoTIFF and COG store them in the `GDAL_METADATA` tag (an
    /// `AREA_OR_POINT` item sets the raster type). For duplicate keys, the last explicit value
    /// wins. Other formats refuse them.
    pub metadata: Vec<(String, String)>,
    /// The overview resampling, as GDAL names it: `nearest`, `average`, `rms`, `bilinear`,
    /// `cubic`, `cubicspline`, `lanczos` or `mode` (and terrio's `min` and `max` for GeoTIFF
    /// overviews). GeoTIFF overviews default to `nearest`; COGs to GDAL's COG driver's default,
    /// `cubic` (`nearest` for paletted rasters), and also take the `OVERVIEW_RESAMPLING` and
    /// `RESAMPLING` creation options, which come first.
    ///
    /// terrio's `area_matched` (and `area_matched_mode` for categorical rasters), which GDAL
    /// 3.12 and 3.13 do not have, builds GeoTIFF and COG overviews of GDAL's sizes whose valid
    /// cells cover the valid area of the full-resolution image (to the nearest cell) rather than
    /// growing it at every level as `average` does: the cells covering the most valid pixels
    /// are kept and hold their mean (or mode). It needs one shared nodata value across all bands;
    /// per-dataset masks, alpha and complex bands, distinct per-band nodata, copied source
    /// overviews and row-streamed COG writes are refused. Each band's metadata records:
    /// `OVERVIEW_AREA_RATIOS` (per level, nominal area kept over the valid full-resolution area,
    /// comma-separated) and `OVERVIEW_BASE_VALID_PIXELS` (the valid full-resolution pixels),
    /// default-domain items that GDAL's COG and GTiff drivers copy along with the band.
    pub overview_resampling: Option<String>,
    /// The geotransform to write in place of the raster's own: a rotated or south-up one, which
    /// GeoTIFFs store in a `ModelTransformationTag`, as GDAL writes them.
    /// [`write_raster_dataset`] sets it from [`RasterDataset::affine`].
    pub geo_transform: Option<[f64; 6]>,
    /// Ground control points to georeference the raster with instead of a geotransform (GeoTIFF:
    /// tie points), in the raster's CRS.
    pub gcps: Vec<Gcp>,
    /// A validity mask of the whole raster, `cols * rows` values row by row, 0 for invalid
    /// pixels: GeoTIFFs store it as GDAL's internal mask (a 1-bit transparency mask image).
    pub mask: Option<Vec<u8>>,
    /// Rational polynomial coefficients, the 92 values of the GeoTIFF `RPCCoefficientTag` in its
    /// order (error bias and random error, offsets, scales, then the line numerator and
    /// denominator, sample numerator and denominator coefficients). Empty for none.
    pub rpc: Vec<f64>,
    /// The block size `(width, height)` of the raster written, when it is read by blocks: GDAL's
    /// COG driver computes overviews in blocks of that size when it is square (a power of two
    /// from 64 to 4096), of 128 otherwise, and the blocks set how its kernels round. Set by
    /// [`crate::LazyRaster::write`] (the source's block), by the Python `convert`, and by
    /// `translate_lazy_to_file`, which leaves it unset where `gdal_translate`'s virtual dataset
    /// does not keep the source's blocks (a resized output, or a window that does not start on a
    /// block) and takes an overview level's blocks when `-ovr` reads that level alone.
    pub source_block_size: Option<(usize, usize)>,
    /// Keep an existing `{path}.msk`, `{path}.ovr` or `{path}.msk.ovr` sidecar when overwriting a
    /// local GeoTIFF or COG.
    ///
    /// By default, overwriting an existing local GeoTIFF or COG removes `{path}.msk`, `{path}.ovr`
    /// and `{path}.msk.ovr` once the new file is in place, matching GDAL 3.13.3 so the old external
    /// mask and overviews do not stand for the new pixels. Set this (or call
    /// [`Self::keep_source_mask`] / [`crate::LazyRaster::keep_source_mask`]) when `{path}.msk`,
    /// `{path}.ovr` or `{path}.msk.ovr` is itself one of the inputs so a write does not delete its
    /// own source.
    pub keep_mask_sidecar: bool,
}

/// Sidecar extensions removed when a local GeoTIFF or COG overwrites an existing file.
pub(crate) const STALE_SIDECARS: [&str; 3] = ["msk", "ovr", "msk.ovr"];

impl RasterWriteOptions {
    /// Sets [`Self::keep_mask_sidecar`] when `{output}.msk`, `{output}.ovr` or `{output}.msk.ovr`
    /// is one of `sources` (including when reached through a VRT, symlink or hard link), so
    /// overwriting `output` does not delete its own input.
    pub fn keep_source_mask<S: AsRef<str>>(&mut self, output: &str, sources: &[S]) {
        if self.keep_mask_sidecar {
            return;
        }
        let sidecars: Vec<_> =
            STALE_SIDECARS.iter().map(|e| format!("{output}.{e}")).filter(|s| std::fs::symlink_metadata(s).is_ok()).collect();
        if sidecars.is_empty() {
            return;
        }
        for source in sources {
            let Ok(paths) = crate::ops::vrt::source_primary_input_paths(source.as_ref()) else {
                continue;
            };
            if sidecars.iter().any(|s| crate::ops::strips::overwrites(s, &paths)) {
                self.keep_mask_sidecar = true;
                return;
            }
        }
    }
}

/// Whether a GeoTIFF or COG is written as a BigTIFF: GDAL's `BIGTIFF` creation option, which
/// [`RasterWriteOptions::bigtiff_policy`] reads.
///
/// GDAL (3.13) decides from the image's uncompressed size, the bands' samples of its padded
/// tiles (or of its rows, in strips), and terrio makes the same choice. terrio also writes a
/// BigTIFF where a classic TIFF would not hold the file: with [`BigTiffPolicy::IfNeeded`] or
/// [`BigTiffPolicy::IfSafer`] when its compressed size is known (an in-memory raster or a COG) or
/// estimated to exceed 4 GiB, where GDAL writes a classic TIFF and fails once it does. Rows
/// written as they come are estimated before they are: compressed, a quarter more than the
/// samples; uncompressed, the padded chunks and a quarter of the mask's, if it has one; both with
/// the chunks' offsets and byte counts.
///
/// Given `BIGTIFF` more than once, the last value counts, as for terrio's other creation options
/// (GDAL takes the first).
///
/// ```
/// use terrio::BigTiffPolicy;
///
/// assert_eq!("if_safer".parse::<BigTiffPolicy>()?, BigTiffPolicy::IfSafer);
/// assert_eq!(BigTiffPolicy::default().to_string(), "IF_NEEDED");
/// # Ok::<(), terrio::Error>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BigTiffPolicy {
    /// `IF_NEEDED`, the default: a BigTIFF when an uncompressed image exceeds 4.2 GB
    /// (4,200,000,000 bytes), or the file would exceed 4 GiB.
    #[default]
    IfNeeded,
    /// `IF_SAFER`: a BigTIFF when the uncompressed image, compressed or not, exceeds 2 GB
    /// (2,000,000,000 bytes), or the file would exceed 4 GiB.
    IfSafer,
    /// `YES` (or `TRUE`, `ON`, `1`): always a BigTIFF.
    Yes,
    /// `NO` (or `FALSE`, `OFF`, `0`): always a classic TIFF. Writing fails, as in GDAL, before any
    /// pixel is written when an uncompressed image exceeds 4.2 GB, and otherwise once the file
    /// would exceed 4 GiB.
    No,
}

impl BigTiffPolicy {
    /// The policy of a `BIGTIFF` value, case-insensitive; `None` for other values (which GDAL
    /// warns about and reads as `YES`, unless they mean no).
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Some(match value.to_ascii_uppercase().as_str() {
            "IF_NEEDED" => Self::IfNeeded,
            "IF_SAFER" => Self::IfSafer,
            _ => {
                if crate::config::parse_bool(value)? {
                    Self::Yes
                } else {
                    Self::No
                }
            }
        })
    }

    /// The option's value, as GDAL names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IfNeeded => "IF_NEEDED",
            Self::IfSafer => "IF_SAFER",
            Self::Yes => "YES",
            Self::No => "NO",
        }
    }
}

impl std::str::FromStr for BigTiffPolicy {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s).ok_or_else(|| Error::InvalidArgument(format!("invalid BIGTIFF '{s}' (YES, NO, IF_NEEDED or IF_SAFER)")))
    }
}

impl std::fmt::Display for BigTiffPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A ground control point: a pixel position and its georeferenced coordinates, as GDAL's
/// `GDAL_GCP`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gcp {
    /// An identifier.
    pub id: String,
    /// A description.
    pub info: String,
    /// The column, from the image's left edge (0.5 is the first pixel's centre).
    pub pixel: f64,
    /// The row, from the image's top edge.
    pub line: f64,
    /// The georeferenced X (easting or longitude).
    pub x: f64,
    /// The georeferenced Y (northing or latitude).
    pub y: f64,
    /// The elevation.
    pub z: f64,
}

/// The descriptive metadata of a band, as GDAL keeps it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BandMetadata {
    /// The band's description.
    pub description: Option<String>,
    /// The scale applied to pixel values to get physical values.
    pub scale: Option<f64>,
    /// The offset added to scaled pixel values.
    pub offset: Option<f64>,
    /// The unit of the physical values, such as `m`.
    pub unit: Option<String>,
    /// The color interpretation, as GDAL names it: `Gray`, `Red`, `Alpha`, `Palette`...
    pub color_interp: Option<String>,
    /// A stored JPEG 2000 colour association (T.800 I.5.3.6), when present. This preserves
    /// the Y component of grayscale datasets whose bands all report `Gray` in GDAL.
    /// A caller changing colour roles should leave this unset to choose their association anew.
    pub color_association: Option<u16>,
    /// Metadata items (GDAL's band metadata, default domain).
    pub items: Vec<(String, String)>,
    /// The band's color table, `(red, green, blue, alpha)` entries from index 0 (as GDAL's
    /// `GetColorTable`); empty when the band has none.
    pub color_table: Vec<[u8; 4]>,
    /// Category names of a classified band, indexed from 0 (as GDAL's `GetCategoryNames`).
    pub categories: Vec<String>,
    /// The band's raster attribute table (as GDAL's `GetDefaultRAT`), when present.
    pub rat: Option<crate::RasterAttributeTable>,
}

/// The ground control points of a GeoTIFF (local, remote or in an archive), as GDAL reads them:
/// tie points without a pixel scale or transformation matrix, in the file's CRS. Empty for
/// rasters georeferenced by a geotransform, and for other formats.
pub fn read_gcps(path: &str) -> Result<Vec<Gcp>> {
    #[cfg(remote)]
    if let Some(remote) = crate::geotiff::read_remote_geo_tags(path)? {
        return Ok(remote.tags.map(|t| t.gcps).unwrap_or_default());
    }
    let local = vfs::resolve(path)?;
    crate::geotiff::check_tiff_allowed(local.path(), path)?;
    Ok(crate::geotiff::read_geo_tags(local.path()).map(|t| t.gcps).unwrap_or_default())
}

/// Writes a raster, declaring its nodata value.
pub fn write_raster(raster: &Raster, path: &str, options: &RasterWriteOptions) -> Result<()> {
    let nodata = WriteNodata { float: Some(raster.nodata), integer: None, bands: &[], sidecar: None, sidecar_integer: None };
    write_raster_with_nodata(raster, nodata, false, path, options)
}

/// Writes a raster dataset, declaring a nodata value only when the dataset has one.
///
/// Input pixels must be band-major, each band row-major. The native GTiff writer packs these
/// into pixel-interleaved storage by default (`INTERLEAVE=PIXEL`, `PlanarConfiguration=1`).
/// Set `INTERLEAVE=BAND` in [`RasterWriteOptions::creation_options`] for separate planes in
/// multiband rasters (`PlanarConfiguration=2`); single-band output uses `PlanarConfiguration=1`
/// with either option. This does not change the required input buffer layout.
///
/// ```no_run
/// use terrio::formats::RasterDriver;
///
/// let dem = terrio::open_raster("dem.tif")?;
/// // The format from the extension, or given explicitly with creation options.
/// terrio::write_raster_dataset(&dem, "dem.asc", &Default::default())?;
/// let options = terrio::RasterWriteOptions {
///     driver: Some(RasterDriver::Zarr),
///     compression: Some("ZSTD".into()),
///     creation_options: vec![("FORMAT".into(), "ZARR_V3".into())],
///     ..Default::default()
/// };
/// terrio::write_raster_dataset(&dem, "dem.zarr", &options)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn write_raster_dataset(ds: &RasterDataset, path: &str, options: &RasterWriteOptions) -> Result<()> {
    // PHOTOMETRIC=RGB and ALPHA=YES, as GDAL's CreateCopy takes them from the source bands.
    let derived = color_options(ds, path, options);
    let options = derived.as_ref().unwrap_or(options);
    let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
    let options = options.inherited_from(ds, driver);
    let pam = needs_nodata_pam(ds) && matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog));
    let tag = if matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog)) { tiff_nodata(ds) } else { ds.nodata() };
    let int_tag =
        if matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog)) { tiff_integer_nodata(ds) } else { ds.integer_nodata() };
    let values = if ds.band_nodata.is_empty() { vec![ds.nodata(); ds.raster.bands] } else { ds.band_nodata.clone() };
    let int_values: Vec<Option<i128>> = (1..=ds.raster.bands).map(|band| ds.band_integer_nodata(band)).collect();
    let resolved_band_nodata = ds.resolved_band_nodata();
    let tiff = matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog));
    let has_categories = options.band_metadata.iter().any(|b| !b.categories.is_empty());
    let band1_ct = if tiff { tiff_pam_band1_color_table(ds, &options) } else { None };
    if tiff && (pam || has_categories || band1_ct.is_some()) {
        refuse_remote_sidecar(path)?;
    }
    let mut aux = std::ffi::OsString::from(path);
    aux.push(".aux.xml");
    let aux_exists = tiff && crate::memfs::exists(Path::new(&aux));
    let sparse_sidecar = (pam || aux_exists).then_some(values.as_slice());
    let sparse_sidecar_integer = (pam || aux_exists).then_some(int_values.as_slice());
    // A GeoTIFF or COG written over a file replaces its `.aux.xml` sidecar too (GDAL deletes it);
    // one beside no file is kept and updated.
    let replacing = tiff && Path::new(path).exists();
    // Over a file, it is written to a temporary file beside it and renamed over it with the
    // sidecar, so that a write that fails leaves both (see `gtiff_update::stage_existing`).
    let staged = if tiff { crate::drivers::gtiff_update::stage_existing(path)? } else { None };
    if let Some(staged) = staged {
        // The temporary name tells no format.
        let options = RasterWriteOptions { driver, ..options };
        let temporary = staged.path().to_str().unwrap_or(path);
        let write_nd = WriteNodata {
            float: tag,
            integer: int_tag,
            bands: &resolved_band_nodata,
            sidecar: sparse_sidecar,
            sidecar_integer: sparse_sidecar_integer,
        };
        write_raster_with_nodata(&ds.raster, write_nd, ds.complex, temporary, &options)?;
        let nodata_pam = pam.then_some(values.as_slice());
        let int_pam = pam.then_some(int_values.as_slice());
        let xml = if pam || has_categories || band1_ct.is_some() {
            let old = crate::drivers::common::read_pam_bytes(Path::new(&format!("{path}.aux.xml")), true)?;
            Some(crate::drivers::common::band_pam_xml(&old, nodata_pam, int_pam, Some(&options.band_metadata), band1_ct)?)
        } else {
            None
        };
        crate::drivers::gtiff_update::persist_with_sidecar(staged, path, xml.as_deref())?;
        if xml.is_none() {
            let _ = std::fs::remove_file(format!("{path}.aux.xml"));
        }
        if !options.keep_mask_sidecar {
            remove_stale_mask(path);
        }
        return Ok(());
    }
    let write_nd = WriteNodata {
        float: tag,
        integer: int_tag,
        bands: &resolved_band_nodata,
        sidecar: sparse_sidecar,
        sidecar_integer: sparse_sidecar_integer,
    };
    write_raster_with_nodata(&ds.raster, write_nd, ds.complex, path, &options)?;
    if tiff {
        let orphan = !replacing && aux_exists;
        if pam || orphan || has_categories || band1_ct.is_some() {
            let nodata_pam = (pam || orphan).then_some(values.as_slice());
            let int_pam = (pam || orphan).then_some(int_values.as_slice());
            crate::drivers::common::write_band_pam(
                Path::new(path),
                nodata_pam,
                int_pam,
                Some(&options.band_metadata),
                band1_ct,
                replacing,
            )?;
        } else if replacing {
            let _ = std::fs::remove_file(&aux);
        }
    }
    Ok(())
}

/// Refuses, before anything is written, a GeoTIFF or COG for an object store that needs an `.aux.xml`
/// sidecar: one file is sent, and no sidecar is read beside a remote file.
pub(crate) fn refuse_remote_sidecar(path: &str) -> Result<()> {
    if crate::vsi::Node::writable_prefix(path).is_none() {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "cannot write to '{}': the nodata values, category names or color table of its bands need an .aux.xml file, \
         which is written beside local outputs only",
        vfs::shown_local_path(path)
    )))
}

/// Band 1 color table to record in a GeoTIFF/COG `.aux.xml` sidecar when TIFF cannot embed it as a
/// `ColorMap` tag (e.g., multi-band outputs where band 1 is paletted), matching GDAL 3.13.2.
/// Returns `None` when the palette is already embedded in TIFF, when band 1 is Alpha, or when the
/// write options disable palettes (lossy JPEG/WEBP compression, non-palette photometric, or
/// `ALPHA=NO` on a Palette+Alpha dataset).
pub(crate) fn tiff_pam_band1_color_table<'a>(ds: &'a RasterDataset, options: &RasterWriteOptions) -> Option<&'a [[u8; 4]]> {
    if !options.color_table.is_empty() || ds.color_table.is_empty() || ds.band_color_interp(1).eq_ignore_ascii_case("Alpha") {
        return None;
    }
    let co = |key: &str| options.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
    let compression = options.compression.as_deref().or_else(|| co("COMPRESS")).unwrap_or_default();
    if compression.eq_ignore_ascii_case("JPEG") || compression.eq_ignore_ascii_case("WEBP") {
        return None;
    }
    if co("PHOTOMETRIC").is_some_and(|p| !p.eq_ignore_ascii_case("PALETTE")) {
        return None;
    }
    let palette_alpha_opt_out = ds.raster.bands == 2
        && ds.band_color_interp(1).eq_ignore_ascii_case("Palette")
        && ds.band_color_interp(2).eq_ignore_ascii_case("Alpha")
        && !crate::drivers::gtiff_write::parse_alpha(options);
    if palette_alpha_opt_out {
        return None;
    }
    Some(ds.color_table.as_slice())
}

/// TIFF's shared nodata tag cannot be overridden to "no nodata" by PAM.
pub(crate) fn tiff_nodata(ds: &RasterDataset) -> Option<f64> {
    if (1..=ds.raster.bands).any(|band| ds.band_nodata(band).is_none()) { None } else { ds.nodata() }
}

/// Exact 64-bit integer nodata to emit in TIFF's shared `GDAL_NODATA` tag when [`tiff_nodata`]
/// emits one.
pub(crate) fn tiff_integer_nodata(ds: &RasterDataset) -> Option<i128> {
    tiff_nodata(ds).and_then(|_| ds.integer_nodata())
}

/// TIFF nodata that needs a PAM override to retain its per-band or raw Float32 value.
pub(crate) fn needs_nodata_pam(ds: &RasterDataset) -> bool {
    let distinct = !ds.band_nodata.is_empty()
        && ds.band_nodata.iter().any(|v| match (*v, ds.nodata()) {
            (Some(a), Some(b)) => a != b && !(a.is_nan() && b.is_nan()),
            (None, None) => false,
            _ => true,
        });
    let distinct_integer =
        !ds.band_integer_nodata.is_empty() && (1..=ds.raster.bands).any(|band| ds.band_integer_nodata(band) != ds.integer_nodata());
    // GDAL's TIFF reader rounds its Float32 nodata tag to that type. As GDAL
    // Translate does, keep a raw double that cannot be represented there in PAM.
    let raw_float32_nodata = ds.raster.data_type == crate::raster::DataType::F32
        && (1..=ds.raster.bands).any(|band| ds.band_nodata(band).is_some_and(|value| value.is_finite() && value as f32 as f64 != value));
    distinct || distinct_integer || raw_float32_nodata
}

/// The options a GeoTIFF or COG is written with from its source dataset, as GDAL 3.12.2's `CreateCopy`
/// takes them from the source bands: `PHOTOMETRIC=RGB` for red, green and blue first bands,
/// except on a COG of three JPEG bands, which GDAL 3.13.3's COG driver writes in YCbCr,
/// `ALPHA=YES` for an alpha last band besides the colour ones (it then weights the overviews);
/// each unless the caller gave it, and only when the caller gave no band colour interpretations.
/// The color table is inherited as `RasterWriteOptions::inherited_from` decides. `None` when
/// nothing is added, or for other formats.
pub(crate) fn color_options(ds: &RasterDataset, path: &str, options: &RasterWriteOptions) -> Option<RasterWriteOptions> {
    let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
    if !matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog)) {
        return None;
    }
    let interps_given = options.band_metadata.iter().any(|b| b.color_interp.is_some());
    // The last of a repeated option wins, as in the writer.
    let given =
        |k: &str| options.creation_options.iter().rev().find(|(o, _)| o.eq_ignore_ascii_case(k)).map(|(_, v)| v.to_ascii_uppercase());
    let ci = |b: usize| ds.band_metadata.get(b).and_then(|m| m.color_interp.as_deref()).map(str::to_ascii_lowercase);
    let bands = ds.raster.bands;
    let photometric = given("PHOTOMETRIC");
    // GDAL 3.13.3's COG driver gives three JPEG bands PHOTOMETRIC=YCBCR itself, which the writer's
    // default is (`GDALCOGCreator::Create`; the writer's side is in `gtiff_write::plan`).
    let compress = options.compression.as_deref().map(str::to_ascii_uppercase).or_else(|| given("COMPRESS"));
    let cog_ycbcr = driver == Some(RasterDriver::Cog) && bands == 3 && compress.as_deref() == Some("JPEG");
    let rgb = photometric.is_none() && !cog_ycbcr && bands >= 3 && (0..3).map(ci).eq(["red", "green", "blue"].map(|c| Some(c.to_string())));
    // The colour samples, as the writer resolves the photometric (3 Byte bands are RGB).
    let color_samples = match photometric.as_deref() {
        Some("RGB" | "YCBCR") => 3,
        Some(_) => 1,
        None if rgb || (bands == 3 && ds.raster.data_type == crate::raster::DataType::U8) => 3,
        None => 1,
    };
    let mut extra = Vec::new();
    if rgb && !interps_given {
        extra.push(("PHOTOMETRIC".to_string(), "RGB".to_string()));
    }
    if !interps_given && given("ALPHA").is_none() && bands > color_samples && ci(bands - 1).as_deref() == Some("alpha") {
        extra.push(("ALPHA".to_string(), "YES".to_string()));
    }
    (!extra.is_empty()).then(|| {
        let mut o = options.clone();
        o.creation_options.extend(extra);
        o
    })
}

/// Refuses an output that is not a local file or directory, as [`ensure_writable_location`]
/// refuses it, for the writers that create their output's directory or stage the output beside
/// it. They also take a local name that reads as an archive (`index.shp.zip`, `parts.zip`), which
/// they write as a file or directory of that name; a member of an archive (`out.zip!store.zarr`,
/// `/vsizip/...`) or a byte range (`/vsisubfile/...`) is refused.
pub(crate) fn ensure_local_output(path: &str) -> Result<()> {
    let local_archive = match vfs::Location::parse(path) {
        vfs::Location::Zip { archive, inner: None } => *archive == vfs::Location::Local(path.into()),
        _ => false,
    };
    if local_archive && !names_location(path) { Ok(()) } else { ensure_writable_location(path) }
}

/// [`ensure_local_output`] for a [`std::path::Path`], checked as text: a name that is not UTF-8
/// keeps its prefix (`s3://`, `/vsis3/`), so it is refused like any other location.
pub(crate) fn ensure_local_output_path(path: &std::path::Path) -> Result<()> {
    ensure_local_output(&path.to_string_lossy())
}

/// The error of creating a staging file or directory in `directory`, the directory of an output.
/// Its message names the staging path made absolute, which repeats `directory` as given; a
/// directory written as a location (`ftp://user:password@host/dir` or `ftp://host/dir`) is named
/// instead as [`vfs::shown_path`] shows it, without its userinfo, query and fragment.
#[cfg(fs)]
pub(crate) fn staging_error(directory: &Path, error: std::io::Error) -> Error {
    let Some(shown) = vfs::shown_location_path(directory) else {
        return Error::Io(error);
    };
    let message = error.to_string();
    // The temporary file's own message: the operating system's, then " at path " and the path.
    let reason = match message.split_once(" at path ") {
        Some((reason, _)) => reason.to_string(),
        None if error.raw_os_error().is_some() => message,
        None => error.kind().to_string(),
    };
    Error::Io(std::io::Error::new(error.kind(), format!("'{shown}': {reason}")))
}

/// Removes the `.msk`, `.ovr` and `.msk.ovr` sidecars a GeoTIFF or COG written over another left
/// beside it: terrio writes a mask inside the file, and a sidecar of the old file would mask the
/// new one or serve its old overviews (GDAL 3.13.3 deletes the sidecars of a file it creates
/// over, and leaves a sidecar with no dataset beside it). Called once the new file is in place; a
/// sidecar that cannot be removed is left, as GDAL leaves it.
pub(crate) fn remove_stale_mask(path: &str) {
    for ext in STALE_SIDECARS {
        let _ = std::fs::remove_file(format!("{path}.{ext}"));
    }
}

#[derive(Clone, Copy)]
struct WriteNodata<'a> {
    float: Option<f64>,
    integer: Option<i128>,
    bands: &'a [Option<f64>],
    sidecar: Option<&'a [Option<f64>]>,
    sidecar_integer: Option<&'a [Option<i128>]>,
}

/// Writes `raster`, declaring `nodata`. `sidecar`: the band nodata the caller then writes to a
/// GeoTIFF's `.aux.xml`; `None` when the sidecar already there is kept (see
/// `TiffOptions::sparse_unless_sidecar_differs`).
fn write_raster_with_nodata(
    raster: &Raster,
    nodata: WriteNodata<'_>,
    complex: bool,
    path: &str,
    options: &RasterWriteOptions,
) -> Result<()> {
    let WriteNodata { float: nodata, integer: integer_nodata, bands: band_nodata, sidecar, sidecar_integer } = nodata;
    let driver = options.driver.or_else(|| RasterDriver::for_extension(path));
    // Object stores take Zarr stores, object by object, and GeoTIFFs, each sent whole.
    let to_stores = matches!(driver, Some(RasterDriver::Zarr | RasterDriver::GTiff | RasterDriver::Cog));
    if !to_stores || crate::vsi::Node::writable_prefix(path).is_none() {
        ensure_writable_location(path)?;
    }
    let driver = match driver {
        Some(d) => d,
        None => {
            // With the GDAL backend, the GDAL driver of the extension (`.ntf`: NITF).
            #[cfg(feature = "gdal")]
            if let Some(d) = crate::gdal_backend::driver_for_path(path, false) {
                if !options.gcps.is_empty() || options.mask.is_some() || !options.rpc.is_empty() {
                    return Err(Error::Unsupported(format!("GCPs, masks and RPCs are not written through GDAL's {d} driver")));
                }
                if !options.overview_data.is_empty() || !options.metadata.is_empty() {
                    return Err(Error::Unsupported(format!(
                        "supplied overviews and metadata items are not written through GDAL's {d} driver"
                    )));
                }
                let mut co = options.creation_options.clone();
                if let Some(c) = &options.compression
                    && !co.iter().any(|(k, _)| k.eq_ignore_ascii_case("COMPRESS"))
                {
                    co.push(("COMPRESS".into(), c.clone()));
                }
                return crate::gdal_backend::write_raster_gt(raster, nodata, complex, options.geo_transform, path, &d, &co);
            }
            let shown = vfs::shown_local_path(path);
            return Err(Error::InvalidArgument(format!("cannot tell the output format of '{shown}': give it explicitly")));
        }
    };
    driver.ensure_built()?;
    if !driver.info().write {
        return Err(Error::Unsupported(format!("the {} driver cannot write", driver.name())));
    }
    let tiff = matches!(driver, RasterDriver::GTiff | RasterDriver::Cog);
    if tiff {
        let Some(mut opts) = crate::drivers::gtiff_write::TiffOptions::from_write_options(options, driver == RasterDriver::Cog, nodata)?
        else {
            let other = options
                .compression
                .as_deref()
                .or_else(|| {
                    options.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("COMPRESS")).map(|(_, v)| v.as_str())
                })
                .unwrap_or("");
            return Err(Error::InvalidArgument(format!(
                "unknown compression '{other}' (NONE, LZW, DEFLATE, ZSTD, PACKBITS, LERC, LERC_DEFLATE, LERC_ZSTD, JXL, JPEG, WEBP)"
            )));
        };
        opts.integer_nodata = integer_nodata;
        let area_matched = if opts.cog {
            opts.cog_area_matched.is_some()
        } else {
            matches!(opts.overview_resampling, crate::drivers::gtiff_write::OverviewResampling::AreaMatched(_))
        };
        // These overview images declare TIFF's one shared sentinel. Per-band PAM describes
        // the base image only, so accepting distinct sentinels would misclassify their cells.
        if area_matched
            && band_nodata.iter().take(raster.bands).any(|value| match (*value, nodata) {
                (Some(a), Some(b)) => a != b && !(a.is_nan() && b.is_nan()),
                (None, None) => false,
                _ => true,
            })
        {
            return Err(Error::Unsupported("area-matched overviews require one shared nodata value across all bands".into()));
        }
        // Complex bands as complex samples, as GDAL writes CInt16... CFloat64 GeoTIFFs.
        opts.complex = complex;
        opts.band_nodata = band_nodata.to_vec();
        opts.sparse_unless_sidecar_differs(path, sidecar, sidecar_integer, raster.bands / if complex { 2 } else { 1 }, raster.data_type);
        if let Some(remote) = crate::vsi::RemoteFile::create(path)? {
            crate::drivers::gtiff_write::write(raster, remote.path(), &opts)?;
            return remote.send();
        }
        let existed = Path::new(path).exists();
        return crate::drivers::gtiff_write::write(raster, path, &opts).map(|()| {
            if existed && !options.keep_mask_sidecar {
                remove_stale_mask(path);
            }
        });
    }
    options.check_written_by_tiff_writer(driver)?;
    // Complex samples: GeoTIFFs written above, and GDAL's HFA driver below.
    if complex && !(cfg!(feature = "gdal") && driver == RasterDriver::HFA) {
        return Err(Error::Unsupported(format!(
            "the {} writer cannot store complex bands (GeoTIFF can, with a compression terrio's writer encodes)",
            driver.name()
        )));
    }
    if (driver != RasterDriver::JP2 && options.geo_transform.is_some_and(|gt| !is_north_up(&gt)))
        || !options.gcps.is_empty()
        || options.mask.is_some()
        || !options.rpc.is_empty()
    {
        let unsupported =
            if driver == RasterDriver::JP2 { "GCPs, masks or RPCs" } else { "rotated or south-up geotransforms, GCPs, masks or RPCs" };
        return Err(Error::Unsupported(format!(
            "the {} writer cannot store {unsupported} (GeoTIFF can, with a lossless compression)",
            driver.name()
        )));
    }
    let north_up;
    let raster = match options.geo_transform {
        Some(gt) if driver != RasterDriver::JP2 && gt != geo_transform(raster) => {
            north_up = RasterDataset::with_driver(raster.clone(), driver, false).with_geo_transform(gt);
            &north_up
        }
        _ => raster,
    };
    if let Some(result) = crate::drivers::write(raster, nodata, integer_nodata, path, driver, options) {
        return result;
    }
    // Formats terrio reads but cannot write itself.
    #[cfg(feature = "gdal")]
    if driver == RasterDriver::HFA {
        let mut co = options.creation_options.clone();
        if let Some(c) = &options.compression {
            co.push(("COMPRESSED".into(), if c.eq_ignore_ascii_case("NONE") { "NO" } else { "YES" }.into()));
        }
        return crate::gdal_backend::write_raster_with(raster, nodata, complex, path, "HFA", &co);
    }
    #[cfg(feature = "gdal")]
    if driver == RasterDriver::GRIB {
        return crate::gdal_backend::write_raster_with(raster, nodata, complex, path, "GRIB", &options.creation_options);
    }
    match driver {
        RasterDriver::VRT => {
            Err(Error::Unsupported("a VRT references other files: build one with `terrio mosaic` (ops::mosaic::build_vrt)".into()))
        }
        d => Err(Error::Unsupported(format!("the {} driver cannot write", d.name()))),
    }
}

/// Writes rasters into one netCDF-4 file, each in its group: `/science/grid` (groups created as
/// needed) or `/` for the root, with its own dimensions, coordinate variables and grid mapping,
/// as the netCDF library lays out groups. A single raster goes in a group with the `GROUP`
/// creation option of [`write_raster_dataset`]. The creation options are the netCDF driver's
/// (`FORMAT` defaults to `NC4`, which groups need; `COMPRESS=DEFLATE`, `ZLEVEL`, `CHUNKING`).
///
/// ```no_run
/// let dem = terrio::open_raster("dem.tif")?;
/// let slope = terrio::open_raster("slope.tif")?;
/// terrio::write_netcdf_groups(&[("/terrain/dem", &dem), ("/terrain/slope", &slope)], "terrain.nc", &Default::default())?;
/// // Read back by GDAL's names: NETCDF:"terrain.nc":/terrain/slope/Band1
/// # Ok::<(), terrio::Error>(())
/// ```
#[cfg_attr(not(feature = "netcdf-hdf5"), allow(unused_variables))]
pub fn write_netcdf_groups(rasters: &[(&str, &RasterDataset)], path: &str, options: &RasterWriteOptions) -> Result<()> {
    ensure_writable_location(path)?;
    if rasters.is_empty() {
        return Err(Error::InvalidArgument("no rasters to write".into()));
    }
    #[cfg(feature = "netcdf-hdf5")]
    return crate::drivers::write_netcdf_groups(rasters, path, options);
    #[cfg(not(feature = "netcdf-hdf5"))]
    Err(Error::disabled("netcdf-hdf5"))
}

/// Options for writing vector datasets.
#[derive(Debug, Clone, Default)]
pub struct VectorWriteOptions {
    /// The output format. By default, chosen from the output path's extension.
    pub driver: Option<VectorDriver>,
    /// CityJSON output version (1.1 or 2.0). The default is 2.0.
    pub cityjson_version: Option<crate::CityJsonVersion>,
    /// CityGML XML version (2.0 or 3.0). The default is 3.0.
    pub citygml_version: Option<crate::CityGmlVersion>,
    /// CityGML 2.0 building LoD 0 property when the flat input has no source hint.
    pub citygml_lod0_surface: Option<crate::CityGmlLod0Surface>,
    /// GeoPackage: retain each layer's declared base geometry type, including Unknown,
    /// when creating or replacing layers. By default the feature types are inferred.
    /// Unknown declarations allow optional Z. Required/optional source dimensional
    /// hints are not represented by Layer and cannot be reproduced by this option.
    pub preserve_declared_geometry_type: bool,
    /// GeoPackage: use [`crate::Feature::fid`] as the SQLite primary key, interpreted by
    /// [`crate::signed_fid`]. IDs must be unique per layer and, when appending, unused
    /// in the destination. A case-insensitive attribute matching the primary-key column
    /// must be an integer field; its non-null values must equal their feature IDs.
    /// The matching field is represented by the primary key. Missing or null attributes
    /// leave the feature ID in effect. This preserves IDs already assigned by readers.
    /// By default, the writer uses its existing attribute-based or sequential assignment.
    pub preserve_fid: bool,
    /// GeoPackage: the name of the primary key column of the layers created, `fid` by default
    /// (GDAL 3.12's `FID` layer creation option). A field of that name (ignoring case) becomes the key
    /// when it is an integer field with unique, non-null values; any other such field is refused.
    /// Layers appended to keep their key column.
    pub fid_column: Option<String>,
    /// How to write CSV files.
    pub csv: crate::drivers::vector::csv::CsvOptions,
    /// How to write GeoJSON files.
    pub geojson: crate::drivers::vector::geojson::GeoJsonOptions,
    /// How to write vector tiles (PMTiles, MBTiles, MVT): zoom levels, buffer, simplification.
    pub tiles: crate::tiles::TileWriteOptions,
    /// How to write GeoParquet files: the compression, the row group size and the geometry encoding.
    pub parquet: crate::drivers::vector::parquet_options::ParquetOptions,
    /// How to write FlatGeobuf files: the spatial index, and the header's title and description.
    pub flatgeobuf: crate::drivers::vector::flatgeobuf_options::FlatGeobufOptions,
    /// How to write GML 3.2 files: `srsName` format and `CompoundCurve` encoding.
    pub gml: crate::GmlWriteOptions,
    /// How to write KMZ archives: the files, such as icon images, packed with the documents.
    pub kmz: crate::drivers::vector::kml::KmzOptions,
    /// How to write XLSX workbooks: the geometry columns, a macro-enabled workbook.
    pub xlsx: crate::drivers::vector::xlsx_options::XlsxOptions,
    /// KML and KMZ: shared styles to write as `<Style id>` elements, each id with its OGR style
    /// string, for the features whose `OGR_STYLE` is `@id`. See [`VectorDataset::style_table`].
    /// Layers do not hold the table: without it, `@id` is written as it is, as a `styleUrl` with no
    /// definition in KML. Elsewhere use [`VectorDataset::resolve_styles`] first.
    pub style_table: Vec<(String, String)>,
}

impl VectorWriteOptions {
    /// Sets a layer creation option, as GDAL names it (`ogr2ogr -lco`, `terrio convert --lco`),
    /// for the output at `path` (in the format of [`driver`](Self::driver), else of the path's
    /// extension): vector tiles (PMTiles, MBTiles, MVT) take [`TileWriteOptions::set`]'s
    /// names, XLSX [`XlsxOptions::set_creation`]'s, GeoPackage `FID` (the primary key column,
    /// [`fid_column`](Self::fid_column)), and other formats CSV's
    /// ([`CsvOptions::set_creation`]: `GEOMETRY` and `SEPARATOR`) and GeoJSON's
    /// ([`GeoJsonOptions::set`]). GeoParquet takes `COMPRESSION` (`NONE`, `SNAPPY`, `GZIP`,
    /// `BROTLI`, `ZSTD`, `LZ4_RAW`, `LZ4_HADOOP`; without the `libzstd` feature, `ZSTD` levels outside
    /// -7 to 4 are written at the nearest), `COMPRESSION_LEVEL`,
    /// `ROW_GROUP_SIZE`, `GEOMETRY_ENCODING` (`WKB`, or `GEOARROW` or `GEOARROW_INTERLEAVED` for a native GeoArrow column of
    /// the type of the features) and `SORT_BY_BBOX` (`YES` writes the rows in the Hilbert order of
    /// their bounding boxes, holding the layer in memory), `GEOMETRY_NAME`, `WRITE_COVERING_BBOX` (`YES`, `NO` or
    /// `AUTO`; `AUTO` omits the covering column when `USE_PARQUET_GEO_TYPES=ONLY` or `GEOPARQUET_VERSION=2.0`), `COVERING_BBOX_NAME` and
    /// `USE_PARQUET_GEO_TYPES` (`AUTO`, `NO`, `YES` or `ONLY`) and `GEOPARQUET_VERSION` (`1.1`, `2.0`, or `AUTO`, which is `1.1`) (`ParquetOptions`), and, like other formats, accepts and ignores
    /// CSV's and GeoJSON's names. FlatGeobuf takes `SPATIAL_INDEX` (`NO` leaves out the index and
    /// keeps the input order), `TITLE` and `DESCRIPTION` (`FlatGeobufOptions`), and accepts and ignores CSV's and
    /// GeoJSON's names. Returns `false` for other names.
    ///
    /// [`TileWriteOptions::set`]: crate::tiles::TileWriteOptions::set
    /// [`XlsxOptions::set_creation`]: crate::drivers::vector::xlsx_options::XlsxOptions::set_creation
    /// [`CsvOptions::set_creation`]: crate::drivers::vector::csv::CsvOptions::set_creation
    /// [`GeoJsonOptions::set`]: crate::drivers::vector::geojson::GeoJsonOptions::set
    ///
    /// ```
    /// let mut options = terrio::VectorWriteOptions::default();
    /// assert!(options.set_creation_option("points.csv", "GEOMETRY", "AS_XY")?);
    /// assert!(!options.set_creation_option("points.csv", "NO_SUCH_OPTION", "1")?);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn set_creation_option(&mut self, path: &str, key: &str, value: &str) -> Result<bool> {
        match self.driver.or_else(|| VectorDriver::for_extension(path)) {
            Some(VectorDriver::MBTiles | VectorDriver::PMTiles | VectorDriver::MVT) => self.tiles.set(key, value),
            Some(VectorDriver::XLSX) => self.xlsx.set_creation(key, value),
            Some(VectorDriver::GPKG) if key.eq_ignore_ascii_case("FID") => {
                if value.is_empty() {
                    return Err(Error::InvalidArgument("the FID layer creation option needs a column name".into()));
                }
                self.fid_column = Some(value.to_string());
                Ok(true)
            }
            Some(VectorDriver::Parquet) => {
                Ok(self.parquet.set(key, value)? || self.csv.set_creation(key, value)? || self.geojson.set(key, value)?)
            }
            Some(VectorDriver::FlatGeobuf) => {
                Ok(self.flatgeobuf.set(key, value)? || self.csv.set_creation(key, value)? || self.geojson.set(key, value)?)
            }
            Some(VectorDriver::GML) => {
                Ok(self.gml.set(key, value)? || self.csv.set_creation(key, value)? || self.geojson.set(key, value)?)
            }
            _ => Ok(self.csv.set_creation(key, value)? || self.geojson.set(key, value)?),
        }
    }

    /// Sets layer creation options, `(key, value)` pairs, with
    /// [`set_creation_option`](Self::set_creation_option).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a name no writer of the output takes, a name given twice
    /// (names are case-insensitive), or a value its option refuses. The options are then left
    /// as they were: none of the pairs is set.
    ///
    /// ```
    /// let mut options = terrio::VectorWriteOptions::default();
    /// options.set_creation_options("points.csv", [("GEOMETRY", "AS_XY"), ("SEPARATOR", "SEMICOLON")])?;
    /// assert!(options.set_creation_options("points.csv", [("NO_SUCH_OPTION", "1")]).is_err());
    /// assert!(options.set_creation_options("points.csv", [("GEOMETRY", "AS_XY"), ("geometry", "AS_WKT")]).is_err());
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn set_creation_options<K: AsRef<str>, V: AsRef<str>>(
        &mut self,
        path: &str,
        options: impl IntoIterator<Item = (K, V)>,
    ) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        let mut set = self.clone();
        for (key, value) in options {
            let key = key.as_ref();
            if !names.insert(key.trim().to_ascii_uppercase()) {
                return Err(Error::InvalidArgument(format!("duplicate layer creation option '{key}' (names are case-insensitive)")));
            }
            if !set.set_creation_option(path, key, value.as_ref())? {
                return Err(Error::InvalidArgument(format!("unknown layer creation option '{key}'")));
            }
        }
        // A level suits the codec whatever the order the options came in.
        if set.driver.or_else(|| VectorDriver::for_extension(path)) == Some(VectorDriver::Parquet) {
            set.parquet.check()?;
        }
        *self = set;
        Ok(())
    }
}

/// Writes vector layers. GeoPackage, GPX, KML, KMZ, TopoJSON and XLSX hold several layers in one file;
/// for the other formats, write one layer at a time.
///
/// With the `gdal` feature, an extension terrio has no driver for is written by the GDAL driver
/// that claims it (`.dxf`, `.gdb`; see `gdal_backend::write_vector`).
///
/// ```no_run
/// let ds = terrio::open_vector("countries.shp", &Default::default())?;
/// terrio::write_vector(&ds.layers, "countries.gpkg", &Default::default())?;
/// let mut options = terrio::VectorWriteOptions::default();
/// options.geojson.set("RFC7946", "YES")?;
/// terrio::write_vector(&ds.layers, "countries.geojson", &options)?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn write_vector(layers: &[Layer], path: &str, options: &VectorWriteOptions) -> Result<()> {
    ensure_vector_output(path, options.driver.or_else(|| VectorDriver::for_extension(path)))?;
    let driver = match options.driver.or_else(|| VectorDriver::for_extension(path)) {
        Some(d) => d,
        None => {
            // With the GDAL backend, the GDAL driver of the extension (`.gdb`...).
            #[cfg(feature = "gdal")]
            if let Some(d) = crate::gdal_backend::driver_for_path(path, true) {
                ensure_vector_options_apply(options, None)?;
                return crate::gdal_backend::write_vector(layers, path, &d, &[], &[]);
            }
            let shown = vfs::shown_local_path(path);
            return Err(Error::InvalidArgument(format!("cannot tell the output format of '{shown}': give it explicitly")));
        }
    };
    ensure_vector_options_apply(options, Some(driver))?;
    driver.ensure_built()?;
    if !driver.info().write {
        return Err(Error::Unsupported(format!("the {} driver cannot write", driver.name())));
    }
    match (driver, layers) {
        (_, []) => Err(Error::InvalidArgument("no layers to write".into())),
        #[cfg(feature = "sqlite")]
        (VectorDriver::GPKG, _) => {
            if !options.preserve_fid && !options.preserve_declared_geometry_type && options.fid_column.is_none() {
                return crate::drivers::vector::geopackage::write(layers, path);
            }
            std::fs::write(path, crate::drivers::vector::geopackage::to_bytes_with_options(layers, options)?)?;
            Ok(())
        }
        #[cfg(feature = "cad")]
        (d @ (VectorDriver::DXF | VectorDriver::DWG), _) => {
            std::fs::write(path, crate::drivers::vector::cad::to_bytes(layers, d)?)?;
            Ok(())
        }
        #[cfg(feature = "xlsx")]
        (VectorDriver::XLSX, _) => {
            let bytes = crate::drivers::vector::xlsx::to_bytes(layers, &options.xlsx.for_name(path))?;
            crate::vsi::write_local_atomic(std::path::Path::new(path), |out| {
                use std::io::Write;
                out.write_all(&bytes)?;
                Ok(())
            })
        }
        (VectorDriver::GPX, _) => crate::drivers::vector::gpx::write_layers(layers, path),
        (VectorDriver::KML, _) => crate::drivers::vector::kml::write_styled(layers, &options.style_table, path),
        (VectorDriver::KMZ, _) => crate::drivers::vector::kml::write_kmz_styled(layers, &options.style_table, path, &options.kmz),
        (VectorDriver::TopoJSON, _) => crate::drivers::vector::topojson::write_layers(layers, path),
        (VectorDriver::CityGML, _) => {
            let bytes = crate::drivers::vector::citygml_write::to_bytes(
                layers,
                options.citygml_version.unwrap_or_default(),
                options.citygml_lod0_surface,
            )?;
            crate::vsi::write_local_atomic(std::path::Path::new(path), |out| {
                use std::io::Write;
                out.write_all(&bytes)?;
                Ok(())
            })
        }
        (VectorDriver::CityJSON, _) => {
            let bytes = crate::drivers::vector::cityjson_write::to_bytes(layers, options.cityjson_version.unwrap_or_default())?;
            crate::vsi::write_local_atomic(std::path::Path::new(path), |out| {
                use std::io::Write;
                out.write_all(&bytes)?;
                Ok(())
            })
        }
        #[cfg(feature = "tiles")]
        (VectorDriver::MBTiles | VectorDriver::PMTiles | VectorDriver::MVT, _) => {
            crate::tiles::write_vector(layers, path, driver, &options.tiles)
        }
        (d, [layer]) => {
            // Only a GeoParquet output gets here for an object store (see `ensure_vector_output`): the file is sent once written.
            let remote = crate::vsi::RemoteFile::create(path)?;
            if !crate::drivers::vector::write(layer, remote.as_ref().map_or(path, crate::vsi::RemoteFile::path), d, options)? {
                return Err(Error::Unsupported(format!("the {} driver cannot write", d.name())));
            }
            remote.map_or(Ok(()), crate::vsi::RemoteFile::send)
        }
        (d, _) => Err(Error::InvalidArgument(format!("the {} format holds one layer: choose a layer, or write a GeoPackage", d.name()))),
    }
}

/// Refuses format-specific vector options on other output formats rather than dropping them, or
/// warns of the tile archive, CSV and GeoJSON ones, which writes to other formats always accepted. `driver` is `None` for a format only GDAL writes.
pub(crate) fn ensure_vector_options_apply(options: &VectorWriteOptions, driver: Option<VectorDriver>) -> Result<()> {
    if (options.citygml_version.is_some() || options.citygml_lod0_surface.is_some()) && driver != Some(VectorDriver::CityGML) {
        return Err(Error::InvalidArgument("citygml_version/citygml_lod0_surface applies to CityGML output".into()));
    }
    if options.cityjson_version.is_some() && driver != Some(VectorDriver::CityJSON) {
        return Err(Error::InvalidArgument("cityjson_version applies to CityJSON output".into()));
    }
    if options.preserve_declared_geometry_type && driver != Some(VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("preserve_declared_geometry_type applies to GPKG output".into()));
    }
    if options.preserve_fid && driver != Some(VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("preserve_fid applies to GPKG output".into()));
    }
    if options.fid_column.is_some() && driver != Some(VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("the FID layer creation option applies to GPKG output".into()));
    }
    // The list types describe the layer written, whatever the output: they are not a choice.
    let parquet =
        crate::drivers::vector::parquet_options::ParquetOptions { list_types: options.parquet.list_types.clone(), ..Default::default() };
    if options.parquet != parquet && driver != Some(VectorDriver::Parquet) {
        return Err(Error::InvalidArgument("the Parquet write options apply to Parquet output".into()));
    }
    if options.flatgeobuf != Default::default() && driver != Some(VectorDriver::FlatGeobuf) {
        return Err(Error::InvalidArgument("the FlatGeobuf write options apply to FlatGeobuf output".into()));
    }
    if options.gml != Default::default() && driver != Some(VectorDriver::GML) {
        return Err(Error::InvalidArgument("the GML write options apply to GML output".into()));
    }
    // Options earlier versions ignored here: reported, as GDAL reports a creation option its driver
    // does not know, rather than refused.
    let driver_name = driver.map_or("GDAL", VectorDriver::name);
    if options.tiles != Default::default() && !matches!(driver, Some(VectorDriver::MBTiles | VectorDriver::PMTiles | VectorDriver::MVT)) {
        crate::warnings::warn(format!("driver {driver_name} ignores unsupported tile archive creation option"));
    }
    if options.csv.has_creation_options() && driver != Some(VectorDriver::CSV) {
        crate::warnings::warn(format!("driver {driver_name} ignores unsupported CSV creation option"));
    }
    if options.geojson != Default::default() && !matches!(driver, Some(VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq)) {
        crate::warnings::warn(format!("driver {driver_name} ignores unsupported GeoJSON creation option"));
    }
    let xlsx = &options.xlsx;
    if (xlsx.geometry != crate::CsvGeometry::None || xlsx.macro_enabled || xlsx.has_layout()) && driver != Some(VectorDriver::XLSX) {
        return Err(Error::InvalidArgument("the XLSX write options apply to XLSX output".into()));
    }
    if !options.style_table.is_empty() && !driver.is_some_and(|d| d.holds_style_table()) {
        return Err(Error::InvalidArgument("style_table applies to KML and KMZ output".into()));
    }
    if options.kmz.resources.is_empty() || driver == Some(VectorDriver::KMZ) {
        return Ok(());
    }
    Err(Error::InvalidArgument("kmz_resources applies to KMZ output".into()))
}

/// Whether `path` starts with a prefix of the locations terrio reads (URLs, objects, or any GDAL
/// `/vsi<name>/` virtual file system other than `/vsimem/`), or wraps one inside a subdataset name
/// (`NETCDF:"https://...":var`). [`vfs::Location::parse`] reads such a name as a local path when
/// its bucket, account or byte range is not valid (`s3://user:password@bucket/...`), or when its
/// `/vsi*` prefix or subdataset wrapper is not one it strips, but it names no local output. Other
/// schemes (`ftp://`) name local paths.
fn names_location(path: &str) -> bool {
    const PREFIXES: [&str; 5] = ["http://", "https://", "s3://", "gs://", "az://"];
    PREFIXES.iter().any(|prefix| path.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix)))
        || (vfs::has_vsi_prefix(path) && !path.starts_with("/vsimem/"))
        || vfs::wraps_location(path)
}

/// Refuses an output that is not a local file, named as [`vfs::shown_local_path`] shows a name: a
/// location without its userinfo, query and fragment.
pub(crate) fn ensure_writable_location(path: &str) -> Result<()> {
    if !vfs::Location::parse(path).is_local() || names_location(path) {
        let shown = vfs::shown_local_path(path);
        return Err(Error::Unsupported(format!("cannot write to '{shown}': only local outputs are supported")));
    }
    Ok(())
}

/// [`ensure_writable_location`] for a vector output: GeoParquet may also go to an object store, as one
/// file, sent when it is complete.
pub(crate) fn ensure_vector_output(path: &str, driver: Option<VectorDriver>) -> Result<()> {
    if cfg!(all(remote, feature = "parquet")) && driver == Some(VectorDriver::Parquet) && crate::vsi::Node::writable_prefix(path).is_some()
    {
        return Ok(());
    }
    ensure_writable_location(path)
}

impl RasterWriteOptions {
    /// Whether a GeoTIFF or COG is written as a BigTIFF: [`BigTiffPolicy::Yes`] when
    /// [`RasterWriteOptions::bigtiff`] is set, otherwise the last `BIGTIFF` creation option
    /// (names are case-insensitive), and [`BigTiffPolicy::IfNeeded`] without one.
    ///
    /// # Errors
    /// When the `BIGTIFF` value is not one of GDAL's (`YES`, `NO`, `IF_NEEDED`, `IF_SAFER`).
    ///
    /// ```
    /// use terrio::{BigTiffPolicy, RasterWriteOptions};
    ///
    /// let options =
    ///     RasterWriteOptions { creation_options: vec![("BIGTIFF".into(), "IF_SAFER".into())], ..Default::default() };
    /// assert_eq!(options.bigtiff_policy()?, BigTiffPolicy::IfSafer);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn bigtiff_policy(&self) -> Result<BigTiffPolicy> {
        let from_option = self
            .creation_options
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case("BIGTIFF"))
            .map(|(_, v)| v.parse::<BigTiffPolicy>())
            .transpose()?;
        if self.bigtiff {
            return Ok(BigTiffPolicy::Yes);
        }
        Ok(from_option.unwrap_or(BigTiffPolicy::IfNeeded))
    }

    /// Selects a compatible inherited unsigned TIFF width (GDAL 3.13.3 NBITS).
    /// Returns `None` for inconsistent/missing source widths, an explicit NBITS override,
    /// incompatible output options, or nodata outside the stored domain. With uncompressed
    /// output the effective predictor is always 1. Only GTiff/COG output inherits widths.
    /// This metadata policy trusts the source width; it does not inspect pixels. Modified
    /// samples follow the encoder's clipping policy unless the caller overrides NBITS.
    pub fn inherited_sample_bits(
        &self,
        driver: RasterDriver,
        data_type: crate::raster::DataType,
        widths: &[Option<u16>],
        nodata: &[Option<f64>],
    ) -> Option<u16> {
        if !matches!(driver, RasterDriver::GTiff | RasterDriver::Cog) {
            return None;
        }
        let first = widths.first().copied().flatten()?;
        let (minimum, capacity) = match data_type {
            crate::raster::DataType::U8 => (1, 8),
            crate::raster::DataType::U16 => (9, 16),
            crate::raster::DataType::U32 => (17, 32),
            _ => return None,
        };
        let co = |key: &str| self.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, value)| value.as_str());
        let compression = self
            .compression
            .as_deref()
            .or_else(|| co("COMPRESS"))
            .unwrap_or(if driver == RasterDriver::Cog { "LZW" } else { "NONE" })
            .to_ascii_uppercase();
        if co("NBITS").is_some()
            || first < minimum
            || first > capacity
            || widths.iter().any(|&value| value != Some(first))
            || !matches!(compression.as_str(), "" | "NONE" | "LZW" | "DEFLATE" | "ZIP" | "PACKBITS" | "ZSTD")
            || nodata
                .iter()
                .flatten()
                .any(|&value| !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > ((1u64 << first) - 1) as f64)
        {
            return None;
        }
        let predictor = co("PREDICTOR").unwrap_or("1").trim().to_ascii_uppercase();
        // A COG also reads FALSE and OFF as no predictor, as GDAL's COG driver does.
        let no_predictor = matches!(predictor.as_str(), "1" | "NO" | "NONE")
            || (driver == RasterDriver::Cog && matches!(predictor.as_str(), "FALSE" | "OFF"));
        (matches!(compression.as_str(), "" | "NONE" | "PACKBITS") || no_predictor).then_some(first)
    }

    /// Metadata inheritance shared by whole-image and row-streamed TIFF writers.
    pub(crate) fn inherited_from(&self, ds: &RasterDataset, driver: Option<RasterDriver>) -> Self {
        let co = |key: &str| self.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
        let compression = self.compression.as_deref().or_else(|| co("COMPRESS")).unwrap_or_default();
        let alpha_enabled = crate::drivers::gtiff_write::parse_alpha(self);
        let tiff_driver = matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog));
        let palette_band_layout = ds.raster.bands == 1
            || (ds.raster.bands == 2
                && ds.band_color_interp(1).eq_ignore_ascii_case("Palette")
                && ds.band_color_interp(2).eq_ignore_ascii_case("Alpha")
                && (!tiff_driver || alpha_enabled));
        let palette_compression_ok = !compression.eq_ignore_ascii_case("JPEG") && !compression.eq_ignore_ascii_case("WEBP");
        let palette_photometric_ok = co("PHOTOMETRIC").is_none_or(|p| p.eq_ignore_ascii_case("PALETTE"));
        let palette_allowed = palette_band_layout && palette_compression_ok && palette_photometric_ok;
        let color_table = if self.color_table.is_empty() && palette_allowed { ds.color_table.clone() } else { self.color_table.clone() };
        let mut band_metadata = if self.band_metadata.is_empty() { ds.band_metadata.clone() } else { self.band_metadata.clone() };
        // A caller requesting grayscale/unsupported palette compression writes indices
        // as gray values. Do not retain an inherited Palette color-interpretation role.
        if color_table.is_empty() && !ds.color_table.is_empty() && self.band_metadata.is_empty() && tiff_driver {
            for b in &mut band_metadata {
                if b.color_interp.as_deref() == Some("Palette") {
                    b.color_interp = Some("Gray".into());
                }
            }
        }
        let mut creation_options = self.creation_options.clone();
        if let Some(driver @ (RasterDriver::GTiff | RasterDriver::Cog)) = driver {
            let widths: Vec<_> = (0..ds.raster.bands).map(|band| ds.band_sample_bits(band)).collect();
            let nodata: Vec<_> = (1..=ds.raster.bands).map(|band| ds.band_nodata(band)).collect();
            if let Some(bits) = self.inherited_sample_bits(driver, ds.raster.data_type, &widths, &nodata) {
                creation_options.push(("NBITS".into(), bits.to_string()));
            }
        }
        let mut inherited = Self { color_table, band_metadata, creation_options, ..self.clone() };
        // Before the raster's own geotransform is given: only one the caller assigns counts.
        crate::drivers::common::keep_unreferenced_as(&mut inherited, driver, ds.geotransform_present != Some(false));
        inherited.geo_transform = self.geo_transform.or(ds.affine);
        inherited.gcps = self.inherited_gcps(ds, driver);
        inherited
    }
    /// Refuses supplied overviews and metadata items for a write that terrio's GeoTIFF and COG
    /// writer does not make (another format, or a compression only wbraster encodes), which would
    /// leave them out.
    pub(crate) fn check_written_by_tiff_writer(&self, driver: RasterDriver) -> Result<()> {
        if !self.overview_data.is_empty() {
            return Err(Error::Unsupported(format!(
                "supplied overviews are written by the GeoTIFF and COG writer (in a compression it encodes), not the {} one",
                driver.name()
            )));
        }
        if !self.metadata.is_empty() {
            return Err(Error::Unsupported(format!(
                "metadata items are written to GeoTIFF and COG files (in a compression terrio encodes), not by the {} writer",
                driver.name()
            )));
        }
        Ok(())
    }

    pub(crate) fn inherited_gcps(&self, ds: &RasterDataset, driver: Option<RasterDriver>) -> Vec<Gcp> {
        if matches!(driver, Some(RasterDriver::GTiff | RasterDriver::Cog))
            && self.gcps.is_empty()
            && self.geo_transform.or(ds.affine).is_none()
        {
            ds.gcps.clone()
        } else {
            self.gcps.clone()
        }
    }
}

/// Buffers sized from what a file declares, allocated fallibly. Rust ends the process when an
/// allocation fails, where GDAL and numpy report an error; a size taken from a header that no
/// allocator can satisfy must fail the read of that file, not the worker serving it.
pub(crate) mod fallible {
    use crate::raster::DataType;
    use crate::raster::RasterData;

    /// The error of an allocation of `bytes` (`None`: more than the address space) for `what`.
    pub(crate) fn out_of_memory(bytes: Option<usize>, what: &str) -> std::io::Error {
        let size = bytes.map_or_else(|| "more bytes than the address space holds".to_string(), |b| format!("{b} bytes"));
        std::io::Error::new(std::io::ErrorKind::OutOfMemory, format!("cannot allocate {size} for {what}"))
    }

    /// The product of a buffer's dimensions, or an error when it overflows.
    pub(crate) fn len(dims: &[usize], what: &str) -> std::io::Result<usize> {
        dims.iter().try_fold(1usize, |n, &d| n.checked_mul(d)).ok_or_else(|| out_of_memory(None, what))
    }

    /// Reserves room for `extra` more elements, or an error.
    pub(crate) fn reserve<T>(v: &mut Vec<T>, extra: usize, what: &str) -> std::io::Result<()> {
        v.try_reserve_exact(extra).map_err(|_| out_of_memory(extra.checked_mul(size_of::<T>()), what))
    }

    /// `len` copies of `value`. Zeros come from the allocator zeroed (`calloc`), their pages
    /// untouched until written; other values fill the reserved buffer.
    pub(crate) fn filled<T: bytemuck::NoUninit + bytemuck::Zeroable>(len: usize, value: T, what: &str) -> std::io::Result<Vec<T>> {
        // By its bytes: -0.0 equals 0.0. Asked for once: a block reserved first and released is
        // given back by glibc, which then clears it here, on one thread, before it is written.
        if bytemuck::bytes_of(&value).iter().all(|&b| b == 0) {
            return bytemuck::allocation::try_zeroed_vec(len).map_err(|()| out_of_memory(len.checked_mul(size_of::<T>()), what));
        }
        filled_now(len, value, what)
    }

    /// `len` copies of `value` written now, into a reserved buffer: for buffers decoders fill whole
    /// (chunks), allocated on several threads at once.
    pub(crate) fn filled_now<T: Clone>(len: usize, value: T, what: &str) -> std::io::Result<Vec<T>> {
        let mut v = Vec::new();
        reserve(&mut v, len, what)?;
        crate::hugepage_alloc::populate(&mut v);
        v.resize(len, value);
        Ok(v)
    }

    /// The bytes of memory the process can use. On Linux, as GDAL 3.12.1 counts them
    /// (`CPLGetUsablePhysicalRAM`): the physical memory (`MemTotal`), less under the memory limit
    /// of the process's cgroup or of one above it (`memory.max`, or `memory.limit_in_bytes` in
    /// cgroup version 1), and less under its address-space or resident-set limit (`RLIMIT_AS`,
    /// `RLIMIT_RSS`). On Windows, the physical memory (`GlobalMemoryStatusEx`), less under the
    /// process's virtual address space and the process and job memory limits of the innermost job
    /// object the process is in (Windows does not report those of the jobs around it, and the
    /// job's other processes share its job limit). On macOS, the physical memory (`hw.memsize`), less under the
    /// address-space limit (`RLIMIT_AS`, which `RLIMIT_RSS` names there too). `None` where none
    /// of them can be read (other systems without `/proc`).
    ///
    /// This is a ceiling for the buffers a read allocates, not the memory free now. Where the
    /// system overcommits memory, an allocation of more succeeds and the process is killed as its
    /// pages are written; where it does not (Windows), it succeeds while the page file holds it and
    /// the machine pages: a buffer sized from a file is checked against this first.
    pub fn usable_memory() -> Option<u64> {
        #[cfg(test)]
        if let Some(override_val) = USABLE_OVERRIDE.with(std::cell::Cell::get) {
            return override_val;
        }
        #[cfg(windows)]
        return windows_memory();
        #[cfg(target_os = "macos")]
        return macos_memory();
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            static PHYSICAL: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
            let physical = *PHYSICAL.get_or_init(|| physical_memory(&|path| std::fs::read_to_string(path).ok()));
            usable_within(physical, &std::fs::read_to_string("/proc/self/limits").unwrap_or_default())
        }
    }

    #[cfg(test)]
    thread_local! {
        static USABLE_OVERRIDE: std::cell::Cell<Option<Option<u64>>> = const { std::cell::Cell::new(None) };
    }

    /// Runs `f` with [`usable_memory`] returning `limit` on the calling thread, restoring the
    /// previous state on exit.
    #[cfg(test)]
    pub(crate) fn with_usable_memory<R>(limit: Option<u64>, f: impl FnOnce() -> R) -> R {
        struct Guard(Option<Option<u64>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                USABLE_OVERRIDE.with(|c| c.set(self.0));
            }
        }
        let prev = USABLE_OVERRIDE.with(|c| c.replace(Some(limit)));
        let _guard = Guard(prev);
        f()
    }

    /// [`usable_memory`] on Windows: the least of the physical memory, the process's virtual
    /// address space, and the process and job memory limits of the job object it is in, when it
    /// is in one with those limits set.
    #[cfg(windows)]
    fn windows_memory() -> Option<u64> {
        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
        };
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

        let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        // SAFETY: `status` is writable, and its `dwLength` gives its size, as the call requires.
        let has_status = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        let mut job = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: a null job handle asks about the job object the calling process is in. The
        // output buffer is writable and has the layout and size of this information class; the
        // call fails, writing nothing, when the process is in no job.
        let has_job = unsafe {
            QueryInformationJobObject(
                std::ptr::null_mut(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_mut(&mut job).cast(),
                size_of_val(&job) as u32,
                std::ptr::null_mut(),
            )
        } != 0;
        let flags = job.BasicLimitInformation.LimitFlags;
        [
            has_status.then_some(status.ullTotalPhys),
            has_status.then_some(status.ullTotalVirtual),
            (has_job && flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0).then_some(job.ProcessMemoryLimit as u64),
            (has_job && flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0).then_some(job.JobMemoryLimit as u64),
        ]
        .into_iter()
        .flatten()
        .filter(|&bytes| bytes > 0)
        .min()
    }

    /// [`usable_memory`] on macOS: the least of the physical memory and the soft address-space
    /// limit.
    #[cfg(target_os = "macos")]
    fn macos_memory() -> Option<u64> {
        let mut total = 0u64;
        let mut len = size_of_val(&total);
        // SAFETY: `hw.memsize` is a 64-bit value; the output buffer and its length are writable
        // and give its size. A null new value of length 0 makes the call read only.
        let has_total =
            unsafe { libc::sysctlbyname(c"hw.memsize".as_ptr(), std::ptr::from_mut(&mut total).cast(), &mut len, std::ptr::null_mut(), 0) }
                == 0;
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is writable and of the type the call fills.
        let has_limit = unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut limit) } == 0;
        [
            (has_total && len == size_of_val(&total)).then_some(total),
            (has_limit && limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur),
        ]
        .into_iter()
        .flatten()
        .filter(|&bytes| bytes > 0)
        .min()
    }

    /// The memory a cgroup's limit or the resident-set limit (`RLIMIT_RSS`) holds the process to,
    /// when less than the physical memory (`MemTotal`); `None` when none does or none can be read.
    /// Unlike [`usable_memory`], an address-space limit (`RLIMIT_AS`) is not counted: the pages
    /// of the files a process writes are not in its address space.
    pub(crate) fn resident_limit() -> Option<u64> {
        let read = |path: &str| std::fs::read_to_string(path).ok();
        // `MemTotal` alone: the cgroup files read as missing.
        let total = physical_memory(&|path| if path == "/proc/meminfo" { read(path) } else { None });
        resident_limit_within(total, physical_memory(&read), &read("/proc/self/limits").unwrap_or_default())
    }

    /// [`resident_limit`] for a machine of `total` bytes (`MemTotal`), `physical` within its
    /// cgroups, with the limits `limits` (the text of `/proc/self/limits`).
    fn resident_limit_within(total: Option<u64>, physical: Option<u64>, limits: &str) -> Option<u64> {
        let limits: Vec<&str> = limits.lines().filter(|l| !l.starts_with("Max address space")).collect();
        usable_within(physical, &limits.join("\n")).filter(|&limit| total.is_none_or(|total| limit < total))
    }

    /// [`usable_memory`] read from the files `read` gives (the file's text, `None` when it cannot
    /// be read): those of [`physical_memory`] and `/proc/self/limits`. Nothing is read from the
    /// machine running the test.
    #[cfg(test)]
    pub(crate) fn usable_memory_from(read: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
        usable_within(physical_memory(read), &read("/proc/self/limits").unwrap_or_default())
    }

    /// The least of `physical` and the address-space and resident-set limits in `limits`, the
    /// text of `/proc/self/limits`.
    fn usable_within(physical: Option<u64>, limits: &str) -> Option<u64> {
        // "Max address space   4294967296   4294967296   bytes": the soft limit, unless unlimited.
        let limit = |name: &str| {
            limits.lines().find_map(|l| l.strip_prefix(name)).and_then(|l| l.split_whitespace().next()).and_then(|v| v.parse::<u64>().ok())
        };
        [physical, limit("Max address space"), limit("Max resident set")].into_iter().flatten().min()
    }

    /// GDAL's `CPLGetPhysicalRAM` on Linux: `MemTotal`, and the memory limits of the cgroups from
    /// the process's up to the root, the files read with `read` (the file's text, `None` when it
    /// cannot be read).
    pub(crate) fn physical_memory(read: &dyn Fn(&str) -> Option<String>) -> Option<u64> {
        let meminfo = read("/proc/meminfo")?;
        let total = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
        let mut most = total.checked_mul(1024)?;
        let groups = read("/proc/self/cgroup").unwrap_or_default();
        // Version 1 names the memory controller's group, read up to the root's own limit; version 2
        // has one group, read up to the one below the root.
        let (v1, group) = match groups.lines().find_map(|l| l.split_once(":memory:")) {
            Some((_, g)) => (true, g),
            None => (false, groups.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default()),
        };
        let mut g = group;
        while !group.is_empty() {
            let path =
                if v1 { format!("/sys/fs/cgroup/memory/{g}/memory.limit_in_bytes") } else { format!("/sys/fs/cgroup/{g}/memory.max") };
            // "max" when a version 2 group has no limit.
            if let Some(limit) = read(&path).and_then(|v| v.trim().parse::<u64>().ok()) {
                most = most.min(limit);
            }
            match g.rfind('/') {
                Some(0) if v1 && !g.is_empty() => g = "",
                Some(i) if i > 0 => g = &g[..i],
                _ => break,
            }
        }
        Some(most)
    }

    /// Buffers of at most this many bytes are not checked against [`usable_memory`].
    const UNCHECKED: usize = 1 << 24;

    /// Refuses a buffer of `bytes` (`None`: more than the address space holds) that the process
    /// cannot hold, more than its [`usable_memory`], before anything is allocated: the error is
    /// `refusal`'s message, completed with the sizes.
    pub(crate) fn check_usable(bytes: Option<usize>, refusal: impl FnOnce() -> String) -> Result<usize, String> {
        let Some(b) = bytes else {
            return Err(format!("{}: more bytes than the address space holds", refusal()));
        };
        if b <= UNCHECKED {
            return Ok(b);
        }
        match usable_memory() {
            Some(most) if b as u64 > most => {
                Err(format!("{}: {b} bytes, more than the {most} bytes of memory the process can use", refusal()))
            }
            _ => Ok(b),
        }
    }

    /// [`check_usable`] for a raster buffer of `width` x `height` pixels in `bands` bands of
    /// `data_type` samples, `what` (the raster read whole, a window), refused as an
    /// [`crate::Error::ResourceLimit`].
    pub(crate) fn check_raster_buffer(what: &str, width: usize, height: usize, bands: usize, data_type: DataType) -> crate::Result<()> {
        let size = data_type.size_bytes();
        let bytes = [width, height, bands, size].iter().try_fold(1usize, |n, &d| n.checked_mul(d));
        check_usable(bytes, || {
            format!("{what} of {width} x {height} pixels in {bands} band(s) of {size}-byte samples is too large to allocate")
        })
        .map(|_| ())
        .map_err(crate::Error::ResourceLimit)
    }

    /// [`RasterData::new_filled`], fallibly.
    pub(crate) fn raster_data(data_type: DataType, len: usize, value: f64, what: &str) -> std::io::Result<RasterData> {
        Ok(match data_type {
            DataType::U8 => RasterData::U8(filled(len, value as u8, what)?),
            DataType::I8 => RasterData::I8(filled(len, value as i8, what)?),
            DataType::U16 => RasterData::U16(filled(len, value as u16, what)?),
            DataType::I16 => RasterData::I16(filled(len, value as i16, what)?),
            DataType::U32 => RasterData::U32(filled(len, value as u32, what)?),
            DataType::I32 => RasterData::I32(filled(len, value as i32, what)?),
            DataType::U64 => RasterData::U64(filled(len, value as u64, what)?),
            DataType::I64 => RasterData::I64(filled(len, value as i64, what)?),
            DataType::F32 => RasterData::F32(filled(len, value as f32, what)?),
            DataType::F64 => RasterData::F64(filled(len, value, what)?),
        })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn filled_buffers_hold_the_bits_of_their_value() {
            for value in [0.0f64, -0.0, f64::NAN, 1.5] {
                let v = super::filled(1000, value, "a raster buffer").unwrap();
                assert!(v.len() == 1000 && v.iter().all(|x| x.to_bits() == value.to_bits()), "{value}");
            }
            assert!(super::filled(0, 0u8, "a raster buffer").unwrap().is_empty());
            // Refused by the allocator, and past the address space.
            for len in [isize::MAX as usize / 2, usize::MAX] {
                for value in [0u16, 1] {
                    assert_eq!(super::filled(len, value, "a raster buffer").unwrap_err().kind(), std::io::ErrorKind::OutOfMemory);
                }
            }
        }

        /// A cgroup's limit or `RLIMIT_RSS` below the machine's memory is a resident limit; an
        /// address-space limit is not, nor is a limit at or above the machine's memory.
        #[test]
        fn resident_limit_counts_cgroups_and_the_resident_set_only() {
            const GIB: u64 = 1 << 30;
            let limits = |address: &str, rss: &str| {
                format!("Max address space         {address}   unlimited   bytes\nMax resident set          {rss}   unlimited   bytes\n")
            };
            let within = super::resident_limit_within;
            assert_eq!(within(Some(64 * GIB), Some(64 * GIB), &limits("unlimited", "unlimited")), None);
            assert_eq!(within(Some(64 * GIB), Some(64 * GIB), &limits("4294967296", "unlimited")), None);
            assert_eq!(within(Some(64 * GIB), Some(64 * GIB), &limits("unlimited", "134217728")), Some(128 << 20));
            assert_eq!(within(Some(64 * GIB), Some(512 << 20), &limits("unlimited", "unlimited")), Some(512 << 20));
            assert_eq!(within(Some(64 * GIB), Some(512 << 20), &limits("unlimited", "134217728")), Some(128 << 20));
            assert_eq!(within(Some(64 * GIB), Some(64 * GIB), &limits("unlimited", "137438953472")), None);
            assert_eq!(within(None, None, ""), None);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Layer creation options go to the options of the output's format, as `--lco` takes them:
    /// XLSX's `GEOMETRY` is not CSV's, and vector tiles take their zoom levels.
    #[test]
    fn layer_creation_options_follow_the_output_format() {
        use crate::{CsvGeometry, VectorWriteOptions, formats::VectorDriver};
        let mut csv = VectorWriteOptions::default();
        csv.set_creation_options("points.csv", [("GEOMETRY", "AS_XY"), ("SEPARATOR", "SEMICOLON"), ("RFC7946", "YES")]).unwrap();
        assert_eq!(csv.csv.geometry, CsvGeometry::AsXy);
        assert_eq!(csv.xlsx.geometry, CsvGeometry::None);
        let mut xlsx = VectorWriteOptions::default();
        xlsx.set_creation_options("points.xlsx", [("GEOMETRY", "AS_XY")]).unwrap();
        assert_eq!((xlsx.xlsx.geometry, xlsx.csv.geometry), (CsvGeometry::AsXy, CsvGeometry::AsWkt));
        let mut tiles = VectorWriteOptions { driver: Some(VectorDriver::PMTiles), ..Default::default() };
        tiles.set_creation_options("out.bin", [("MAXZOOM", "7")]).unwrap();
        assert_eq!(tiles.tiles.max_zoom, Some(7));
        let repeated = csv.set_creation_options("points.csv", [("SEPARATOR", "TAB"), ("separator", "PIPE")]).unwrap_err();
        assert_eq!(csv.csv.separator, Some(b';'), "a refused set leaves the options as they were");
        assert!(repeated.to_string().contains("duplicate layer creation option 'separator'"), "{repeated}");
        let mut parquet = VectorWriteOptions::default();
        parquet
            .set_creation_options("out.parquet", [("COMPRESSION_LEVEL", "5"), ("COMPRESSION", "gzip"), ("ROW_GROUP_SIZE", "1000")])
            .unwrap();
        assert_eq!(parquet.parquet.row_group_size, 1000);
        assert!(parquet.set_creation_options("out.parquet", [("COMPRESSION_LEVEL", "5"), ("COMPRESSION", "SNAPPY")]).is_err());
        assert!(parquet.set_creation_options("out.parquet", [("ROW_GROUP_SIZE", "0")]).is_err());
        assert!(parquet.set_creation_options("out.parquet", [("COMPRESSION", "BOGUS")]).is_err());
        parquet.set_creation_options("out.parquet", [("GEOMETRY_ENCODING", "geoarrow")]).unwrap();
        assert_eq!(parquet.parquet.geometry_encoding, crate::drivers::vector::parquet_options::ParquetGeometryEncoding::GeoArrow);
        assert!(parquet.set_creation_options("out.parquet", [("GEOMETRY_ENCODING", "BOGUS")]).is_err());
        assert!(parquet.set_creation_options("out.parquet", [("GEOMETRY_ENCODING", "WKT")]).is_err());
        assert!(csv.set_creation_options("points.csv", [("GEOMETRY_ENCODING", "GEOARROW")]).is_err());
        parquet.set_creation_options("out.parquet", [("GEOMETRY_NAME", "geom"), ("WRITE_COVERING_BBOX", "NO")]).unwrap();
        assert_eq!((parquet.parquet.geometry_name.as_str(), parquet.parquet.write_covering_bbox), ("geom", Some(false)));
        assert!(parquet.set_creation_options("out.parquet", [("WRITE_COVERING_BBOX", "MAYBE")]).is_err());
        let mut parquet_geo = VectorWriteOptions::default();
        parquet_geo.set_creation_options("out.parquet", [("USE_PARQUET_GEO_TYPES", "ONLY"), ("WRITE_COVERING_BBOX", "AUTO")]).unwrap();
        assert_eq!(
            (parquet_geo.parquet.use_parquet_geo_types, parquet_geo.parquet.writes_covering_bbox()),
            (crate::drivers::vector::parquet_options::ParquetGeoTypes::Only, false)
        );
        assert!(parquet_geo.set_creation_options("out.parquet", [("USE_PARQUET_GEO_TYPES", "MAYBE")]).is_err());
        assert!(parquet.set_creation_options("out.parquet", [("GEOMETRY_NAME", "")]).is_err());
        assert!(csv.set_creation_options("points.csv", [("COVERING_BBOX_NAME", "bb")]).is_err());
        // Other formats' names are accepted and ignored on a GeoParquet output, as on any other.
        parquet.set_creation_options("out.parquet", [("RFC7946", "YES"), ("SEPARATOR", "TAB"), ("ROW_GROUP_SIZE", "7")]).unwrap();
        assert_eq!(parquet.parquet.row_group_size, 7);
        assert!(parquet.set_creation_options("out.parquet", [("NO_SUCH_OPTION", "1")]).is_err());
        let mut gml = VectorWriteOptions::default();
        gml.set_creation_options("out.gml", [("SRSNAME_FORMAT", "SHORT"), ("COMPOUND_CURVE", "CURVE")]).unwrap();
        assert_eq!(gml.gml.srs_name_format, crate::GmlSrsNameFormat::Short);
        assert_eq!(gml.gml.compound_curve, crate::GmlCompoundCurve::Curve);
        gml.set_creation_options("out.gml", [("RFC7946", "YES"), ("COMPOUND_CURVE", "COMPOSITE_CURVE")]).unwrap();
        assert_eq!(gml.gml.compound_curve, crate::GmlCompoundCurve::CompositeCurve);
        assert!(gml.set_creation_options("out.gml", [("COMPOUND_CURVE", "BOGUS")]).is_err());
        assert!(gml.set_creation_options("out.gml", [("SRSNAME_FORMAT", "BOGUS")]).is_err());
        assert!(csv.set_creation_options("points.csv", [("COMPOUND_CURVE", "CURVE")]).is_err());
        assert!(csv.set_creation_options("points.csv", [("ROW_GROUP_SIZE", "10")]).is_err());
        // CSV's open options do nothing on a write: they are not layer creation options.
        let open_only = csv.set_creation_options("points.csv", [("X_POSSIBLE_NAMES", "lon")]).unwrap_err();
        assert!(open_only.to_string().contains("unknown layer creation option 'X_POSSIBLE_NAMES'"), "{open_only}");
        let unknown = tiles.set_creation_options("out.bin", [("SEPARATOR", "TAB")]).unwrap_err();
        assert!(unknown.to_string().contains("unknown layer creation option 'SEPARATOR'"), "{unknown}");
    }

    /// An unknown COMPRESS creation option fails cleanly for both GTiff and COG without publishing
    /// a file, even when SPARSE_OK is also set.
    #[test]
    fn unknown_compression_creation_option_fails_without_publishing() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![0; 4]),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (name, driver) in [("gtiff.tif", crate::formats::RasterDriver::GTiff), ("cog.tif", crate::formats::RasterDriver::Cog)] {
            let path = dir.path().join(name);
            let options = super::RasterWriteOptions {
                driver: Some(driver),
                creation_options: vec![("COMPRESS".into(), "UNKNOWN".into()), ("SPARSE_OK".into(), "YES".into())],
                ..Default::default()
            };
            let _ = crate::warnings::take();
            let error = super::write_raster(&raster, path.to_str().unwrap(), &options).unwrap_err();
            assert!(matches!(error, crate::Error::InvalidArgument(_)), "{name}: {error}");
            assert!(error.to_string().contains("unknown compression"), "{name}: {error}");
            assert!(!path.exists(), "{name}: no file is published");
        }
    }

    /// The errors of writers name their output as `vfs::shown_local_path` shows it: a location
    /// without its userinfo, query and fragment, and a local name, `?` included, as given. These
    /// are the refusal of an output that is not local, an output whose format the name does not
    /// tell (a query hides its extension), and a point cloud file that cannot be created.
    #[test]
    fn write_errors_name_outputs_without_their_credentials() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![0; 4]),
        )
        .unwrap();
        let dataset = super::RasterDataset::new(raster.clone(), false);
        let layer = crate::Layer::new("layer");
        let layers = std::slice::from_ref(&layer);
        let dir = tempfile::tempdir().unwrap();
        let local = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let mut errors: Vec<(String, String, crate::Error)> = Vec::new();
        let mut check = |entry: &str, name: &str, shown: &str, result: crate::Result<()>| {
            errors.push((format!("{entry}('{name}')"), shown.to_string(), result.expect_err(entry)));
        };
        // Outputs that are not local, which are refused, and names whose query hides the extension:
        // names terrio reads as local paths, and the names of in-memory writes.
        let literal = local("cut.tif?token=literal");
        for (name, shown) in [
            ("https://example.com/out.tif?sig=FAKE-TOKEN", "https://example.com/out.tif?<redacted>"),
            ("https://user:FAKE-TOKEN@example.com/out.tif", "https://example.com/out.tif"),
            ("/vsis3/bucket/out.tif?X-Amz-Signature=FAKE-TOKEN", "/vsis3/bucket/out.tif?<redacted>"),
            ("gcs://bucket/out.tif?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/out.tif?<redacted>"),
            (literal.as_str(), literal.as_str()),
        ] {
            check("write_raster", name, shown, super::write_raster(&raster, name, &Default::default()));
        }
        for (name, shown) in [
            ("https://example.com/out.tif?sig=FAKE-TOKEN", "https://example.com/out.tif?<redacted>"),
            ("/vsis3/bucket/out.tif?X-Amz-Signature=FAKE-TOKEN", "/vsis3/bucket/out.tif?<redacted>"),
            (literal.as_str(), literal.as_str()),
        ] {
            check("write_raster_bytes", name, shown, crate::memory::write_raster_bytes(&dataset, name, &Default::default()).map(drop));
        }
        for (name, shown) in [
            ("https://example.com/out.geojson?sig=FAKE-TOKEN", "https://example.com/out.geojson?<redacted>"),
            ("gcs://bucket/out.geojson?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/out.geojson?<redacted>"),
        ] {
            check("write_vector", name, shown, super::write_vector(layers, name, &Default::default()));
            check("write_vector_bytes", name, shown, crate::memory::write_vector_bytes(layers, name, &Default::default()).map(drop));
            let writer = crate::stream::FeatureWriter::create(name, &layer, None, &Default::default());
            check("FeatureWriter::create", name, shown, writer.map(drop));
        }
        #[cfg(feature = "pointcloud")]
        {
            use crate::pointcloud::{self, ConvertOptions, Dimension, PointCloud, PointWriteOptions, PointWriter, Values};
            let xyz = ["x", "y", "z"].map(|axis| Dimension::new(axis, Values::F64(vec![0.0])));
            let cloud = PointCloud::new(xyz.into(), Default::default());
            let ftp = "ftp://user:FAKE-TOKEN@example.com/missing/out.las";
            let literal = local("missing/cut?token=literal.las");
            for (name, shown) in [
                ("https://example.com/out.las?sig=FAKE-TOKEN", "https://example.com/out.las?<redacted>"),
                ("gcs://bucket/out.las?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/out.las?<redacted>"),
                // A local path, whose directory does not exist: the file cannot be created.
                (ftp, "ftp://example.com/missing/out.las"),
                (literal.as_str(), literal.as_str()),
            ] {
                check("write_points", name, shown, pointcloud::write_points(&cloud, name, &PointWriteOptions::default()));
                check("PointWriter::create", name, shown, PointWriter::create(name, &cloud, &PointWriteOptions::default()).map(drop));
            }
            let append = ConvertOptions { append: true, ..Default::default() };
            let las = "gcs://bucket/out.las?X-Goog-Signature=FAKE-TOKEN";
            check("convert(append)", las, "gcs://bucket/out.las?<redacted>", pointcloud::convert("in.las", las, &append));
            let tif = "gcs://bucket/out.tif?X-Goog-Signature=FAKE-TOKEN";
            check("convert", tif, "gcs://bucket/out.tif?<redacted>", pointcloud::convert("in.las", tif, &Default::default()));
            let ept = "https://example.com/ept.json?sig=FAKE-TOKEN";
            check("append_points", ept, "https://example.com/ept.json?<redacted>", pointcloud::append_points(ept, &[], &append));
            let bounded = PointWriteOptions { ept_bounds: Some([0.0, 0.0, 0.0, 1.0, 1.0, 1.0]), ..Default::default() };
            let _ = crate::warnings::take();
            check("write_points(ept_bounds)", ftp, "ftp://example.com/missing/out.las", pointcloud::write_points(&cloud, ftp, &bounded));
            let warning = "'ftp://example.com/missing/out.las': the EPT bounds apply to EPT datasets only, and are ignored";
            assert_eq!(crate::warnings::take(), [warning]);
            let local_zip_ept = "ept:///vsizip/{/tmp/a.zip}/cut?token=literal/ept.json";
            check(
                "EptReader::open(local zip)",
                local_zip_ept,
                "/vsizip/{/tmp/a.zip}/cut?token=literal/ept.json",
                pointcloud::ept::EptReader::open(local_zip_ept).map(drop),
            );
            let remote_zip_ept = "ept:///vsizip/{https://user:FAKE-TOKEN@example.com/a.zip?sig=FAKE-TOKEN}/cut?token=literal/ept.json";
            check(
                "EptReader::open(remote zip)",
                remote_zip_ept,
                "/vsizip/{https://example.com/a.zip?<redacted>",
                pointcloud::ept::EptReader::open(remote_zip_ept).map(drop),
            );
            let local_zip_out = "/vsizip/{/tmp/a.zip}/cut?token=literal.out";
            check("convert(local zip)", local_zip_out, local_zip_out, pointcloud::convert("in.las", local_zip_out, &Default::default()));
            check("convert(append, local zip)", local_zip_out, local_zip_out, pointcloud::convert("in.las", local_zip_out, &append));
        }
        #[cfg(feature = "gdal")]
        {
            let ftp_gdb = "ftp://user:FAKE-TOKEN@example.com/missing/out.gdb";
            check(
                "write_vector(gdal)",
                ftp_gdb,
                "ftp://example.com/missing/out.gdb",
                super::write_vector(layers, ftp_gdb, &Default::default()),
            );
        }
        for (call, shown, error) in errors {
            let message = error.to_string();
            assert!(message.contains(&format!("'{shown}'")) && !message.contains("FAKE-TOKEN"), "{call}: {message}");
        }
    }

    /// COG writes with SPARSE_OK=YES warn and store every tile.
    #[test]
    fn sparse_cog_warns_and_writes_every_tile() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig {
                cols: 2,
                rows: 2,
                bands: 1,
                data_type: crate::raster::DataType::U8,
                nodata: 0.,
                ..Default::default()
            },
            crate::raster::RasterData::U8(vec![0; 4]),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.tif");
        let options = super::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Cog),
            creation_options: vec![("COMPRESS".into(), "DEFLATE".into()), ("SPARSE_OK".into(), "YES".into())],
            ..Default::default()
        };
        let _ = crate::warnings::take();
        super::write_raster(&raster, path.to_str().unwrap(), &options).unwrap();
        assert_eq!(crate::warnings::take(), ["SPARSE_OK is not supported for COGs: every tile is written"]);
        let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(std::fs::read(&path).unwrap())).unwrap();
        let tables = crate::geotiff::ChunkTables::read(&mut decoder).unwrap();
        assert!(!tables.counts.is_empty());
        assert!(tables.counts.iter().all(|&count| count > 0), "every tile is stored");
    }

    /// A file no driver reads names its path once, with the fallback hint after the reason.
    #[test]
    fn unrecognized_format_names_its_path_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "not geospatial\n").unwrap();
        // The hint is shown only while the wbvector fallback is off: pin that, whatever the environment.
        crate::config::push_scope([("TERRIO_WBVECTOR_FALLBACK".to_string(), None)].into());
        let opened = super::open_local(path.to_str().unwrap(), &crate::VectorOpenOptions::default());
        crate::config::pop_scope();
        let Err(error) = opened else {
            panic!("a text file opened as a dataset");
        };
        let message = error.to_string();
        assert_eq!(message.matches("format not recognized").count(), 1, "{message}");
        assert_eq!(message.matches("notes.txt").count(), 1, "{message}");
        assert!(message.contains("TERRIO_WBVECTOR_FALLBACK=YES"), "{message}");
    }

    #[test]
    fn optional_geojson_reader_retains_its_default_crs() {
        use super::{Dataset, VectorDriver, wbvector_dataset};
        let layer = crate::Layer::new("layer");
        assert!(layer.crs_epsg().is_none());
        let Dataset::Vector(dataset) = wbvector_dataset(layer, "points.geojson", &Default::default(), VectorDriver::GeoJSON).unwrap()
        else {
            panic!("not a vector")
        };
        assert_eq!(dataset.layers[0].crs_epsg(), Some(4326));
    }

    /// GDAL 3.13.3's NBITS item remains visible beside other IMAGE_STRUCTURE items.
    #[test]
    fn inherited_width_is_found_after_other_image_structure_domains() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![7; 4]),
        )
        .unwrap();
        let mut ds = super::RasterDataset::new(raster, false);
        ds.metadata_domains.push((Some(0), "IMAGE_STRUCTURE".into(), vec![("COMPRESSION".into(), "DEFLATE".into())]));
        ds.metadata_domains.push((None, "EMPTY_DATASET".into(), Vec::new()));
        ds.metadata_domains.push((Some(0), "EMPTY_BAND".into(), Vec::new()));
        ds.set_sample_bits(4);
        assert_eq!(ds.metadata_domains.iter().filter(|(band, domain, _)| *band == Some(0) && domain == "IMAGE_STRUCTURE").count(), 1);
        let items = &ds.metadata_domains.iter().find(|(band, domain, _)| *band == Some(0) && domain == "IMAGE_STRUCTURE").unwrap().2;
        assert!(items.contains(&("COMPRESSION".into(), "DEFLATE".into())));
        assert!(items.contains(&("NBITS".into(), "4".into())));
        assert!(ds.metadata_domains.iter().any(|(band, domain, items)| band.is_none() && domain == "EMPTY_DATASET" && items.is_empty()));
        assert!(ds.metadata_domains.iter().any(|(band, domain, items)| *band == Some(0) && domain == "EMPTY_BAND" && items.is_empty()));
        let options = super::RasterWriteOptions::default().inherited_from(&ds, Some(crate::formats::RasterDriver::GTiff));
        assert!(options.creation_options.iter().any(|(key, value)| key == "NBITS" && value == "4"));
    }

    #[test]
    fn alpha_option_parser_agrees_across_palette_inheritance_and_tiff_writing() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 2, data_type: crate::raster::DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![0, 1, 1, 0, 255, 128, 0, 255]),
        )
        .unwrap();
        let mut ds = super::RasterDataset::new(raster, false);
        ds.color_table = vec![[255, 0, 0, 255], [0, 255, 0, 255]];
        ds.band_metadata = vec![
            super::BandMetadata { color_interp: Some("Palette".into()), ..Default::default() },
            super::BandMetadata { color_interp: Some("Alpha".into()), ..Default::default() },
        ];
        let dir = tempfile::tempdir().unwrap();

        for (name, creation_options, expect_alpha) in [
            ("padded_yes", vec![("ALPHA", " YES ")], true),
            ("padded_non_premultiplied", vec![("ALPHA", " non-premultiplied ")], true),
            ("last_option_enables", vec![("ALPHA", "NO"), ("alpha", " yes ")], true),
            ("explicit_opt_out", vec![("ALPHA", "NO")], false),
            ("last_option_disables", vec![("ALPHA", "YES"), ("ALPHA", " no ")], false),
        ] {
            let opts = super::RasterWriteOptions {
                creation_options: creation_options.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
                ..Default::default()
            };
            let inherited = opts.inherited_from(&ds, Some(crate::formats::RasterDriver::GTiff));
            let tiff_opts = crate::drivers::gtiff_write::TiffOptions::from_write_options(&inherited, false, None).unwrap().unwrap();
            assert_eq!(tiff_opts.alpha, expect_alpha, "{name}: TiffOptions::alpha");
            assert_eq!(!inherited.color_table.is_empty(), expect_alpha, "{name}: inherited color_table");

            let out_path = dir.path().join(format!("{name}.tif"));
            super::write_raster_dataset(&ds, out_path.to_str().unwrap(), &opts).unwrap();
            let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(&out_path).unwrap()).unwrap();
            let photometric = dec.find_tag_unsigned::<u16>(tiff::tags::Tag::PhotometricInterpretation).unwrap();
            let extra_samples = dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::ExtraSamples).unwrap();
            let reopened = super::open_raster(out_path.to_str().unwrap()).unwrap();
            assert_eq!(!reopened.color_table.is_empty(), expect_alpha, "{name}: written color_table");
            if expect_alpha {
                assert_eq!((photometric, extra_samples), (Some(3), Some(vec![2])), "{name}: TIFF layout");
                assert_eq!(reopened.band_color_interp(1), "Palette", "{name}: band 1");
                assert_eq!(reopened.band_color_interp(2), "Alpha", "{name}: band 2");
            } else {
                assert_eq!((photometric, extra_samples), (Some(1), Some(vec![0])), "{name}: TIFF layout");
                assert_eq!(reopened.band_color_interp(1), "Gray", "{name}: band 1");
            }
        }
    }

    #[test]
    fn unknown_driver_does_not_apply_tiff_palette_demotion() {
        let raster = crate::raster::Raster::from_data_native(
            crate::raster::RasterConfig { cols: 2, rows: 2, bands: 2, data_type: crate::raster::DataType::U8, ..Default::default() },
            crate::raster::RasterData::U8(vec![0, 1, 1, 0, 255, 128, 0, 255]),
        )
        .unwrap();
        let mut ds = super::RasterDataset::new(raster, false);
        let palette = vec![[255, 0, 0, 255], [0, 255, 0, 255]];
        ds.color_table = palette.clone();
        ds.band_metadata = vec![
            super::BandMetadata { color_interp: Some("Palette".into()), color_table: palette.clone(), ..Default::default() },
            super::BandMetadata { color_interp: Some("Alpha".into()), ..Default::default() },
        ];
        let opts = super::RasterWriteOptions { creation_options: vec![("ALPHA".into(), "NO".into())], ..Default::default() };
        let inherited = opts.inherited_from(&ds, None);
        assert_eq!(inherited.color_table, palette);
        assert_eq!(inherited.band_metadata[0].color_interp.as_deref(), Some("Palette"));
        assert_eq!(inherited.band_metadata[0].color_table, palette);
    }

    #[test]
    fn a_misspelled_layer_name_beside_a_valid_one_is_refused() {
        let options =
            |names: &[&str]| crate::VectorOpenOptions { layers: names.iter().map(|n| n.to_string()).collect(), ..Default::default() };
        let layers = || vec![crate::Layer::new("roads"), crate::Layer::new("rivers")];
        let kept = super::select_layers(layers(), "/data/map.kml", &options(&["rivers"])).unwrap();
        assert_eq!(kept.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["rivers"]);
        let error = super::select_layers(layers(), "/data/map.kml", &options(&["roads", "rivres"])).unwrap_err();
        assert_eq!(error.to_string(), "no layer named rivres (layers: roads, rivers)");
        // A single layer also answers to the file's name.
        let single = super::select_layers(vec![crate::Layer::new("layer")], "/data/map.geojson", &options(&["map"])).unwrap();
        assert_eq!(single.len(), 1);
        assert!(super::layer_selection(&["roads".into(), "x".into()], &["roads"], None, false).is_err());
    }

    #[test]
    fn layer_selection_names_a_remote_file_without_its_query() {
        let select = |name: &str, path: &str| super::layer_selection(&[name.to_string()], &["pts"], Some(path), false).is_ok();
        for path in [
            "https://h/data.gpkg",
            "https://h/data.gpkg?v=1.2",
            "https://h/data.gpkg?sig=a/y#p",
            "https://h/data.zip?sig=a/y",
            "https://h/data.gdb/",
        ] {
            assert!(select("data", path), "{path}");
        }
        // A local name keeps its `?` and `#`.
        assert!(select("data#1", "dir/data#1.gpkg") && select("data?1", "dir/data?1.gpkg"));
        assert!(!select("data", "https://h/other.gpkg?sig=a/data"));
    }

    #[test]
    fn layer_selection_preserves_order_and_rejects_aliases_for_multiple_layers() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let available = ["roads", "rivers"];
        let select = |n: &[&str]| super::layer_selection(&names(n), &available, Some("map.kml"), false);
        assert_eq!(select(&[]).unwrap(), [true, true]);
        assert_eq!(select(&["rivers", "roads", "roads"]).unwrap(), [true, true]);
        assert_eq!(select(&["rivers"]).unwrap(), [false, true]);
        assert_eq!(select(&["roads", "map"]).unwrap_err().to_string(), "no layer named map (layers: roads, rivers)");
        assert!(super::layer_selection(&names(&[""]), &["roads"], None, false).is_err());
        for selector in [crate::ops::render::select_layers, crate::ops::vector_filter::select_layers] {
            let layers = || available.iter().map(|n| crate::Layer::new(*n)).collect();
            assert_eq!(selector(layers(), &[]).unwrap().len(), 2);
            assert_eq!(selector(layers(), &names(&["rivers"])).unwrap()[0].name, "rivers");
            assert_eq!(
                selector(layers(), &names(&["roads", "missing"])).unwrap_err().to_string(),
                "no layer named missing (layers: roads, rivers)"
            );
        }
    }

    #[test]
    fn resource_errors_name_the_remote_source_without_cached_paths_or_queries() {
        let local = "/private/cache/input.hdf";
        let error = super::naming_dataset(
            crate::Error::ResourceLimit(format!("budget exceeded at {local}")),
            "https://example.com/input.hdf?signature=secret",
            local,
        );
        assert!(matches!(&error, crate::Error::ResourceLimit(_)));
        assert_eq!(error.to_string(), "budget exceeded at https://example.com/input.hdf");
        for path in [
            "https://user:PRIVATE@example.com/input.hdf?signature=secret",
            "/vsizip/https://user:PRIVATE@example.com/input.zip/roads.gpkg?signature=secret",
        ] {
            let error = super::naming_dataset(crate::Error::InvalidData(format!("invalid data at {local}")), path, local).to_string();
            assert!(error.contains("example.com/input"), "{error}");
            assert!(!error.contains("PRIVATE"), "{error}");
            assert!(!error.contains("user:"), "{error}");
            assert!(!error.contains("secret"), "{error}");
            assert!(!error.contains(local), "{error}");
        }
    }

    #[test]
    fn extracted_sidecar_and_directory_errors_hide_the_private_root() {
        for copy in ["/private/extracted/roads.dbf", "/private/extracted"] {
            let error = super::naming_dataset_copy(
                crate::Error::InvalidData(format!("invalid data at {copy}")),
                "/vsizip/input.zip/roads.shp",
                "/private/extracted/roads.shp",
                Some("/private/extracted"),
            );
            assert!(error.to_string().contains("/vsizip/input.zip/roads.shp"));
            assert!(!error.to_string().contains("/private/extracted"));
        }
    }

    #[test]
    fn vector_archive_member_refusals_name_the_requested_location() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input #2.zip");
        let members: &[&str] = if cfg!(feature = "sqlite") { &["README.txt", "broken.gpkg"] } else { &["README.txt"] };
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for member in members {
            writer.start_file(*member, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(b"not a dataset").unwrap();
        }
        writer.finish().unwrap();
        for member in members {
            let requested = format!("/vsizip/{}/{member}", path.display());
            let open_error = super::open_vector_native(&requested, &Default::default()).unwrap_err().to_string();
            let list_error = super::list_layers_native(&requested).unwrap_err().to_string();
            for error in [open_error, list_error] {
                assert!(error.contains(&requested), "{error}");
                assert!(!error.contains("terrio-"), "an extraction path leaked: {error}");
            }
        }
    }

    #[test]
    fn malformed_archive_geojson_crs_is_not_replaced_by_fallback() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        writer.start_file("data.geojson", zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(br#"{"type":"FeatureCollection","crs":{},"features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[0,0]}}]}"#).unwrap();
        writer.finish().unwrap();
        let requested = format!("/vsizip/{}/data.geojson", path.display());
        let error = super::open_vector(&requested, &Default::default()).unwrap_err();
        assert!(crate::drivers::vector::geojson::is_crs_refusal(&error), "{error}");
        assert!(error.to_string().contains(&requested), "{error}");
    }

    #[test]
    fn local_archive_diagnostic_names_keep_literal_punctuation() {
        for suffix in [" #2", "?notes"] {
            let requested = format!("/vsizip/input{suffix}.zip/roads.gpkg");
            let error = super::naming_dataset(crate::Error::Unsupported("bad format in /private/copy".into()), &requested, "/private/copy");
            assert_eq!(error.to_string(), format!("bad format in {requested}"));
        }
        let error = super::naming_dataset(
            crate::Error::Unsupported("bad format in /private/copy".into()),
            "/vsizip/input.zip?sig=PRIVATE/roads.gpkg",
            "/private/copy",
        );
        assert_eq!(error.to_string(), "bad format in /vsizip/input.zip?<redacted>");
    }

    #[cfg(feature = "grib")]
    #[test]
    fn extensionless_raster_resource_refusals_are_terminal() {
        if std::env::var("TERRIO_GRIB_MAX_POINTS").as_deref() != Ok("1") {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "dataset::tests::extensionless_raster_resource_refusals_are_terminal"])
                .env("TERRIO_GRIB_MAX_POINTS", "1")
                .output()
                .unwrap();
            assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/grib/temperature.grib2"), &path).unwrap();
        let result = crate::open(path.to_str().unwrap());
        assert!(matches!(result, Err(crate::Error::ResourceLimit(_))), "{result:?}");
    }

    /// The memory the process can use is known on the systems whose memory is read, and is in
    /// the range of a machine's.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn usable_memory_is_known_and_plausible() {
        let bytes = crate::usable_memory().expect("the memory the process can use");
        assert!((1 << 24..=1 << 50).contains(&bytes), "{bytes} bytes");
    }

    /// On Windows, the memory a process can use is held to the process and job memory limits of
    /// the job object it is in, and a window read past them is refused before its buffer is
    /// allocated. Run in a process of its own: a process cannot leave a job.
    #[cfg(windows)]
    #[test]
    fn a_job_memory_limit_is_part_of_the_usable_memory() {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        const CHILD: &str = "TERRIO_TEST_JOB_MEMORY_LIMIT";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "dataset::tests::a_job_memory_limit_is_part_of_the_usable_memory", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success() && out.contains("1 passed"), "{out}{}", String::from_utf8_lossy(&child.stderr));
            return;
        }
        let unlimited = crate::usable_memory().expect("the memory the process can use");
        // A raster of 256 MiB of samples, a few KiB compressed, written before the limits apply.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.tif");
        let (cols, rows) = (8192, 8192);
        let config = crate::raster::RasterConfig { cols, rows, bands: 1, data_type: crate::DataType::F32, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(config, crate::raster::RasterData::F32(vec![1.5; cols * rows])).unwrap();
        let options = crate::RasterWriteOptions { compression: Some("DEFLATE".into()), tile_size: Some(512), ..Default::default() };
        crate::write_raster(&raster, path.to_str().unwrap(), &options).unwrap();
        drop(raster);

        // SAFETY: null arguments create an unnamed job object with default security.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        assert!(!raw.is_null(), "{}", std::io::Error::last_os_error());
        // SAFETY: `raw` is a job handle this process now owns, closed when `_job` drops.
        let _job = unsafe { OwnedHandle::from_raw_handle(raw) };
        let set_limits = |flags, process: usize, job: usize| {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = flags;
            limits.ProcessMemoryLimit = process;
            limits.JobMemoryLimit = job;
            // SAFETY: `raw` is a live job handle, and the input has the layout and size of this
            // information class.
            let set = unsafe {
                SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&limits).cast(),
                    size_of_val(&limits) as u32,
                )
            };
            assert_ne!(set, 0, "{}", std::io::Error::last_os_error());
        };
        set_limits(JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY, 192 << 20, 512 << 20);
        // SAFETY: both handles are valid in this process.
        let assigned = unsafe { AssignProcessToJobObject(raw, GetCurrentProcess()) };
        assert_ne!(assigned, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(crate::usable_memory(), Some((192u64 << 20).min(unlimited)));

        let mut lazy = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let options = crate::WindowOptions::default();
        let refused = lazy.read_window(crate::Window::full(cols, rows), &options);
        assert!(matches!(&refused, Err(crate::Error::ResourceLimit(m)) if m.contains("memory the process can use")), "{refused:?}");
        // A window that fits is read.
        let window = lazy.read_window(crate::Window::new(0, 0, 4096, 4096), &options).unwrap();
        let crate::raster::RasterData::F32(values) = &window.raster.data else { panic!("Float32 samples") };
        assert!(values.iter().all(|&v| v == 1.5));

        // The job's limit alone.
        set_limits(JOB_OBJECT_LIMIT_JOB_MEMORY, 0, 512 << 20);
        assert_eq!(crate::usable_memory(), Some((512u64 << 20).min(unlimited)));
    }

    /// The memory a process can use counts its cgroup's limit and those of the groups above it
    /// (version 2's `memory.max`, version 1's `memory.limit_in_bytes`), as GDAL's
    /// `CPLGetPhysicalRAM` does: in a 2 GiB cgroup on a machine of 32 GiB without an address-space
    /// limit (a container), the cgroup's limit is what refuses a window between the two. Read from
    /// files given here, not the machine's.
    #[test]
    fn a_cgroup_limit_is_part_of_the_usable_memory() {
        use super::fallible::physical_memory;
        let machine = |files: &[(&str, &str)]| -> Option<u64> {
            let files: std::collections::HashMap<String, String> =
                files.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect();
            // The groups' paths as the reader joins them, a slash doubled or not.
            physical_memory(&|path: &str| files.get(&path.replace("//", "/")).cloned())
        };
        let meminfo = ("/proc/meminfo", "MemTotal:       33554432 kB\nMemFree:         1048576 kB\n");
        let v2 = |group: &str, parent: &str| {
            machine(&[
                meminfo,
                ("/proc/self/cgroup", "0::/user.slice/app.slice/run-1.scope\n"),
                ("/sys/fs/cgroup/user.slice/app.slice/run-1.scope/memory.max", group),
                ("/sys/fs/cgroup/user.slice/app.slice/memory.max", parent),
                ("/sys/fs/cgroup/user.slice/memory.max", "max\n"),
            ])
        };
        assert_eq!(v2("2147483648\n", "max\n"), Some(2 << 30), "the process's group");
        assert_eq!(v2("max\n", "1073741824\n"), Some(1 << 30), "a group above it");
        assert_eq!(v2("max\n", "max\n"), Some(32 << 30), "no limit: the machine's memory");
        assert_eq!(v2("68719476736\n", "max\n"), Some(32 << 30), "a limit past the machine's memory");
        let v1 = machine(&[
            meminfo,
            ("/proc/self/cgroup", "12:cpu,cpuacct:/docker/1\n4:memory:/docker/1\n0::/\n"),
            ("/sys/fs/cgroup/memory/docker/1/memory.limit_in_bytes", "536870912\n"),
            ("/sys/fs/cgroup/memory/docker/memory.limit_in_bytes", "9223372036854771712\n"),
            ("/sys/fs/cgroup/memory/memory.limit_in_bytes", "9223372036854771712\n"),
        ]);
        assert_eq!(v1, Some(512 << 20), "cgroup version 1");
        assert_eq!(machine(&[meminfo]), Some(32 << 30), "no cgroup file");
        assert_eq!(machine(&[]), None, "no /proc");
    }

    /// A raster only `wbraster`'s detection recognises (an Esri ASCII grid named
    /// `.txt`) is refused unless the option allows the fallback.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn unknown_formats_do_not_reach_wbraster() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grid.txt");
        std::fs::write(&path, "ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9999\n1 2\n3 4\n").unwrap();
        let path = path.to_str().unwrap();
        let err = crate::open_raster(path).unwrap_err().to_string();
        assert!(err.contains("format not recognized by terrio's drivers"), "{err}");
        assert!(!err.contains("TERRIO_WBRASTER_FALLBACK"), "{err}");
        crate::config::push_scope([("TERRIO_WBRASTER_FALLBACK".to_string(), Some("YES".to_string()))].into());
        let opened = crate::open_raster(path);
        crate::config::pop_scope();
        let ds = opened.expect("wbraster reads the grid when the option allows it");
        assert_eq!((ds.raster.cols, ds.raster.rows), (2, 2));
    }

    /// GeoParquet without its extension is found by its magic number when the option allows the
    /// fallback, and read by terrio's driver.
    #[cfg(all(feature = "parquet", not(feature = "gdal")))]
    #[test]
    fn geoparquet_is_detected_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("places.payload");
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/parquet_zstd/zstd_v1.parquet"), &path).unwrap();
        let path = path.to_str().unwrap();
        assert!(crate::open(path).is_err());
        crate::config::push_scope([("TERRIO_WBVECTOR_FALLBACK".to_string(), Some("YES".to_string()))].into());
        let opened = crate::open(path);
        let options = crate::VectorOpenOptions { spatial_filter: Some((-5.5, -2.5, 5.5, 2.5)), ..Default::default() };
        let filtered = super::open_local(path, &options);
        crate::config::pop_scope();
        let crate::Dataset::Vector(v) = opened.unwrap() else { panic!("not a vector") };
        assert_eq!((v.driver, v.layers[0].len()), (crate::formats::VectorDriver::Parquet, 500));
        let crate::Dataset::Vector(v) = filtered.unwrap() else { panic!("not a vector") };
        assert_eq!(v.layers[0].len(), 30);
    }

    /// A vector file only `wbvector`'s detection recognises (GPX named `.payload`) is refused
    /// unless the option allows the fallback.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn unknown_formats_do_not_reach_wbvector() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.payload");
        std::fs::write(
            &path,
            r#"<?xml version="1.0"?><gpx version="1.1" creator="t" xmlns="http://www.topografix.com/GPX/1/1"><wpt lat="1.5" lon="2.5"><name>a</name></wpt></gpx>"#,
        )
        .unwrap();
        let path = path.to_str().unwrap();
        let err = crate::open(path).unwrap_err().to_string();
        assert!(err.contains("TERRIO_WBVECTOR_FALLBACK"), "{err}");
        crate::config::push_scope([("TERRIO_WBVECTOR_FALLBACK".to_string(), Some("YES".to_string()))].into());
        let opened = crate::open(path);
        crate::config::pop_scope();
        match opened.expect("wbvector reads the GPX file when the option allows it") {
            crate::Dataset::Vector(v) => assert_eq!(v.layers[0].features.len(), 1),
            crate::Dataset::Raster(_) => panic!("a raster"),
        }
    }

    /// `open_raster` (eager or lazy) and `validate_cog` (with either reader) name a local file
    /// that is missing, or a directory, in their errors, once: the operating system's messages
    /// name no file. A missing file stays an I/O error of kind `NotFound` (`NotFoundError` in
    /// Python), and a directory an I/O error of `validate_cog`, which reads it as a file. A VRT
    /// whose source is missing is not named: the error is the source's.
    #[test]
    fn local_open_errors_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("directory.tif")).unwrap();
        let gdal = crate::CogValidationOptions { profile: crate::CogValidationProfile::Gdal, ..Default::default() };
        // A lazy open of a missing `.tif` falls back to the eager open, which names it; a missing
        // `.vrt` is opened by the VRT reader.
        for name in ["missing.tif", "missing.vrt", "directory.tif"] {
            let path = dir.path().join(name);
            let path = path.to_str().unwrap();
            let errors = [
                ("open_raster", crate::open_raster(path).err()),
                ("open_raster_lazy", crate::open_raster_lazy(path).err()),
                ("validate_cog", crate::validate_cog(path, false).err()),
                ("validate_cog, GDAL profile", crate::validate_cog_with_options(path, &gdal).err()),
            ];
            for (entry, error) in errors {
                let error = error.unwrap_or_else(|| panic!("{entry}('{path}') succeeded"));
                assert_eq!(error.to_string().matches(path).count(), 1, "{entry}: {error}");
                if name.starts_with("missing") {
                    assert!(matches!(&error, crate::Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{entry}: {error:?}");
                } else if entry.starts_with("validate_cog") {
                    assert!(matches!(error, crate::Error::Io(_)), "{entry}: {error:?}");
                }
            }
        }
        let vrt = dir.path().join("source.vrt");
        let source = r#"<SourceFilename relativeToVRT="1">absent.tif</SourceFilename><SourceBand>1</SourceBand>
            <SrcRect xOff="0" yOff="0" xSize="4" ySize="4"/><DstRect xOff="0" yOff="0" xSize="4" ySize="4"/>"#;
        let band = format!(r#"<VRTRasterBand dataType="Byte" band="1"><SimpleSource>{source}</SimpleSource></VRTRasterBand>"#);
        std::fs::write(&vrt, format!(r#"<VRTDataset rasterXSize="4" rasterYSize="4">{band}</VRTDataset>"#)).unwrap();
        let error = crate::open_raster(vrt.to_str().unwrap()).err().unwrap().to_string();
        assert!(error.contains("absent.tif") && !error.contains("source.vrt"), "{error}");
    }

    /// A file of a format only a vendor's SDK reads is refused with what to do instead, and not with
    /// an option that would not help.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn formats_that_need_a_vendor_sdk_are_refused_with_a_way_to_convert_them() {
        let dir = tempfile::tempdir().unwrap();
        let message = |name: &str, any: bool| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"\x65\x02\x01\x01 not a dataset").unwrap();
            let path = path.to_str().unwrap();
            let error = if any { crate::open(path).err() } else { crate::open_raster(path).err() };
            let error = error.unwrap();
            assert!(matches!(error, crate::Error::Unsupported(_)), "{error}");
            error.to_string()
        };
        for any in [true, false] {
            for (name, format) in [("a.ecw", "ECW"), ("A.ECW", "ECW"), ("a.sid", "MrSID")] {
                let shown = message(name, any);
                assert!(
                    shown.contains(&format!("{name}': format not recognized by terrio's drivers: {format} is a proprietary")),
                    "{shown}"
                );
                assert!(shown.ends_with(&format!("a GDAL build with the {format} driver")), "{shown}");
                assert_eq!(shown.matches("not recognized").count(), 1, "{shown}");
            }
            assert!(!message("a.unknown", any).contains("proprietary"));
            // The fallbacks that detect a format by its content do not find one either.
            for option in ["TERRIO_WBRASTER_FALLBACK", "TERRIO_WBVECTOR_FALLBACK"] {
                for name in ["a.ecw", "a.sid"] {
                    let expected = message(name, any);
                    crate::config::push_scope([(option.to_string(), Some("YES".to_string()))].into());
                    let shown = message(name, any);
                    crate::config::pop_scope();
                    assert_eq!(shown, expected, "{option}");
                }
            }
        }
        assert!(message("a.unknown", true).contains("TERRIO_WBVECTOR_FALLBACK"));
    }

    /// Catches an unrecognized local file whose name matches a location spelling with userinfo
    /// exposing credentials or duplicating the path in `open_local`'s fallback branches, while
    /// preserving ordinary local file names as given (both with and without
    /// `TERRIO_WBVECTOR_FALLBACK=YES`).
    #[test]
    fn unrecognized_local_locations_without_credentials_are_named_once() {
        let location = "ftp://user:FAKE-TOKEN@127.0.0.1/notes.txt";
        let shown = "ftp://127.0.0.1/notes.txt";
        let already_named = crate::Error::Unsupported(format!("'{shown}': format not recognized by terrio's drivers"));
        let unnamed = crate::Error::Raster(crate::raster::RasterError::UnknownFormat(".txt".into()));
        for with_fallback_hint in [true, false] {
            for raster_err in [&already_named, &unnamed] {
                let msg = super::unrecognized_local_format_error(location, raster_err, with_fallback_hint).to_string();
                assert!(!msg.contains("FAKE-TOKEN"), "{msg}");
                assert_eq!(msg.matches(shown).count(), 1, "{msg}");
                assert_eq!(msg.matches("format not recognized").count(), 1, "{msg}");
                assert_eq!(msg.contains("TERRIO_WBVECTOR_FALLBACK=YES"), with_fallback_hint, "{msg}");
            }
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("notes?token=literal.txt");
            std::fs::write(&path, "not geospatial\n").unwrap();
            for (fallback, expect_hint) in [(None, true), (Some("YES".to_string()), false)] {
                crate::config::push_scope([("TERRIO_WBVECTOR_FALLBACK".to_string(), fallback)].into());
                let opened = super::open_local(path.to_str().unwrap(), &crate::VectorOpenOptions::default());
                crate::config::pop_scope();
                let Err(error) = opened else {
                    panic!("a text file opened as a dataset");
                };
                let msg = error.to_string();
                assert_eq!(msg.matches("notes?token=literal.txt").count(), 1, "{msg}");
                assert_eq!(msg.matches("format not recognized").count(), 1, "{msg}");
                assert_eq!(msg.contains("TERRIO_WBVECTOR_FALLBACK=YES"), expect_hint, "{msg}");
            }
        }
    }

    /// Catches the opens of a name written as a location that terrio reads as a local path (a URL
    /// whose scheme it does not read, a `/vsi` name, an `az://` location it refuses) repeating the
    /// credentials of its query or userinfo when they do not find it: each error names it without
    /// them. (Windows file names cannot hold `?` or `:`, so its opens name some of these otherwise;
    /// with the `gdal` feature, its fallback would try such names itself.)
    #[cfg(all(unix, not(feature = "gdal")))]
    #[test]
    fn open_errors_name_unread_locations_without_their_credentials() {
        for (name, shown) in [
            ("gcs://bucket/dem.tif?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/dem.tif?<redacted>"),
            ("/vsis3_streaming/bucket/dem.tif?X-Amz-Signature=FAKE-TOKEN", "/vsis3_streaming/bucket/dem.tif?<redacted>"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.tif", "ftp://127.0.0.1/dem.tif"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.bil", "ftp://127.0.0.1/dem.bil"),
            ("gcs://bucket/cloud.las?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/cloud.las?<redacted>"),
            ("gcs://bucket/ept.json?X-Goog-Signature=FAKE-TOKEN", "gcs://bucket/ept.json?<redacted>"),
            ("az://UPPERCASE/container/dem.tif?sv=2024&sig=FAKE-TOKEN", "az://UPPERCASE/container/dem.tif?<redacted>"),
        ] {
            let errors = [
                ("open", crate::open(name).err()),
                ("open_raster", crate::open_raster(name).err()),
                ("open_raster_lazy", crate::open_raster_lazy(name).err()),
                ("open_vector", crate::open_vector(name, &crate::VectorOpenOptions::default()).err()),
                ("info_path", crate::info::info_path(name, &crate::info::InfoOptions::default()).err()),
            ];
            for (entry, error) in errors {
                let error = error.unwrap_or_else(|| panic!("{entry}('{name}') succeeded")).to_string();
                assert!(error.contains(&format!("'{shown}'")) && !error.contains("FAKE-TOKEN"), "{entry}: {error}");
            }
        }
    }

    /// Catches the format readers that word their own error about the file they open (JPEG 2000,
    /// netCDF, HDF5, Arc/Info grid, SRTM tile, Zarr store), and the errors of a subdataset name
    /// wrapping a location, repeating the credentials of a name written as a location that terrio
    /// reads as a local path; and a local file name, `?` included, named other than as given.
    #[cfg(all(unix, not(feature = "gdal"), feature = "jp2", feature = "netcdf-hdf5", feature = "zarr"))]
    #[test]
    fn reader_errors_name_unread_locations_without_their_credentials() {
        let locations = [
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.jp2", "ftp://127.0.0.1/dem.jp2"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.nc", "ftp://127.0.0.1/dem.nc"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.h5", "ftp://127.0.0.1/dem.h5"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.adf", "ftp://127.0.0.1/dem.adf"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.hgt", "ftp://127.0.0.1/dem.hgt"),
            ("ftp://user:FAKE-TOKEN@127.0.0.1/dem.zarr", "ftp://127.0.0.1/dem.zarr"),
            ("ftp://127.0.0.1/dem.jp2#sig=FAKE-TOKEN", "ftp://127.0.0.1/dem.jp2#<redacted>"),
            ("NETCDF:\"gcs://bucket/dem.nc?X-Goog-Signature=FAKE-TOKEN\":elevation", "gcs://bucket/dem.nc?<redacted>"),
            ("NETCDF:\"gcs://bucket/dem.nc#sig=FAKE-TOKEN\":elevation", "gcs://bucket/dem.nc#<redacted>"),
            ("HDF5:\"ftp://user:FAKE-TOKEN@127.0.0.1/dem.h5\"://elevation", "ftp://127.0.0.1/dem.h5"),
            ("ZARR:\"gcs://bucket/dem.zarr?X-Goog-Signature=FAKE-TOKEN\"", "gcs://bucket/dem.zarr?<redacted>"),
            (
                "ZARR:\"/vsizip/https://user:FAKE-TOKEN@127.0.0.1/a.zip?sig=FAKE-TOKEN/dem.zarr\"",
                "/vsizip/https://127.0.0.1/a.zip?<redacted>",
            ),
            ("GTIFF_DIR:1:/vsis3_streaming/bucket/dem.tif?X-Amz-Signature=FAKE-TOKEN", "/vsis3_streaming/bucket/dem.tif?<redacted>"),
        ];
        let local_query = ["jp2", "nc", "h5", "adf", "hgt", "zarr"].map(|ext| format!("cut?token=literal.{ext}"));
        let local_fragment = ["jp2", "nc", "h5", "adf", "hgt", "zarr"].map(|ext| format!("cut#sig=literal.{ext}"));
        let local = local_query.iter().chain(local_fragment.iter()).map(|name| (name.as_str(), name.as_str()));
        let wrapped = [
            ("NETCDF:\"cut?token=literal.nc\":elevation", "cut?token=literal.nc"),
            ("NETCDF:\"cut#sig=literal.nc\":elevation", "cut#sig=literal.nc"),
        ];
        for (name, shown) in locations.into_iter().chain(local).chain(wrapped) {
            let errors = [
                ("open", crate::open(name).err()),
                ("open_raster", crate::open_raster(name).err()),
                ("open_raster_lazy", crate::open_raster_lazy(name).err()),
                ("open_vector", crate::open_vector(name, &crate::VectorOpenOptions::default()).err()),
                ("info_path", crate::info::info_path(name, &crate::info::InfoOptions::default()).err()),
            ];
            for (entry, error) in errors {
                let error = error.unwrap_or_else(|| panic!("{entry}('{name}') succeeded")).to_string();
                assert!(error.contains(shown) && !error.contains("FAKE-TOKEN"), "{entry}('{name}'): {error}");
            }
        }
    }

    #[test]
    fn boolean_option_words_parse_as_gdal_words() {
        use super::BigTiffPolicy::*;
        // BIGTIFF: trimmed and case-insensitive; an unknown word is `None`.
        for (value, policy) in [
            (" if_needed ", Some(IfNeeded)),
            ("IF_SAFER", Some(IfSafer)),
            ("yes", Some(Yes)),
            (" On ", Some(Yes)),
            ("1", Some(Yes)),
            ("TRUE", Some(Yes)),
            ("no", Some(No)),
            (" off", Some(No)),
            ("0", Some(No)),
            ("False", Some(No)),
            ("", None),
            ("maybe", None),
            ("2", None),
        ] {
            assert_eq!(super::BigTiffPolicy::parse(value), policy, "BIGTIFF={value:?}");
        }
        // A fallback option: only a true word enables it, padded or not.
        for (value, enabled) in [("YES", true), (" true ", true), ("On", true), ("1", true), ("NO", false), ("", false), ("maybe", false)] {
            crate::config::with_options(&[("TERRIO_TEST_OPTION_ENABLED", value)], || {
                assert_eq!(super::option_enabled("TERRIO_TEST_OPTION_ENABLED"), enabled, "{value:?}");
            });
        }
        assert!(!super::option_enabled("TERRIO_TEST_OPTION_ENABLED"));
    }
}

/// The allow-lists and the vector and tile formats terrio finds by their content or by a file
/// beside them, whatever driver the name points to: each is read only if its driver is allowed.
/// The list is set with `TERRIO_ALLOWED_DRIVERS` on the test's thread (with the options given).
#[cfg(all(test, feature = "tiles"))]
mod content_allow_list_tests {
    use super::*;

    fn with<T>(options: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
        crate::config::push_scope(options.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect());
        let out = f();
        crate::config::pop_scope();
        out
    }

    fn vector(path: &str, drivers: &str) -> std::result::Result<usize, String> {
        with(&[("TERRIO_ALLOWED_DRIVERS", drivers)], || open_vector(path, &VectorOpenOptions::default()))
            .map(|v| v.layers.iter().map(|l| l.features.len()).sum())
            .map_err(|e| e.to_string())
    }

    fn assert_refused<T: std::fmt::Debug>(result: std::result::Result<T, String>, driver: &str, what: &str) {
        let refused =
            result.as_ref().is_err_and(|e| e.contains(&format!("holds {driver} data, and the {driver} driver is not allowed (allowed: ")));
        assert!(refused, "{what}: {result:?}");
    }

    /// Two points, written as an MVT directory (a `metadata.json` beside `z/x/y.pbf` tiles) and as
    /// an MBTiles archive.
    fn tiles(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let geojson = dir.join("places.geojson");
        let points = r#"{"type":"FeatureCollection","features":[
            {"type":"Feature","properties":{"n":1},"geometry":{"type":"Point","coordinates":[10.5,47.5]}},
            {"type":"Feature","properties":{"n":2},"geometry":{"type":"Point","coordinates":[11.5,46.5]}}]}"#;
        std::fs::write(&geojson, points).unwrap();
        let layer = open_vector(geojson.to_str().unwrap(), &VectorOpenOptions::default()).unwrap().layers.remove(0);
        let (mvt, mbtiles) = (dir.join("places_dir"), dir.join("places.mbtiles"));
        for (path, driver) in [(&mvt, Some(VectorDriver::MVT)), (&mbtiles, None)] {
            let mut o = VectorWriteOptions { driver, ..Default::default() };
            o.tiles.max_zoom = Some(2);
            write_vector(std::slice::from_ref(&layer), path.to_str().unwrap(), &o).unwrap();
        }
        (mvt, mbtiles)
    }

    /// An MVT directory is found by its `metadata.json` whatever its name (`d.geojson`), and an MVT
    /// tile under OpenStreetMap's `.pbf` by its first bytes, which `sniff` does not name: read only
    /// with MVT allowed. An MBTiles archive named `.pmtiles` is found by its SQLite header, which
    /// `sniff` calls GPKG: read only with MBTiles allowed, from a file or bytes.
    #[test]
    fn tiles_found_by_content_or_metadata_are_read_only_with_their_driver_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let (mvt, mbtiles) = tiles(dir.path());
        let named_dir = dir.path().join("d.geojson");
        std::fs::rename(&mvt, &named_dir).unwrap();
        let tile =
            std::fs::read_dir(named_dir.join("2")).unwrap().flatten().find_map(|x| std::fs::read_dir(x.path()).ok()?.flatten().next());
        let pbf = dir.path().join("t.pbf");
        std::fs::copy(tile.unwrap().path(), &pbf).unwrap();
        let pmtiles = dir.path().join("v.pmtiles");
        std::fs::copy(&mbtiles, &pmtiles).unwrap();
        let (named_dir, pbf, pmtiles) = (named_dir.to_str().unwrap(), pbf.to_str().unwrap(), pmtiles.to_str().unwrap());
        assert_refused(vector(named_dir, "GeoJSON"), "MVT", "an MVT directory named d.geojson");
        assert!(vector(named_dir, "GeoJSON,MVT").is_ok_and(|n| n > 0));
        assert_refused(vector(pbf, "OSM"), "MVT", "an MVT tile named t.pbf");
        assert!(vector(pbf, "OSM,MVT").is_ok_and(|n| n > 0));
        assert_refused(vector(pmtiles, "PMTiles,GPKG"), "MBTiles", "an MBTiles archive named v.pmtiles");
        assert!(vector(pmtiles, "PMTiles,GPKG,MBTiles").is_ok_and(|n| n > 0));
        let bytes = |drivers: &str| {
            let b = std::fs::read(pmtiles).unwrap();
            with(&[("TERRIO_ALLOWED_DRIVERS", drivers)], || crate::memory::open_raster_lazy_bytes(b, "v.pmtiles"))
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        assert_refused(bytes("PMTiles,GPKG"), "MBTiles", "MBTiles bytes named v.pmtiles");
        let read = bytes("PMTiles,GPKG,MBTiles");
        assert!(read.as_ref().is_err_and(|e| !e.contains("not allowed")), "read as the vector archive it is: {read:?}");
    }

    /// With `TERRIO_WBVECTOR_FALLBACK=YES`, `wbvector` detects a file named for no driver that
    /// terrio's drivers do not read by its content, as KML when `<kml` is anywhere in its first
    /// 4 KiB, where `sniff` saw a GeoJSON document (any JSON object): the format it finds is read
    /// only if its driver is allowed. A GeoJSON document is read as GeoJSON before the fallback.
    #[test]
    fn the_wbvector_fallback_reads_only_allowed_drivers() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("q.dat2");
        std::fs::write(&json, r#"{"features":[],"name":"<kml"}"#).unwrap();
        let geojson = dir.path().join("g.dat2");
        std::fs::write(&geojson, r#"{"type":"FeatureCollection","features":[],"name":"<kml"}"#).unwrap();
        let kml = dir.path().join("k.dat2");
        let doc = r#"<?xml version="1.0" encoding="UTF-8"?><kml xmlns="http://www.opengis.net/kml/2.2"><Document>
            <Placemark><name>a</name><Point><coordinates>10,47</coordinates></Point></Placemark></Document></kml>"#;
        std::fs::write(&kml, doc).unwrap();
        let open_with = |path: &Path, drivers: &str| {
            let options = [("TERRIO_ALLOWED_DRIVERS", drivers), ("TERRIO_WBVECTOR_FALLBACK", "YES")];
            with(&options, || open(path.to_str().unwrap())).map(|d| matches!(d, Dataset::Vector(_))).map_err(|e| e.to_string())
        };
        assert_refused(open_with(&json, "GeoJSON"), "KML", "a JSON document holding '<kml'");
        assert_eq!(open_with(&geojson, "GeoJSON"), Ok(true), "a GeoJSON document holding '<kml'");
        assert_eq!(open_with(&kml, "KML"), Ok(true));
    }

    /// With `TERRIO_WBVECTOR_FALLBACK=YES`, a zip archive named for no driver is read as KMZ: its
    /// first `.kml` entry at the root, here `DOC.KML`, its members stored or deflated. A zip
    /// archive is never XML, so one named `.xml` is read as KMZ too, even with `<kml` in its first
    /// 4 KiB: only a path without an extension beside a `.shp` file is read as the shapefile.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn the_wbvector_fallback_reads_zip_archives_as_kmz() {
        use std::io::Write as _;
        let kml = |name: &str, points: &str| {
            format!(r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document><name>{name}</name>{points}</Document></kml>"#)
        };
        let point = |xy: &str| format!("<Placemark><Point><coordinates>{xy}</coordinates></Point></Placemark>");
        let archive = |method: zip::CompressionMethod, members: &[(&str, String)]| {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default().compression_method(method);
            for (member, text) in members {
                zip.start_file(*member, options).unwrap();
                zip.write_all(text.as_bytes()).unwrap();
            }
            zip.finish().unwrap().into_inner()
        };
        let main = kml("main", &[point("10.5,47.25"), point("11.5,46.5")].concat());
        let members = [("notes.txt", "-".to_string()), ("DOC.KML", main), ("a.kml", kml("first", &point("1,2")))];
        let (stored, deflated) = (archive(zip::CompressionMethod::Stored, &members), archive(zip::CompressionMethod::Deflated, &members));
        let shows_kml = |bytes: &[u8]| bytes[..bytes.len().min(4096)].windows(4).any(|w| w == b"<kml");
        assert_eq!((shows_kml(&stored), shows_kml(&deflated)), (true, false), "<kml in the first 4 KiB: (stored, deflated)");
        let dir = tempfile::tempdir().unwrap();
        let [payload, xml, deflated_xml, bare] =
            ["places.payload", "places.xml", "deflated.xml", "places"].map(|name| dir.path().join(name));
        for (path, bytes) in [(&payload, &stored), (&xml, &stored), (&deflated_xml, &deflated), (&bare, &stored)] {
            std::fs::write(path, bytes).unwrap();
        }
        let mut beside = Layer::new("places").with_geom_type(crate::vector::GeometryType::Point).with_epsg(4326);
        beside.add_feature(Some(crate::vector::Geometry::point(5.0, 6.0)), &[]).unwrap();
        write_vector(&[beside], dir.path().join("places.shp").to_str().unwrap(), &VectorWriteOptions::default()).unwrap();
        let open_with = |path: &Path, options: &[(&str, &str)]| with(options, || open(path.to_str().unwrap())).map_err(|e| e.to_string());
        let geometries = |v: &VectorDataset| v.layers[0].features.iter().map(|f| f.geometry.clone()).collect::<Vec<_>>();
        let refused = open_with(&payload, &[]).map(|_| ());
        assert!(refused.as_ref().is_err_and(|e| e.contains("TERRIO_WBVECTOR_FALLBACK")), "{refused:?}");
        let fallback = [("TERRIO_WBVECTOR_FALLBACK", "YES")];
        for path in [&payload, &xml, &deflated_xml] {
            let read = open_with(path, &fallback);
            let Ok(Dataset::Vector(v)) = read else { panic!("{path:?} not read as KMZ: {read:?}") };
            let points = [Some(crate::vector::Geometry::point(10.5, 47.25)), Some(crate::vector::Geometry::point(11.5, 46.5))];
            assert_eq!(geometries(&v), points, "{path:?}");
            assert_eq!((v.layers.len(), v.layers[0].name.as_str(), v.driver), (1, "main", VectorDriver::KMZ), "{path:?}");
        }
        // The fallback's own allow-list check (`open` checks the list first, on the name and content).
        let listed = |drivers: &str| {
            let options = [("TERRIO_WBVECTOR_FALLBACK", "YES"), ("TERRIO_ALLOWED_DRIVERS", drivers)];
            with(&options, || open_local(payload.to_str().unwrap(), &VectorOpenOptions::default())).map(|_| ()).map_err(|e| e.to_string())
        };
        assert_refused(listed("GeoJSON"), "KMZ", "a zip archive found by the fallback");
        assert_eq!(listed("KMZ"), Ok(()));
        // The shapefile beside a path without an extension is read instead.
        let Ok(Dataset::Vector(v)) = open_with(&bare, &fallback) else { panic!("the shapefile not read") };
        assert_eq!(geometries(&v), [Some(crate::vector::Geometry::point(5.0, 6.0))]);
    }

    /// With `TERRIO_WBVECTOR_FALLBACK=YES`, a KMZ archive named for no driver is read by the KMZ
    /// driver, as the same archive named `.kmz` is: the layer documents `doc.kml` links to with
    /// `NetworkLink`, as terrio's KMZ writer writes them under `layers/`, are read, each as its
    /// layer, with the KMZ driver's fields and style table (#580).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn the_wbvector_fallback_reads_the_layer_documents_a_kmz_links_to() {
        let layer = |name: &str, points: &[(f64, f64)]| {
            let mut layer = Layer::new(name).with_geom_type(crate::vector::GeometryType::Point).with_epsg(4326);
            layer.add_field(crate::vector::FieldDef::new("name", crate::vector::FieldType::Text));
            for (i, &(x, y)) in points.iter().enumerate() {
                layer
                    .add_feature(
                        Some(crate::vector::Geometry::point(x, y)),
                        &[("name", crate::vector::FieldValue::Text(format!("{name}{i}")))],
                    )
                    .unwrap();
            }
            layer
        };
        let dir = tempfile::tempdir().unwrap();
        let kmz = dir.path().join("written.kmz");
        let layers = [layer("points", &[(1.0, 2.0), (3.0, 4.0)]), layer("more", &[(5.0, 6.0)])];
        write_vector(&layers, kmz.to_str().unwrap(), &VectorWriteOptions::default()).unwrap();
        let payload = dir.path().join("written.payload");
        std::fs::copy(&kmz, &payload).unwrap();
        let read = |path: &Path| match with(&[("TERRIO_WBVECTOR_FALLBACK", "YES")], || open(path.to_str().unwrap())) {
            Ok(Dataset::Vector(v)) => v,
            other => panic!("{path:?} not read as a vector dataset: {other:?}"),
        };
        let (by_driver, by_fallback) = (read(&kmz), read(&payload));
        let summary = |v: &VectorDataset| {
            let layers = v.layers.iter().map(|l| (l.name.clone(), l.features.len(), l.schema.fields().len())).collect::<Vec<_>>();
            (v.driver, layers)
        };
        let fields = by_driver.layers[0].schema.fields().len();
        let expected = (VectorDriver::KMZ, vec![("points".to_string(), 2, fields), ("more".to_string(), 1, fields)]);
        assert_eq!(summary(&by_fallback), expected);
        assert_eq!(summary(&by_fallback), summary(&by_driver));
        let features = |v: &VectorDataset| {
            v.layers
                .iter()
                .map(|l| l.features.iter().map(|f| format!("{:?} {:?}", f.geometry, f.attributes)).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        assert_eq!(features(&by_fallback), features(&by_driver));
        assert_eq!(by_fallback.style_table, by_driver.style_table);
        // The open options apply as for the `.kmz` read: a layer chosen, features skipped, a maximum.
        let read_with = |path: &Path, options: &VectorOpenOptions| {
            with(&[("TERRIO_WBVECTOR_FALLBACK", "YES")], || open_vector(path.to_str().unwrap(), options)).unwrap()
        };
        let chosen = |layers: &[&str], skip_features, max_features| VectorOpenOptions {
            layers: layers.iter().map(|l| l.to_string()).collect(),
            skip_features,
            max_features,
            ..Default::default()
        };
        for (options, layers) in [
            (chosen(&["points"], 1, None), vec![("points".to_string(), 1, fields)]),
            (chosen(&[], 0, Some(1)), vec![("points".to_string(), 1, fields), ("more".to_string(), 1, fields)]),
        ] {
            let (by_driver, by_fallback) = (read_with(&kmz, &options), read_with(&payload, &options));
            assert_eq!(summary(&by_fallback), (VectorDriver::KMZ, layers), "{options:?}");
            assert_eq!(features(&by_fallback), features(&by_driver), "{options:?}");
        }
    }

    /// With `TERRIO_WBVECTOR_FALLBACK=YES`, a KMZ archive named for no driver gives the layers the
    /// same archive named `.kmz` gives: one for each document its `doc.kml` links to, however many
    /// links name it, and none for a link to `doc.kml` itself or to a member the archive lacks.
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn the_wbvector_fallback_reads_each_document_a_kmz_links_to_once() {
        use std::io::Write as _;
        let link = |name: &str, href: &str| format!("<NetworkLink><name>{name}</name><Link><href>{href}</href></Link></NetworkLink>");
        let kml = |body: &str| format!(r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document>{body}</Document></kml>"#);
        let points = |n: usize| kml(&"<Placemark><Point><coordinates>1,2</coordinates></Point></Placemark>".repeat(n));
        let links = [
            link("points", "layers/points.kml"),
            link("again", "./layers/points.kml"),
            link("self", "doc.kml"),
            link("missing", "layers/missing.kml"),
            link("more", "layers/more.kml"),
            link("more again", "layers/more.kml"),
        ];
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (member, text) in [("doc.kml", kml(&links.concat())), ("layers/points.kml", points(2)), ("layers/more.kml", points(1))] {
            zip.start_file(member, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let dir = tempfile::tempdir().unwrap();
        let (kmz, payload) = (dir.path().join("linked.kmz"), dir.path().join("linked.payload"));
        for path in [&kmz, &payload] {
            std::fs::write(path, &bytes).unwrap();
        }
        let read = |path: &Path| match with(&[("TERRIO_WBVECTOR_FALLBACK", "YES")], || open(path.to_str().unwrap())) {
            Ok(Dataset::Vector(v)) => (v.driver, v.layers.iter().map(|l| (l.name.clone(), l.features.len())).collect::<Vec<_>>()),
            other => panic!("{path:?} not read as a vector dataset: {other:?}"),
        };
        let expected = (VectorDriver::KMZ, vec![("points".to_string(), 2), ("more".to_string(), 1)]);
        assert_eq!(read(&payload), expected);
        assert_eq!(read(&kmz), expected);
    }

    /// A member of [`raw_zip`]: its name, its bytes and its general purpose flags.
    #[cfg(not(feature = "gdal"))]
    type Member<'a> = (&'a str, &'a [u8], u16);

    /// A zip archive of stored members written byte by byte (APPNOTE 6.3.10, 4.3.7, 4.3.12 and
    /// 4.3.16), for what the zip writer does not write: two members with one name, a member flagged
    /// encrypted (4.4.4, bit 0) without being encrypted.
    #[cfg(not(feature = "gdal"))]
    fn raw_zip(members: &[Member]) -> Vec<u8> {
        let (mut zip, mut directory) = (Vec::new(), Vec::new());
        for &(name, data, flags) in members {
            let crc =
                !data.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ u32::from(b), |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())));
            let (size, length) = ((data.len() as u32).to_le_bytes(), (name.len() as u16).to_le_bytes());
            let fields =
                [&20u16.to_le_bytes()[..], &flags.to_le_bytes(), &[0; 6], &crc.to_le_bytes(), &size, &size, &length, &[0; 2]].concat();
            directory.extend([&b"PK\x01\x02\x14\x00"[..], &fields, &[0; 10], &(zip.len() as u32).to_le_bytes(), name.as_bytes()].concat());
            zip.extend([&b"PK\x03\x04"[..], &fields, name.as_bytes(), data].concat());
        }
        let (count, size, start) =
            ((members.len() as u16).to_le_bytes(), (directory.len() as u32).to_le_bytes(), (zip.len() as u32).to_le_bytes());
        [zip, directory, [&b"PK\x05\x06"[..], &[0; 4], &count, &count, &size, &start, &[0; 2]].concat()].concat()
    }

    /// With `TERRIO_WBVECTOR_FALLBACK=YES`, a zip archive named for no driver is read as the same
    /// archive named `.kmz` is: from its first `.kml` member at the archive's root, whatever its
    /// name, else its first `.kml` member. An archive with two `doc.kml` members is refused (zip
    /// keeps one entry per name, the last, so the first cannot be read), and a member that cannot
    /// be opened (encrypted) stops the read only if it is the one read. The document is decoded as
    /// Latin-1 when it is not UTF-8.
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn the_wbvector_fallback_reads_the_kmz_member_the_kmz_driver_reads() {
        let kml = |name: &str| {
            let point = "<Placemark><Point><coordinates>1,2</coordinates></Point></Placemark>";
            format!(r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document><name>{name}</name>{point}</Document></kml>"#)
        };
        let [first, last, upper, a, b] = ["first", "last", "upper", "a", "b"].map(kml);
        let (first, last, upper, a, b) = (first.as_bytes(), last.as_bytes(), upper.as_bytes(), a.as_bytes(), b.as_bytes());
        // A document in Latin-1 (é is the byte 0xE9), not UTF-8.
        let latin1: Vec<u8> =
            format!(r#"<?xml version="1.0" encoding="ISO-8859-1"?>{}"#, kml("caf\u{e9}")).chars().map(|c| c as u8).collect();
        let ambiguous =
            r#"Err(InvalidData("KMZ: the archive holds several entries with the same name, so its main document is ambiguous"))"#;
        let cases: [(&str, &[Member], std::result::Result<&str, &str>); 8] = [
            ("twice", &[("doc.kml", first, 0), ("doc.kml", last, 0)], Err(ambiguous)),
            ("cases", &[("DOC.KML", upper, 0), ("doc.kml", last, 0)], Ok("upper")),
            ("before_doc", &[("a.kml", a, 0), ("doc.kml", last, 0)], Ok("a")),
            ("no_doc", &[("notes.txt", b"-", 0), ("b.kml", b, 0), ("a.kml", a, 0)], Ok("b")),
            ("nested", &[("b.kml", b, 0), ("files/doc.kml", a, 0)], Ok("b")),
            ("locked_before", &[("secret.txt", b"-", 1), ("doc.kml", last, 0)], Ok("last")),
            ("locked_after", &[("doc.kml", last, 0), ("secret.txt", b"-", 1)], Ok("last")),
            ("latin1", &[("doc.kml", &latin1, 0)], Ok("caf\u{e9}")),
        ];
        let dir = tempfile::tempdir().unwrap();
        let read = cases.map(|(name, members, _)| {
            let bytes = raw_zip(members);
            let read = ["payload", "kmz"].map(|extension| {
                let path = dir.path().join(format!("{name}.{extension}"));
                std::fs::write(&path, &bytes).unwrap();
                match with(&[("TERRIO_WBVECTOR_FALLBACK", "YES")], || open(path.to_str().unwrap())) {
                    Ok(Dataset::Vector(v)) => Ok(v.layers[0].name.clone()),
                    other => Err(format!("{other:?}")),
                }
            });
            (name, read)
        });
        let expected = cases.map(|(name, _, layer)| {
            let layer = layer.map(str::to_string).map_err(str::to_string);
            (name, [layer.clone(), layer])
        });
        assert_eq!(read, expected, "the layer read from each archive: [by the fallback, by the KMZ driver]");
    }
}

#[cfg(all(test, remote, not(target_family = "wasm")))]
mod query_allow_list_tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Without an allowed driver that reads a feature-service query's answer (here under the
    /// thread's `TERRIO_ALLOWED_DRIVERS`), `open_query` does not request the URL and leaves it to the
    /// other readers, also when it is reached without `formats::check_allowed` before it.
    #[test]
    fn open_query_leaves_a_query_no_allowed_driver_reads_unrequested() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/FeatureServer/0/query?f=json", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                    line.clear();
                }
                let page = r#"{"geometryType":"esriGeometryPoint","fields":[],"features":[]}"#;
                let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        crate::config::push_scope(HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GTiff".to_string()))]));
        let result = open_remote_vector(&url, &VectorOpenOptions::default());
        crate::config::pop_scope();
        assert!(result.is_none(), "{:?}", result.map(|r| r.map(|_| ())));
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod raster_profile_tests {
    use super::*;
    use crate::raster::{DataType, Raster, RasterConfig, RasterData};

    fn sample_dataset() -> RasterDataset {
        let raster = Raster::from_data_native(
            RasterConfig { rows: 2, cols: 2, bands: 2, data_type: DataType::U8, nodata: 0.0, ..Default::default() },
            RasterData::U8(vec![1, 2, 3, 4, 5, 6, 7, 8]),
        )
        .unwrap();
        let mut ds = RasterDataset::with_driver(raster, RasterDriver::GTiff, true);
        ds.band_nodata = vec![Some(0.0), Some(255.0)];
        ds.band_metadata = vec![
            BandMetadata {
                description: Some("band_one".into()),
                color_interp: Some("Palette".into()),
                items: vec![("UNIT".into(), "class".into()), ("STATISTICS_MEAN".into(), "2.5".into())],
                ..Default::default()
            },
            BandMetadata {
                description: Some("band_two".into()),
                color_interp: Some("Alpha".into()),
                items: vec![("STATISTICS_MAXIMUM".into(), "8".into())],
                ..Default::default()
            },
        ];
        ds.metadata_domains = vec![
            (None, "IMAGE_STRUCTURE".into(), vec![("COMPRESSION".into(), "DEFLATE".into())]),
            (Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "4".into())]),
            (Some(1), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "6".into())]),
        ];
        ds.color_table = vec![[0, 0, 0, 255], [255, 0, 0, 255]];
        ds
    }

    #[test]
    fn band_subset_renumbers_metadata_nodata_nbits_and_palette() {
        let ds = sample_dataset();
        let profile = ds.profile();

        let reordered = profile.derive_for_band_subset(&[2, 1]);
        assert_eq!(reordered.band_nodata, vec![Some(255.0), Some(0.0)]);
        assert_eq!(reordered.band_metadata[0].description.as_deref(), Some("band_two"));
        assert_eq!(reordered.band_metadata[1].description.as_deref(), Some("band_one"));
        assert!(reordered.color_table.is_empty());
        assert_eq!(reordered.band_metadata[1].color_table, ds.color_table);
        assert!(reordered.metadata_domains.contains(&(Some(0), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "6".into())])));
        assert!(reordered.metadata_domains.contains(&(Some(1), "IMAGE_STRUCTURE".into(), vec![("NBITS".into(), "4".into())])));

        let band1_only = profile.derive_for_band_subset(&[1]);
        assert_eq!(band1_only.color_table, ds.color_table);
        assert!(band1_only.band_metadata[0].color_table.is_empty());
    }

    #[test]
    fn strip_statistics_clear_palettes_and_apply_to_output_dataset() {
        let ds = sample_dataset();
        let mut profile = ds.profile().derive_for_band_subset(&[1, 2]);
        profile.strip_band_statistics();
        assert_eq!(profile.band_metadata[0].description.as_deref(), Some("band_one"));
        assert_eq!(profile.band_metadata[0].items, vec![("UNIT".into(), "class".into())]);
        assert!(profile.band_metadata[1].items.is_empty());

        profile.clear_color_tables();
        assert!(profile.color_table.is_empty());
        assert_eq!(profile.band_metadata[0].color_interp.as_deref(), Some("Gray"));

        let mut target = RasterDataset::with_driver(ds.raster.clone(), RasterDriver::GTiff, true);
        profile.apply_to(&mut target);
        assert_eq!(target.band_metadata[0].description.as_deref(), Some("band_one"));
        assert!(target.color_table.is_empty());
        assert_eq!(target.band_nodata, vec![Some(0.0), Some(255.0)]);
    }

    #[test]
    fn complex_subset_preserves_intact_pairs_and_clears_split_or_retyped() {
        let mut ds = sample_dataset();
        ds.complex = true;
        let profile = ds.profile();

        let intact = profile.derive_for_complex_subset(&[3, 4, 1, 2], DataType::F32);
        assert!(intact.complex);
        assert_eq!(intact.band_metadata.len(), 2);
        assert_eq!(intact.band_metadata[0].description.as_deref(), Some("band_two"));
        assert_eq!(intact.band_metadata[1].description.as_deref(), Some("band_one"));

        let split = profile.derive_for_complex_subset(&[1, 3], DataType::F32);
        assert!(!split.complex);
        assert_eq!(split.band_metadata.len(), 2);
        assert_eq!(split.band_metadata[0].description.as_deref(), Some("band_one"));
        assert_eq!(split.band_metadata[1].description.as_deref(), Some("band_two"));

        let retyped = profile.derive_for_complex_subset(&[1, 2], DataType::U8);
        assert!(!retyped.complex);
        assert_eq!(retyped.band_metadata.len(), 2);
        assert_eq!(retyped.band_metadata[0].description.as_deref(), Some("band_one"));
        assert_eq!(retyped.band_metadata[1].description.as_deref(), Some("band_one"));
    }

    #[test]
    fn preserve_for_copy_crop_warp_and_type_cast_derive_sidecars_consistently() {
        let mut ds = sample_dataset();
        ds.driver = RasterDriver::Cog;
        ds.affine = Some([10.0, 1.0, 0.2, 20.0, 0.1, -1.0]);
        ds.geotransform_present = Some(true);
        ds.gcps = vec![Gcp { id: "1".into(), info: String::new(), pixel: 10.0, line: 20.0, x: 100.0, y: 200.0, z: 0.0 }];
        ds.geolocation = Some(Geolocation {
            srs: "EPSG:4326".into(),
            x_dataset: "lon.tif".into(),
            x_band: 1,
            y_dataset: "lat.tif".into(),
            y_band: 1,
            pixel_offset: 5.0,
            pixel_step: 1.0,
            line_offset: 8.0,
            line_step: 1.0,
            pixel_center: false,
        });
        ds.raster.metadata = vec![
            ("STATISTICS_MEAN".into(), "42".into()),
            ("AREA_OR_POINT".into(), "Area".into()),
            ("foo_prj_text".into(), "GEOGCS[...]".into()),
        ];
        ds.integer_nodata = Some(0);
        ds.band_integer_nodata = vec![Some(0), Some(255)];

        let mut profile = ds.profile();
        profile.dataset_mask = Some(vec![255; 4]);

        let copied = profile.preserve_for_copy();
        assert_eq!(copied.driver, RasterDriver::Cog);
        assert_eq!(copied.affine, ds.affine);
        assert_eq!(copied.dataset_mask.as_deref(), Some(&[255u8; 4][..]));

        let cropped = profile.derive_for_crop(2.0, 4.0, 1.0, 1.0, true);
        assert_eq!(cropped.gcps[0].pixel, 8.0);
        assert_eq!(cropped.gcps[0].line, 16.0);
        assert_eq!(cropped.geolocation.as_ref().unwrap().pixel_offset, 3.0);
        assert_eq!(cropped.geolocation.as_ref().unwrap().line_offset, 4.0);
        assert!(cropped.dataset_mask.is_none());
        assert!(!cropped.dataset_metadata.iter().any(|(k, _)| k.starts_with("STATISTICS_")));
        assert!(!cropped.band_metadata[0].items.iter().any(|(k, _)| k.starts_with("STATISTICS_")));

        let scaled_crop = profile.derive_for_crop(2.0, 4.0, 0.5, 0.5, true);
        assert_eq!(scaled_crop.gcps[0].pixel, 4.0);
        assert_eq!(scaled_crop.gcps[0].line, 8.0);
        assert!(scaled_crop.geolocation.is_none());

        let warped = profile.derive_for_warp(DataType::F32, true, true);
        assert!(warped.gcps.is_empty());
        assert!(warped.geolocation.is_none());
        assert!(warped.affine.is_none());
        assert!(warped.metadata_domains.is_empty());
        assert!(warped.color_table.is_empty());
        assert!(warped.integer_nodata.is_none());
        assert!(!warped.dataset_metadata.iter().any(|(k, _)| k.ends_with("_prj_text")));
        assert!(warped.dataset_metadata.iter().any(|(k, _)| k == "AREA_OR_POINT"));

        let warped_u8 = profile.derive_for_warp(DataType::U8, false, true);
        assert_eq!(warped_u8.color_table, ds.color_table);

        let cast = profile.derive_for_type_cast(DataType::U8, DataType::F32);
        assert!(cast.color_table.is_empty());
        assert_eq!(cast.band_metadata[0].color_interp.as_deref(), Some("Gray"));
        assert!(cast.metadata_domains.is_empty());
        assert!(cast.integer_nodata.is_none());
        assert!(cast.band_integer_nodata.is_empty());
        assert!(!cast.dataset_metadata.iter().any(|(k, _)| k.starts_with("STATISTICS_")));
    }

    #[test]
    fn fallback_sniffer_ignores_plain_json_and_detects_untyped_geojson() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("config.json");
        std::fs::write(&plain, r#"{"hello":"world","count":42}"#).unwrap();
        assert_eq!(detect_fallback_vector_driver(plain.to_str().unwrap()), None);

        let untyped = dir.path().join("payload.dat");
        std::fs::write(&untyped, r#"{"type":"FeatureCollection","features":[]}"#).unwrap();
        assert_eq!(
            detect_fallback_vector_driver(untyped.to_str().unwrap()),
            Some((VectorDriver::GeoJSON, untyped.to_string_lossy().into_owned()))
        );
    }
}
