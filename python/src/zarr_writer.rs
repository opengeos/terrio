//! The Zarr writer that writes a block of chunks at a time: `to_raster` of a dask array streams through it.

use crate::raster::{
    parse_band_metadata, promote_band1_color_table, raster_array_data, storage_type, validated_creation_options, write_options,
};
use crate::{Detach, PyResultExt, invalid, issue_warnings, with_warnings};
use numpy::{PyUntypedArray, PyUntypedArrayMethods};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use terrio::crs::SpatialRef;
use terrio::raster::RasterData;
use terrio::{DataType, RasterDataset};

/// A new Zarr store whose array is written block by block, in any order and from several threads
/// (each call releases the GIL), so that an array computed in blocks is never held whole. The
/// store is complete when it is created, its chunks not yet written reading as the fill value (in
/// an object store, once `finish` wrote its metadata documents); the chunks of a block are the
/// bytes that `Raster.write(..., driver="Zarr")` gives them. Overviews (which resample the whole
/// raster), GCPs and complex samples are not written this way.
///
/// Args:
///     path: The store's path, which must not exist.
///     width: The number of columns.
///     height: The number of rows.
///     count: The number of bands.
///     dtype: The NumPy data type name, such as `"uint16"`.
///     transform: The GDAL-style geotransform.
///     crs: The CRS, or `None`.
///     nodata: The nodata value (the fill value), or `None`.
///     compress: The compression, as for `Raster.write`.
///     options: GDAL creation options (`FORMAT`, `BLOCKSIZE`, `GEOREFERENCING_CONVENTION`...).
///     band_metadata: One dictionary per band, as for `Raster.write`.
///
/// Raises:
///     TerrioError: If the path exists or the options are not supported.
#[pyclass(module = "terrio", name = "ZarrWriter", frozen)]
pub struct PyZarrWriter {
    inner: terrio::ZarrWriter,
    data_type: DataType,
}

#[pymethods]
impl PyZarrWriter {
    #[new]
    #[pyo3(signature = (
        path, width, height, count, dtype, transform, crs=None, nodata=None, *,
        compress=None, options=None, band_metadata=None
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
        compress: Option<String>,
        options: Option<std::collections::BTreeMap<String, String>>,
        band_metadata: Option<Vec<Bound<'_, PyDict>>>,
    ) -> PyResult<Self> {
        if width == 0 || height == 0 || count == 0 {
            return Err(invalid("the raster is empty"));
        }
        let (data_type, complex) = storage_type(dtype)?;
        if complex {
            return Err(invalid("complex samples are not written block by block"));
        }
        let crs = crs.map(SpatialRef::parse_literal).transpose().py()?.unwrap_or_default();
        // A header without pixels: a 1 by 1 raster whose size is then set, with no samples allocated.
        let cfg = terrio::RasterConfig {
            cols: 1,
            rows: 1,
            bands: 1,
            nodata: nodata.unwrap_or(-9999.0),
            data_type,
            crs: crs.to_crs_info(),
            ..Default::default()
        };
        let mut raster = terrio::Raster::new(cfg);
        raster.cols = width;
        raster.rows = height;
        raster.bands = count;
        raster.data = RasterData::new_filled(data_type, 0, 0.0);
        let mut header = RasterDataset::new(raster, nodata.is_some());
        header.set_geo_transform(transform);
        let mut o = write_options(Some("Zarr"), compress, None, false)?;
        o.creation_options = validated_creation_options(options)?;
        o.band_metadata = band_metadata.unwrap_or_default().iter().map(parse_band_metadata).collect::<PyResult<_>>()?;
        o.color_table = promote_band1_color_table(&mut o.band_metadata, Vec::new())?;
        let _ = terrio::warnings::take();
        let created = py.detach_result(|| terrio::ZarrWriter::create(path, &header, &o)).py();
        let warned = issue_warnings(py, terrio::warnings::take());
        let inner = match created {
            Ok(inner) => inner,
            Err(e) => {
                // A warning raised as an error (the store left behind) stays visible as the cause.
                if let Err(w) = warned {
                    e.set_cause(py, Some(w));
                }
                return Err(e);
            }
        };
        if let Err(e) = warned {
            // Warnings as errors: the store this call created is not left behind, or the error says why.
            if let Err(cleanup) = py.detach_result(|| inner.remove()).py() {
                e.set_cause(py, Some(cleanup));
            }
            return Err(e);
        }
        Ok(Self { inner, data_type })
    }

    /// Opens an existing local Zarr store to write blocks into it, at the chunks or shards they
    /// cover (a chunk is written whole, so a block replaces the chunks it covers). New chunks are
    /// encoded as the store's are (no compression, zlib, gzip, zstd or LZ4). The store's metadata,
    /// coordinates and georeferencing are left as they are, and the store is never removed.
    ///
    /// Args:
    ///     path: The store's path.
    ///
    /// Raises:
    ///     TerrioError: If the store is not local, has overviews, or encodes its chunks in a way
    ///         the writer does not reproduce.
    #[staticmethod]
    fn open(py: Python<'_>, path: &str) -> PyResult<Self> {
        let inner = py.detach_result(|| terrio::ZarrWriter::open(path)).py()?;
        let data_type = inner.data_type();
        Ok(Self { inner, data_type })
    }

    /// Opens an existing local Zarr store as `open` does, grown by `bands` along its band
    /// dimension: write the blocks of the new bands, then call `finish`, which writes the new
    /// shape. Readers see the store as it was until then.
    ///
    /// Args:
    ///     path: The store's path.
    ///     bands: The number of bands to append (more than 0).
    ///
    /// Raises:
    ///     TerrioError: If `open` refuses the store, its array has no band dimension, or it has a
    ///         coordinate array for its bands or consolidated metadata of Zarr v3.
    #[staticmethod]
    fn append(py: Python<'_>, path: &str, bands: usize) -> PyResult<Self> {
        let inner = py.detach_result(|| terrio::ZarrWriter::append(path, bands)).py()?;
        let data_type = inner.data_type();
        Ok(Self { inner, data_type })
    }

    /// The Zarr format of the store: 2 or 3.
    #[getter]
    fn zarr_format(&self) -> u8 {
        self.inner.zarr_format()
    }

    /// The dimension names of the array of a store opened with `open` or `append`, as its
    /// metadata has them (empty when it has none).
    #[getter]
    fn dimension_names(&self) -> Vec<String> {
        self.inner.dimension_names().to_vec()
    }

    /// The attributes of the array of a store opened with `open`, as JSON text.
    #[getter]
    fn attributes(&self) -> String {
        self.inner.attributes()
    }

    /// The chunk shape `(bands, rows, columns)`.
    #[getter]
    fn chunk_shape(&self) -> (usize, usize, usize) {
        let [b, y, x] = self.inner.chunk_shape();
        (b, y, x)
    }

    /// The shape `(bands, rows, columns)` a block is made of whole units of: the shard shape of a
    /// sharded store (``SHARD_SIZE``), or else the chunk shape.
    #[getter]
    fn block_shape(&self) -> (usize, usize, usize) {
        let [b, y, x] = self.inner.block_shape();
        (b, y, x)
    }

    /// Writes the chunks of a block.
    ///
    /// Args:
    ///     array: The block, `(bands, rows, columns)`, of the writer's dtype.
    ///     band: The block's first band (0-based).
    ///     row: Its first row.
    ///     column: Its first column.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the block is not made of whole units of `block_shape`, chunks
    ///         or shards (it starts on such a boundary and ends on one or at the array's edge), lies
    ///         outside the array, or is not of the writer's dtype.
    fn write_block(&self, py: Python<'_>, array: &Bound<'_, PyUntypedArray>, band: usize, row: usize, column: usize) -> PyResult<()> {
        let [bands, rows, cols] = array.shape()[..] else { return Err(invalid("expected a 3-D array (bands, rows, columns)")) };
        let (data, complex) = raster_array_data(array, None)?;
        if complex || data.data_type() != self.data_type {
            return Err(invalid("the array's dtype is not the writer's"));
        }
        with_warnings(py, || self.inner.write_block([band, row, column], [bands, rows, cols], &data))
    }

    /// Writes the overviews (``OVERVIEW_LEVELS``), once every block is written: each from the
    /// level above it, read back from the store a strip of rows at a time. In an object store
    /// (``s3://``, ``az://``), writes the metadata documents, without which the store does not open,
    /// and no block is written after.
    ///
    /// Raises:
    ///     TerrioError: If the store was removed, or a level cannot be read or written.
    fn finish(&self, py: Python<'_>) -> PyResult<()> {
        with_warnings(py, || self.inner.finish())
    }

    /// Takes no more blocks, after a failure, once the blocks being written have ended: one that
    /// ends later would overwrite a retry.
    fn stop(&self, py: Python<'_>) -> PyResult<()> {
        // Without the GIL: it waits for the blocks being written, which may need it to end.
        py.detach_value(|| self.inner.stop())
    }

    /// Removes the store, after a failure that leaves it incomplete.
    ///
    /// Raises:
    ///     OSError: If part of the store could not be removed (it is left).
    ///     TerrioError: If the store was removed before (nothing is removed again).
    fn remove(&self, py: Python<'_>) -> PyResult<()> {
        // Without the GIL: it waits for the blocks being written, which may need it to end.
        py.detach_result(|| self.inner.remove()).py()
    }
}
