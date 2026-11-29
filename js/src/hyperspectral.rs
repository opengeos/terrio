// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Hyperspectral sensor I/O, wavelength selection and spectral extraction for WebAssembly.

use crate::{js_err, parse_options, to_js};
use serde::Deserialize;
use terrio::hyperspectral::{self, OpenOptions, Sensor, SpectralCube, WavelengthMethod};
use wasm_bindgen::prelude::*;

/// Options for [`open_hyperspectral`], as a JavaScript object.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct JsOpenOptions {
    /// Explicit sensor override (`"emit"`, `"pace"`, `"neon"`, `"prisma"`, `"tanager"`,
    /// `"aviris"`, `"enmap"`, `"desis"`, `"wyvern"`).
    sensor: Option<String>,
    /// Orthorectify EMIT scenes using their GLT arrays (default `true`).
    ortho: Option<bool>,
    /// Data variable to read (for example `"Rrs"` or `"chlor_a"` for PACE).
    variable: Option<String>,
    /// Product variant hint (for example Tanager `"basic_radiance"` or `"ortho_sr"`).
    product: Option<String>,
    /// Group hint (for example AVIRIS-3/5 `"reflectance"`).
    group: Option<String>,
    /// Explicit center wavelengths in nanometers.
    wavelengths: Option<Vec<f64>>,
    /// Explicit band FWHM values in nanometers.
    fwhm: Option<Vec<f64>>,
    /// Inline STAC item JSON string providing `eo:bands` (used by Tanager).
    stac_item_json: Option<String>,
    /// Inline EnMAP `*METADATA.xml` text.
    metadata_xml: Option<String>,
}

/// A lazy hyperspectral data cube opened from in-memory bytes.
#[wasm_bindgen(js_name = SpectralCube)]
pub struct JsSpectralCube {
    inner: SpectralCube,
}

#[wasm_bindgen(js_class = SpectralCube)]
impl JsSpectralCube {
    /// Complete sensor, wavelength and georeferencing metadata without reading pixel payloads.
    pub fn info(&self) -> Result<JsValue, JsError> {
        to_js(&self.inner.info())
    }

    /// Canonical lowercase sensor name (`"emit"`, `"pace"`, etc.).
    #[wasm_bindgen(getter)]
    pub fn sensor(&self) -> String {
        self.inner.sensor().as_str().to_string()
    }

    /// Primary variable name (for example `"reflectance"` or `"Rrs"`).
    #[wasm_bindgen(getter)]
    pub fn variable(&self) -> String {
        self.inner.variable().to_string()
    }

    /// Cube shape `[bands, rows, cols]` as a `Uint32Array` of plain numbers.
    ///
    /// wasm-bindgen maps `Vec<usize>` to a `BigUint64Array`, so the shape is
    /// narrowed to `u32` here; a dimension beyond `u32::MAX` raises an error.
    #[wasm_bindgen(getter)]
    pub fn shape(&self) -> Result<Vec<u32>, JsError> {
        let (b, r, c) = self.inner.shape();
        [b, r, c].into_iter().map(|n| u32::try_from(n).map_err(|_| JsError::new("hyperspectral cube dimension exceeds u32"))).collect()
    }

    /// Number of selected spectral bands.
    #[wasm_bindgen(getter)]
    pub fn bands(&self) -> usize {
        self.inner.bands()
    }

    /// Number of rows.
    #[wasm_bindgen(getter)]
    pub fn rows(&self) -> usize {
        self.inner.rows()
    }

    /// Number of columns.
    #[wasm_bindgen(getter)]
    pub fn cols(&self) -> usize {
        self.inner.cols()
    }

    /// Center wavelengths in nanometers for each selected band.
    #[wasm_bindgen(getter, js_name = wavelengthsNm)]
    pub fn wavelengths_nm(&self) -> Vec<f64> {
        self.inner.wavelengths_nm().to_vec()
    }

    /// Whether EMIT GLT orthorectification is active on this cube.
    #[wasm_bindgen(getter)]
    pub fn orthorectified(&self) -> bool {
        self.inner.orthorectified()
    }

    /// Whether the cube carries 2-D swath latitude/longitude geolocation arrays.
    #[wasm_bindgen(getter, js_name = hasSwathCoords)]
    pub fn has_swath_coords(&self) -> bool {
        self.inner.swath_coords().is_some()
    }

    /// CRS label (`"EPSG:xxxx"` or WKT), when available.
    #[wasm_bindgen(getter)]
    pub fn crs(&self) -> Option<String> {
        self.inner.crs_name()
    }

    /// GDAL affine geotransform `[x0, dx, rx, y0, ry, dy]`, for regular grid cubes.
    #[wasm_bindgen(getter, js_name = geoTransform)]
    pub fn geo_transform(&self) -> Option<Vec<f64>> {
        self.inner.geo_transform().map(|g| g.to_vec())
    }

    /// Lazily select zero-based band indices without reading pixel payloads.
    ///
    /// Accepts a plain number array or `Uint32Array`.
    #[wasm_bindgen(js_name = selectBandIndices)]
    pub fn select_band_indices(&self, indices: Vec<u32>) -> Result<JsSpectralCube, JsError> {
        let indices: Vec<usize> = indices.into_iter().map(|i| i as usize).collect();
        Ok(Self { inner: self.inner.select_band_indices(&indices).map_err(js_err)? })
    }

    /// Lazily select bands matching target wavelengths (in nanometers).
    /// `method` is `"nearest"` (default) or `"exact"`.
    #[wasm_bindgen(js_name = selectWavelengths)]
    pub fn select_wavelengths(&self, wavelengths: Vec<f64>, method: Option<String>) -> Result<JsSpectralCube, JsError> {
        let method = match method.as_deref() {
            None => WavelengthMethod::Nearest,
            Some(s) => s.parse().map_err(js_err)?,
        };
        Ok(Self { inner: self.inner.select_wavelengths(&wavelengths, method).map_err(js_err)? })
    }

    /// Lazily select all bands whose center wavelength lies in `[minNm, maxNm]`.
    #[wasm_bindgen(js_name = selectWavelengthRange)]
    pub fn select_wavelength_range(&self, min_nm: f64, max_nm: f64) -> Result<JsSpectralCube, JsError> {
        Ok(Self { inner: self.inner.select_wavelength_range(min_nm, max_nm).map_err(js_err)? })
    }

    /// Lazily crop a georeferenced grid cube to `[xmin, ymin, xmax, ymax]` in the cube's CRS.
    #[wasm_bindgen(js_name = cropBbox)]
    pub fn crop_bbox(&self, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> Result<JsSpectralCube, JsError> {
        Ok(Self { inner: self.inner.crop_bbox(xmin, ymin, xmax, ymax).map_err(js_err)? })
    }

    /// Materialize the cube as a band-major `Float32Array` of length `bands * rows * cols`.
    pub fn read(&self) -> Result<js_sys::Float32Array, JsError> {
        let vals = self.inner.read_f32().map_err(js_err)?;
        Ok(js_sys::Float32Array::from(vals.as_slice()))
    }

    /// Materialize a single zero-based band as a row-major `Float32Array` of length `rows * cols`.
    #[wasm_bindgen(js_name = readBand)]
    pub fn read_band(&self, index: usize) -> Result<js_sys::Float32Array, JsError> {
        let vals = self.inner.read_band_f32(index).map_err(js_err)?;
        Ok(js_sys::Float32Array::from(vals.as_slice()))
    }

    /// Extract the spectral profile at pixel `(row, col)`.
    #[wasm_bindgen(js_name = extractPixel)]
    pub fn extract_pixel(&self, row: usize, col: usize) -> Result<JsValue, JsError> {
        profile_to_js(&self.inner.extract_pixel(row, col).map_err(js_err)?)
    }

    /// Extract the spectral profile at geographic point `(lat, lon)` in WGS 84 degrees.
    #[wasm_bindgen(js_name = extractPoint)]
    pub fn extract_point(&self, lat: f64, lon: f64) -> Result<JsValue, JsError> {
        profile_to_js(&self.inner.extract_point(lat, lon).map_err(js_err)?)
    }

    /// Serialize the current cube (respecting active band and spatial selections) as netCDF-4 bytes.
    #[wasm_bindgen(js_name = toNetcdfBytes)]
    pub fn to_netcdf_bytes(&self) -> Result<Vec<u8>, JsError> {
        self.inner.to_netcdf_bytes().map_err(js_err)
    }

    /// Serialize the current cube as a GeoTIFF byte array.
    #[wasm_bindgen(js_name = toGeotiffBytes)]
    pub fn to_geotiff_bytes(&self) -> Result<Vec<u8>, JsError> {
        let ds = self.inner.to_raster().map_err(js_err)?;
        terrio::memory::write_raster_bytes(&ds, "cube.tif", &terrio::RasterWriteOptions::default()).map_err(js_err)
    }
}

fn profile_to_js(profile: &hyperspectral::SpectralProfile) -> Result<JsValue, JsError> {
    let obj = js_sys::Object::new();
    let wl: js_sys::Array = profile.wavelengths_nm.iter().map(|&w| JsValue::from_f64(w)).collect();
    let vals: js_sys::Array = profile.values.iter().map(|&v| JsValue::from_f64(f64::from(v))).collect();
    let set = |k: &str, v: JsValue| {
        js_sys::Reflect::set(&obj, &JsValue::from_str(k), &v).map_err(|e| JsError::new(&format!("failed to set '{k}': {e:?}")))
    };
    set("wavelengths_nm", wl.into())?;
    set("values", vals.into())?;
    set("row", JsValue::from_f64(profile.row as f64))?;
    set("col", JsValue::from_f64(profile.col as f64))?;
    set("latitude", JsValue::from_f64(profile.latitude))?;
    set("longitude", JsValue::from_f64(profile.longitude))?;
    Ok(obj.into())
}

/// Open a hyperspectral scene from in-memory bytes and a filename.
#[wasm_bindgen(js_name = openHyperspectral)]
pub fn open_hyperspectral(bytes: Vec<u8>, filename: &str, options: JsValue) -> Result<JsSpectralCube, JsError> {
    let o: JsOpenOptions = parse_options(&options)?;
    let sensor = o.sensor.as_deref().map(str::parse::<Sensor>).transpose().map_err(js_err)?;
    let opts = OpenOptions {
        sensor,
        ortho: o.ortho.unwrap_or(true),
        variable: o.variable,
        product: o.product,
        group: o.group,
        wavelengths: o.wavelengths,
        fwhm: o.fwhm,
        stac_item_json: o.stac_item_json,
        stac_url: None,
        metadata_xml: o.metadata_xml,
    };
    let inner = hyperspectral::open_bytes(bytes, filename, &opts).map_err(js_err)?;
    Ok(JsSpectralCube { inner })
}
