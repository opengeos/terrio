// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Python bindings for hyperspectral sensor I/O, GLT orthorectification and spectral extraction.

use crate::multidim::PyMdDataset;
use crate::raster::PyRaster;
use crate::{Detach, PyResultExt, invalid};
use numpy::{PyArray1, PyArray2, PyArray3, PyArrayMethods, PyReadonlyArray3};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyTuple};
use terrio::RasterWriteOptions;
use terrio::formats::RasterDriver;
use terrio::hyperspectral::{self, OpenOptions, Sensor, SpectralCube, SpectralProfile, WavelengthMethod};

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySpectralCube>()?;
    m.add_function(wrap_pyfunction!(open_hyperspectral, m)?)?;
    m.add_function(wrap_pyfunction!(detect_hyperspectral_sensor, m)?)?;
    m.add_function(wrap_pyfunction!(unpack_emit_band_mask, m)?)?;
    m.add_function(wrap_pyfunction!(build_emit_quality_mask, m)?)?;
    Ok(())
}

fn path_str(value: &Bound<'_, PyAny>) -> PyResult<String> {
    value.extract::<std::path::PathBuf>()?.into_os_string().into_string().map_err(|_| invalid("hyperspectral dataset paths must be UTF-8"))
}

fn to_json_py<'py>(py: Python<'py>, value: &impl serde::Serialize) -> PyResult<Bound<'py, PyAny>> {
    py.import("json")?.call_method1("loads", (serde_json::to_string(value).map_err(|e| invalid(e.to_string()))?,))
}

/// Converts a [`SpectralProfile`] directly to a Python `dict`, preserving IEEE-754 `NaN`
/// values in `values`, `latitude`, and `longitude` (unlike JSON serialization, which maps
/// non-finite floats to `None`).
fn profile_to_py<'py>(py: Python<'py>, profile: &SpectralProfile) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("wavelengths_nm", PyList::new(py, &profile.wavelengths_nm)?)?;
    dict.set_item("values", PyList::new(py, &profile.values)?)?;
    dict.set_item("row", profile.row)?;
    dict.set_item("col", profile.col)?;
    dict.set_item("latitude", profile.latitude)?;
    dict.set_item("longitude", profile.longitude)?;
    Ok(dict)
}

type SwathCoords<'py> = (Bound<'py, PyArray2<f64>>, Bound<'py, PyArray2<f64>>);

/// A lazy hyperspectral data cube with wavelengths, georeferencing and sensor metadata.
#[pyclass(module = "terrio", name = "SpectralCube")]
pub struct PySpectralCube {
    inner: SpectralCube,
}

#[pymethods]
impl PySpectralCube {
    /// Complete metadata summary without reading pixel payloads.
    fn info<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_json_py(py, &self.inner.info())
    }

    /// Canonical lowercase sensor name.
    #[getter]
    fn sensor(&self) -> &'static str {
        self.inner.sensor().as_str()
    }

    /// Primary variable name (for example "reflectance", "Rrs", "toa_radiance").
    #[getter]
    fn variable(&self) -> &str {
        self.inner.variable()
    }

    /// Cube shape (bands, rows, cols).
    #[getter]
    fn shape<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let (b, r, c) = self.inner.shape();
        PyTuple::new(py, [b, r, c])
    }

    /// Number of selected spectral bands.
    #[getter]
    fn bands(&self) -> usize {
        self.inner.bands()
    }

    /// Number of rows.
    #[getter]
    fn rows(&self) -> usize {
        self.inner.rows()
    }

    /// Number of columns.
    #[getter]
    fn cols(&self) -> usize {
        self.inner.cols()
    }

    /// Center wavelengths in nanometers for each selected band.
    #[getter]
    fn wavelengths_nm(&self) -> Vec<f64> {
        self.inner.wavelengths_nm().to_vec()
    }

    /// Full width at half maximum in nanometers, when available.
    #[getter]
    fn fwhm_nm(&self) -> Option<Vec<f64>> {
        self.inner.fwhm_nm().map(<[f64]>::to_vec)
    }

    /// Per-band good-wavelength flags, when available.
    #[getter]
    fn good_wavelengths(&self) -> Option<Vec<bool>> {
        self.inner.good_wavelengths().map(<[bool]>::to_vec)
    }

    /// CRS label ("EPSG:xxxx" or WKT), when available.
    #[getter]
    fn crs(&self) -> Option<String> {
        self.inner.crs_name()
    }

    /// GDAL affine geotransform (x0, dx, rx, y0, ry, dy) for regular grid cubes.
    #[getter]
    fn geo_transform(&self) -> Option<(f64, f64, f64, f64, f64, f64)> {
        self.inner.geo_transform().map(|g| (g[0], g[1], g[2], g[3], g[4], g[5]))
    }

    /// Whether the cube carries 2-D swath latitude/longitude geolocation arrays.
    #[getter]
    fn has_swath_coords(&self) -> bool {
        self.inner.swath_coords().is_some()
    }

    /// Whether EMIT GLT orthorectification is active on this cube.
    #[getter]
    fn orthorectified(&self) -> bool {
        self.inner.orthorectified()
    }

    /// Declared source fill/nodata value, when present.
    #[getter]
    fn nodata(&self) -> Option<f64> {
        self.inner.nodata()
    }

    /// Sensor and file attributes.
    #[getter]
    fn attributes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        to_json_py(py, self.inner.attributes())
    }

    /// 1-D pixel-center x (or longitude) coordinates for regular grid cubes.
    fn x_coords<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyArray1<f64>>> {
        self.inner.x_coords().map(|v| PyArray1::from_vec(py, v))
    }

    /// 1-D pixel-center y (or latitude) coordinates for regular grid cubes.
    fn y_coords<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyArray1<f64>>> {
        self.inner.y_coords().map(|v| PyArray1::from_vec(py, v))
    }

    /// 2-D (latitude, longitude) swath coordinate arrays of shape (rows, cols), when present.
    fn swath_coords<'py>(&self, py: Python<'py>) -> PyResult<Option<SwathCoords<'py>>> {
        let Some((lat, lon)) = self.inner.swath_coords() else {
            return Ok(None);
        };
        let (rows, cols) = (self.inner.rows(), self.inner.cols());
        let lat_arr = PyArray1::from_slice(py, lat).reshape([rows, cols])?;
        let lon_arr = PyArray1::from_slice(py, lon).reshape([rows, cols])?;
        Ok(Some((lat_arr, lon_arr)))
    }

    /// Per-pixel elevation array of shape (rows, cols), when available (for example EMIT elev).
    fn elevation<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyArray2<f32>>>> {
        let (rows, cols) = (self.inner.rows(), self.inner.cols());
        let elev = py.detach_result(|| self.inner.elevation()).py()?;
        match elev {
            Some(vals) => Ok(Some(PyArray1::from_vec(py, vals).reshape([rows, cols])?)),
            None => Ok(None),
        }
    }

    /// Lazily select zero-based band indices without reading pixel payloads.
    fn select_band_indices(&self, indices: Vec<usize>) -> PyResult<Self> {
        Ok(Self { inner: self.inner.select_band_indices(&indices).py()? })
    }

    /// Lazily select bands matching target wavelengths in nanometers.
    #[pyo3(signature = (wavelengths, method = "nearest"))]
    fn select_wavelengths(&self, wavelengths: Vec<f64>, method: &str) -> PyResult<Self> {
        let method: WavelengthMethod = method.parse().py()?;
        Ok(Self { inner: self.inner.select_wavelengths(&wavelengths, method).py()? })
    }

    /// Lazily select all bands whose center wavelength lies in [min_nm, max_nm].
    fn select_wavelength_range(&self, min_nm: f64, max_nm: f64) -> PyResult<Self> {
        Ok(Self { inner: self.inner.select_wavelength_range(min_nm, max_nm).py()? })
    }

    /// Lazily crop a georeferenced grid cube to (xmin, ymin, xmax, ymax) in the cube's CRS.
    fn crop_bbox(&self, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> PyResult<Self> {
        Ok(Self { inner: self.inner.crop_bbox(xmin, ymin, xmax, ymax).py()? })
    }

    /// Materialize the cube as a float32 NumPy array of shape (bands, rows, cols).
    fn read<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyArray3<f32>>> {
        let (b, r, c) = self.inner.shape();
        let data = py.detach_result(|| self.inner.read_f32()).py()?;
        PyArray1::from_vec(py, data).reshape([b, r, c])
    }

    /// Materialize a single zero-based band as a float32 NumPy array of shape (rows, cols).
    fn read_band<'py>(&self, py: Python<'py>, index: usize) -> PyResult<Bound<'py, PyArray2<f32>>> {
        let (r, c) = (self.inner.rows(), self.inner.cols());
        let data = py.detach_result(|| self.inner.read_band_f32(index)).py()?;
        PyArray1::from_vec(py, data).reshape([r, c])
    }

    /// Extract the spectral profile at pixel (row, col).
    fn extract_pixel<'py>(&self, py: Python<'py>, row: usize, col: usize) -> PyResult<Bound<'py, PyDict>> {
        let profile = py.detach_result(|| self.inner.extract_pixel(row, col)).py()?;
        profile_to_py(py, &profile)
    }

    /// Extract the spectral profile at WGS 84 (lat, lon).
    fn extract_point<'py>(&self, py: Python<'py>, lat: f64, lon: f64) -> PyResult<Bound<'py, PyDict>> {
        let profile = py.detach_result(|| self.inner.extract_point(lat, lon)).py()?;
        profile_to_py(py, &profile)
    }

    /// Convert the cube (respecting selections and crops) to an in-memory terrio Raster.
    fn to_raster(&self, py: Python<'_>) -> PyResult<PyRaster> {
        let ds = py.detach_result(|| self.inner.to_raster()).py()?;
        Ok(PyRaster::from_dataset(ds))
    }

    /// Write the cube to a GeoTIFF, COG or other raster format supported by terrio.
    #[pyo3(signature = (dst, *, driver = None, compress = None, tile_size = None, bigtiff = false))]
    fn write_raster(
        &self,
        py: Python<'_>,
        dst: &Bound<'_, PyAny>,
        driver: Option<&str>,
        compress: Option<String>,
        tile_size: Option<u32>,
        bigtiff: bool,
    ) -> PyResult<()> {
        let dst = path_str(dst)?;
        let driver =
            driver.map(|d| RasterDriver::from_name(d).ok_or_else(|| invalid(format!("unknown raster driver '{d}'")))).transpose()?;
        let opts = RasterWriteOptions { driver, compression: compress, tile_size, bigtiff, ..Default::default() };
        py.detach_result(|| self.inner.write_raster(&dst, &opts)).py()
    }

    /// Convert the cube to a native terrio MultidimDataset.
    fn to_multidim(&self, py: Python<'_>) -> PyResult<PyMdDataset> {
        let ds = py.detach_result(|| self.inner.to_multidim()).py()?;
        Ok(PyMdDataset::from_inner(ds))
    }

    /// Write the cube to a new NetCDF-4 (.nc) file.
    fn write_netcdf(&self, py: Python<'_>, dst: &Bound<'_, PyAny>) -> PyResult<()> {
        let dst = path_str(dst)?;
        py.detach_result(|| self.inner.write_netcdf(&dst)).py()
    }

    /// Write the cube to a new Zarr v2 (.zarr) store.
    fn write_zarr(&self, py: Python<'_>, dst: &Bound<'_, PyAny>) -> PyResult<()> {
        let dst = path_str(dst)?;
        py.detach_result(|| self.inner.write_zarr(&dst)).py()
    }

    /// Serialize the cube as NetCDF-4 bytes.
    fn to_netcdf_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = py.detach_result(|| self.inner.to_netcdf_bytes()).py()?;
        Ok(PyBytes::new(py, &bytes))
    }

    fn __repr__(&self) -> String {
        let (b, r, c) = self.inner.shape();
        format!(
            "SpectralCube(sensor={:?}, variable={:?}, shape=({}, {}, {}), ortho={})",
            self.inner.sensor().as_str(),
            self.inner.variable(),
            b,
            r,
            c,
            self.inner.orthorectified()
        )
    }
}

/// Open a hyperspectral scene from a local path, remote URL, or in-memory bytes.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (
    src,
    *,
    sensor = None,
    ortho = true,
    variable = None,
    product = None,
    group = None,
    wavelengths = None,
    fwhm = None,
    stac_item_json = None,
    stac_url = None,
    metadata_xml = None,
    filename = None,
))]
fn open_hyperspectral(
    py: Python<'_>,
    src: &Bound<'_, PyAny>,
    sensor: Option<&str>,
    ortho: bool,
    variable: Option<String>,
    product: Option<String>,
    group: Option<String>,
    wavelengths: Option<Vec<f64>>,
    fwhm: Option<Vec<f64>>,
    stac_item_json: Option<String>,
    stac_url: Option<String>,
    metadata_xml: Option<String>,
    filename: Option<String>,
) -> PyResult<PySpectralCube> {
    let sensor = sensor.map(str::parse::<Sensor>).transpose().py()?;
    let opts = OpenOptions { sensor, ortho, variable, product, group, wavelengths, fwhm, stac_item_json, stac_url, metadata_xml };
    let inner = if src.cast::<PyBytes>().is_ok() {
        let bytes: Vec<u8> = src.extract()?;
        let fname = filename.unwrap_or_else(|| {
            let is_tiff = matches!(bytes.get(..4), Some(b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+"));
            if is_tiff { "scene.tif".to_string() } else { "scene.nc".to_string() }
        });
        py.detach_result(|| hyperspectral::open_bytes(bytes, &fname, &opts)).py()?
    } else {
        let source = path_str(src)?;
        py.detach_result(|| hyperspectral::open(&source, &opts)).py()?
    };
    Ok(PySpectralCube { inner })
}

/// Auto-detect the hyperspectral sensor name from a file path or URL.
#[pyfunction]
fn detect_hyperspectral_sensor(py: Python<'_>, src: &Bound<'_, PyAny>) -> PyResult<&'static str> {
    let source = path_str(src)?;
    let sensor = py.detach_result(|| hyperspectral::detect_sensor(&source)).py()?;
    Ok(sensor.as_str())
}

/// Unpack a bit-packed EMIT L2A band mask of shape (rows, cols, packed_bytes) into (rows, cols, out_bands).
#[pyfunction]
#[pyo3(signature = (packed, out_bands = 285))]
fn unpack_emit_band_mask<'py>(py: Python<'py>, packed: PyReadonlyArray3<'py, u8>, out_bands: usize) -> PyResult<Bound<'py, PyArray3<u8>>> {
    let arr = packed.as_array();
    let shape = arr.shape();
    let (rows, cols, packed_bytes) = (shape[0], shape[1], shape[2]);
    let flat: Vec<u8> = arr.iter().copied().collect();
    let unpacked = py.detach_result(|| hyperspectral::unpack_emit_band_mask(&flat, rows, cols, packed_bytes, out_bands)).py()?;
    PyArray1::from_vec(py, unpacked).reshape([rows, cols, out_bands])
}

/// Build a boolean quality mask from an EMIT L2A mask cube (rows, cols, bands) and zero-based quality band indices.
///
/// A pixel is flagged (`True`) when any selected band is strictly positive (`> 0.0`). Fill values (such as
/// `-9999.0` or `NaN`) in one selected band neither set nor clear a flag set in another;
/// a pixel whose selected bands are all `0.0` or fill is left unflagged (`False`).
#[pyfunction]
fn build_emit_quality_mask<'py>(
    py: Python<'py>,
    mask: PyReadonlyArray3<'py, f32>,
    quality_bands: Vec<usize>,
) -> PyResult<Bound<'py, PyArray2<bool>>> {
    let arr = mask.as_array();
    let shape = arr.shape();
    let (rows, cols, bands) = (shape[0], shape[1], shape[2]);
    let flat: Vec<f32> = arr.iter().copied().collect();
    let qmask: Vec<bool> = py
        .detach_result(|| hyperspectral::build_emit_quality_mask(&flat, rows, cols, bands, &quality_bands))
        .py()?
        .into_iter()
        .map(|v| v != 0)
        .collect();
    PyArray1::from_vec(py, qmask).reshape([rows, cols])
}
