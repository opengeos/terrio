//! The COG writer that writes a few rows at a time: `terrio.rio`'s COG writes stream through it.

use crate::raster::{GcpTuple, parse_band_metadata, parse_gcps, promote_band1_color_table, raster_array_data, string_pairs, write_options};
use crate::{PyResultExt, invalid, with_warnings};
use numpy::{PyUntypedArray, PyUntypedArrayMethods};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use terrio::crs::SpatialRef;
use terrio::raster::RasterData;
use terrio::{DataType, RasterDataset};

/// A Cloud Optimized GeoTIFF written a few rows at a time, without the whole raster in memory:
/// each level's rows of tiles are compressed as they are complete (into temporary files), its
/// overviews computed from the rows they need as GDAL's COG driver computes them, and the file
/// laid out at the end, the same, byte for byte, as `Raster.write(..., driver="COG")` writes it.
/// With `mask`, `write` takes the rows of an internal mask with the pixels', and the file is the
/// one `Raster.write(..., driver="COG", mask=...)` writes. Overview factors, a source's overviews
/// to copy, area-matched overviews and compressions only the whole raster is encoded with are not
/// written this way.
///
/// Args:
///     path: The output path.
///     width: The number of columns.
///     height: The number of rows.
///     count: The number of bands.
///     dtype: The NumPy data type name, such as `"uint16"`.
///     transform: The GDAL-style geotransform.
///     crs: The CRS, or `None`.
///     nodata: The nodata value, or `None`.
///     metadata: Dataset metadata items.
///     compress: The compression, as for `Raster.write`.
///     bigtiff: Write a BigTIFF, whatever `options["BIGTIFF"]` says (by default, GDAL's
///         `BIGTIFF=IF_NEEDED`: when the file may exceed 4 GB).
///     options: GDAL creation options (COG's: `BLOCKSIZE`, `OVERVIEW_RESAMPLING`, `PREDICTOR`...).
///     band_metadata: One dictionary per band, as for `Raster.write`.
///     colormap: A color table, as for `Raster.write`.
///     gcps: Ground control points `(pixel, line, x, y, z)`, written instead of the transform.
///     rpc: The 92 RPC coefficients.
///     overview_resampling: The overviews' resampling when the options do not set it.
///     mask: Write an internal mask, whose rows `write` then takes too.
///
/// Raises:
///     TerrioError: If the options are not supported or the file cannot be created.
#[pyclass(module = "terrio", name = "CogWriter")]
pub struct PyCogWriter {
    inner: Option<terrio::GeoTiffWriter>,
    width: usize,
    count: usize,
    data_type: DataType,
    complex: bool,
}

#[pymethods]
impl PyCogWriter {
    #[new]
    #[pyo3(signature = (
        path, width, height, count, dtype, transform, crs=None, nodata=None, metadata=None, *,
        compress=None, bigtiff=false, options=None, band_metadata=None, colormap=None, gcps=None,
        rpc=None, overview_resampling=None, mask=false
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        path: &str,
        width: usize,
        height: usize,
        count: usize,
        dtype: &str,
        transform: [f64; 6],
        crs: Option<&str>,
        nodata: Option<f64>,
        metadata: Option<&Bound<'_, PyAny>>,
        compress: Option<String>,
        bigtiff: bool,
        options: Option<std::collections::BTreeMap<String, String>>,
        band_metadata: Option<Vec<Bound<'_, PyDict>>>,
        colormap: Option<Vec<[u8; 4]>>,
        gcps: Option<Vec<GcpTuple>>,
        rpc: Option<Vec<f64>>,
        overview_resampling: Option<String>,
        mask: bool,
    ) -> PyResult<Self> {
        if width == 0 || height == 0 || count == 0 {
            return Err(invalid("the raster is empty"));
        }
        let (data_type, complex) = crate::raster::storage_type(dtype)?;
        let crs = crs.map(SpatialRef::parse_literal).transpose().py()?.unwrap_or_default();
        let cfg = terrio::RasterConfig {
            cols: 1,
            rows: 1,
            bands: 1,
            nodata: nodata.unwrap_or(-9999.0),
            data_type,
            crs: crs.to_crs_info(),
            metadata: metadata.map(string_pairs).transpose()?.unwrap_or_default(),
            ..Default::default()
        };
        let mut raster = terrio::Raster::new(cfg);
        raster.cols = width;
        raster.rows = height;
        raster.bands = count
            .checked_mul(if complex { 2 } else { 1 })
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("band count overflows"))?;
        raster.data = RasterData::new_filled(data_type, 0, 0.0);
        let mut header = RasterDataset::new(raster, nodata.is_some());
        header.complex = complex;
        header.set_geo_transform(transform);
        let mut o = write_options(Some("COG"), compress, None, bigtiff)?;
        o.creation_options = crate::raster::validated_creation_options(options)?;
        o.band_metadata = band_metadata.unwrap_or_default().iter().map(parse_band_metadata).collect::<PyResult<_>>()?;
        o.color_table = promote_band1_color_table(&mut o.band_metadata, colormap.unwrap_or_default())?;
        o.gcps = parse_gcps(gcps);
        o.rpc = rpc.unwrap_or_default();
        o.overview_resampling = overview_resampling;
        if mask {
            o.mask = Some(Vec::new());
        }
        let inner = with_warnings(py, || terrio::GeoTiffWriter::create(path, &header, &o))?;
        Ok(Self { inner: Some(inner), width, count, data_type, complex })
    }

    /// The number of rows written so far.
    #[getter]
    fn rows_written(&self) -> usize {
        self.inner.as_ref().map_or(0, |w| w.rows_written())
    }

    /// Appends rows: a `(count, rows, width)` array (or `(rows, width)` for one band) of the
    /// writer's dtype, and the mask's `(rows, width)` uint8 rows (0 for invalid) when it has one.
    ///
    /// Args:
    ///     array: The rows. Real output requires the matching NumPy dtype. Complex output
    ///         accepts complex64 or complex128 and converts components to the selected storage
    ///         type; integer components round and saturate as GDAL 3.13.3 does. Use complex128
    ///         input to avoid narrowing components before integer rounding.
    ///     mask: The mask's rows.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the array's shape or dtype, or the mask's shape, is not the
    ///         writer's, a mask is given to a writer without one or none to a writer with one, or
    ///         the writer is closed.
    ///     TypeError: If the mask is not a 2-D uint8 array.
    #[pyo3(signature = (array, mask=None))]
    fn write(&mut self, py: Python<'_>, array: &Bound<'_, PyUntypedArray>, mask: Option<numpy::PyReadonlyArray2<'_, u8>>) -> PyResult<()> {
        let w = self.inner.as_mut().ok_or_else(|| invalid("the writer is closed"))?;
        let shape = array.shape().to_vec();
        let (bands, rows, cols) = match shape[..] {
            [r, c] => (1, r, c),
            [b, r, c] => (b, r, c),
            _ => return Err(invalid("expected a 2-D or 3-D array")),
        };
        if bands != self.count || cols != self.width {
            return Err(invalid(format!("expected {} bands of {} columns, got {bands} of {cols}", self.count, self.width)));
        }
        let (data, complex) = raster_array_data(array, self.complex.then_some(self.data_type))?;
        if complex != self.complex || data.data_type() != self.data_type {
            return Err(invalid("the array's dtype is not the writer's"));
        }
        // Flattened, a mask of the same size in another shape would mask other pixels.
        let mask: Option<Vec<u8>> = match mask {
            Some(m) if m.shape() != [rows, cols].as_slice() => {
                return Err(invalid(format!("expected a mask of {rows} rows of {cols} columns, got one of shape {:?}", m.shape())));
            }
            Some(m) => Some(m.as_array().iter().copied().collect()),
            None => None,
        };
        with_warnings(py, || w.write_rows(&data, rows, mask.as_deref()))
    }

    /// Computes the last overview rows, lays the file out and closes it.
    ///
    /// Raises:
    ///     InvalidArgumentError: If rows are missing.
    fn close(&mut self, py: Python<'_>) -> PyResult<()> {
        match self.inner.take() {
            Some(w) => with_warnings(py, || w.finish()),
            None => Ok(()),
        }
    }

    /// Closes the file without completing it: one for an object store is removed, and not sent.
    fn _discard(&mut self) {
        self.inner = None;
    }
}
