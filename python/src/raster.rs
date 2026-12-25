//! The `Raster` class: a raster in memory, or a GeoTIFF read by window.

use crate::Detach;
use crate::{PyResultExt, crs_string, invalid, issue_warnings, with_warnings};
use numpy::{PyArray1, PyArrayDescrMethods, PyArrayDyn, PyArrayMethods, PyUntypedArray, PyUntypedArrayMethods};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyInt, PyList, PyTuple};
use terrio::crs::SpatialRef;
use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::OverviewSelection;
use terrio::ops::warp::RasterDataRef;
use terrio::raster::RasterData;
use terrio::{DataType, LazyRaster, RasterDataset, RasterWriteOptions, ResampledReadOptions, Window, WindowOptions};

/// A metadata domain as Python gets it: the band (from 1, 0 for the dataset), the domain, its items.
type BandDomain = (usize, String, Vec<(String, String)>);

/// The `nodata` of `Raster.from_array`.
struct NodataArg {
    value: f64,
    /// Exact decimal digits of a Python or NumPy integer, and whether `value` equals it.
    integer: Option<(String, bool)>,
}

impl<'a, 'py> FromPyObject<'a, 'py> for NodataArg {
    type Error = PyErr;

    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        let py = obj.py();
        // A Python integer first: NumPy rounds one to compare it with a float.
        let int = py.import("operator")?.call_method1("index", (&*obj,)).ok();
        let value = obj.extract::<f64>()?;
        let integer = match int {
            Some(int) => Some((int.str()?.to_string(), int.eq(value)?)),
            None => None,
        };
        Ok(Self { value, integer })
    }
}

fn integer_fits_dtype(digits: &str, dt: DataType) -> bool {
    match dt {
        DataType::U8 => digits.parse::<u8>().is_ok(),
        DataType::I8 => digits.parse::<i8>().is_ok(),
        DataType::U16 => digits.parse::<u16>().is_ok(),
        DataType::I16 => digits.parse::<i16>().is_ok(),
        DataType::U32 => digits.parse::<u32>().is_ok(),
        DataType::I32 => digits.parse::<i32>().is_ok(),
        DataType::U64 => digits.parse::<u64>().is_ok(),
        DataType::I64 => digits.parse::<i64>().is_ok(),
        DataType::F32 | DataType::F64 => true,
    }
}

/// A raster dataset: a grid of pixels in one or more bands, with georeferencing.
///
/// Rasters come from `terrio.open`, `terrio.open_raster` or `Raster.from_array`. A raster opened
/// with `lazy=True` (GeoTIFFs and COGs, local or remote) holds only its headers; `read` then
/// decodes, and for remote files fetches, only the tiles a window needs.
///
/// Bands are numbered from 1 and overviews from 0, as in GDAL.
///
/// A raster opened lazily from a path can be read from several threads at once: a read that
/// overlaps another reads with a second reader of the same path (see `Readers`).
#[pyclass(module = "terrio", name = "Raster", dict)]
pub struct PyRaster {
    pub(crate) inner: LazyRaster,
}

/// More readers of a raster opened lazily from `path`, kept in its `_readers` attribute: a read
/// that overlaps one in progress (which holds the raster's own reader) takes one of them, or
/// opens one, and leaves it for the next. Opening again reads the headers from the process-wide
/// caches. Each reader has its own file handle; their decoded chunks share the process-wide block
/// cache, under its one byte cap, without being shared between readers, except the bands of a
/// local GRIB file, which the readers of one version of the file share on Unix.
///
/// Tracks any CRS and band-description overrides assigned on the `Raster` so pooled, template,
/// and newly opened readers stay synchronized with the primary handle.
#[pyclass(frozen)]
pub(crate) struct Readers {
    path: String,
    /// The options of the thread that opened the raster (an `Env`, which is thread-local), so
    /// that a reader opened on another thread sees the dataset as the raster does: its sidecars,
    /// such as a `.msk` mask, ignored under `EMPTY_DIR` as they were at the open.
    options: terrio::config::ThreadOptions,
    /// Optional open-handle template for window sources (such as netCDF and HDF5) that clone an
    /// already-open backing file descriptor rather than reopening `path` by name, so overlapping
    /// reads stay pinned to the original file revision even across atomic replacements.
    template: Option<std::sync::Mutex<LazyRaster>>,
    spare: std::sync::Mutex<Vec<LazyRaster>>,
    crs_override: std::sync::Mutex<Option<SpatialRef>>,
    descriptions_override: std::sync::Mutex<Option<Vec<String>>>,
}

/// The most spare readers a raster keeps between reads. Each holds an open file for as long as
/// the raster lives, so a burst of many threads must not leave one
/// per thread; a reader past the bound is dropped, and reopening one later costs little because
/// its headers come from the process-wide caches. Four covers a small thread pool reading one
/// raster.
const MAX_SPARE_READERS: usize = 4;

impl Readers {
    /// Readers of `path`. A relative local path (including inside a selector, or the archive of a
    /// zip member) is made absolute now, so that a reader opened after the working directory
    /// changes opens the same file; URLs and other `/vsi` paths are kept as given. `None` when a
    /// relative name cannot be pinned (see `terrio::vfs::absolutize_reader_path`): reopening it
    /// by name later could open another file.
    pub(crate) fn new(path: &str) -> Option<Self> {
        let (path, can_reopen) = terrio::vfs::absolutize_reader_path(path);
        if !can_reopen {
            return None;
        }
        let mut options = terrio::config::ThreadOptions::capture();
        // Freeze the resolved limit, including an unset value, for readers opened later.
        let limit = "TERRIO_TIFF_MAX_CHUNK_BYTES";
        options.insert(limit.to_owned(), terrio::config::get(limit));
        Some(Self {
            path,
            options,
            template: None,
            spare: Default::default(),
            crs_override: Default::default(),
            descriptions_override: Default::default(),
        })
    }

    /// Readers backed by an already-open handle template (for example netCDF or HDF5 window
    /// sources), so spare readers stay on the original file revision instead of reopening by name.
    /// `path` and `options` are unused here: [`Readers::open`] clones the template's open handle,
    /// which opens no file and reads no configuration, so it needs neither a name nor the open's
    /// options.
    pub(crate) fn from_template(template: LazyRaster) -> Self {
        Self {
            path: String::new(),
            options: terrio::config::ThreadOptions::capture(),
            template: Some(std::sync::Mutex::new(template)),
            spare: Default::default(),
            crs_override: Default::default(),
            descriptions_override: Default::default(),
        }
    }

    /// Applies any CRS and band-description overrides to `r`. Returns `false` if a
    /// band-description override cannot be applied (for example, when the file on disk was
    /// replaced with a raster having a different band count).
    fn apply_overrides(&self, r: &mut LazyRaster) -> bool {
        if let Some(srs) = &*self.crs_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
            r.assign_crs(srs);
        }
        if let Some(names) = &*self.descriptions_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            && r.assign_band_descriptions(names).is_err()
        {
            return false;
        }
        true
    }

    /// Opens another reader with the options the raster was opened with, on whatever thread.
    fn open(&self) -> terrio::Result<LazyRaster> {
        let mut r = if let Some(template) = &self.template {
            let mut guard = template.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.try_clone_open().unwrap_or_else(|| guard.shared())
        } else {
            let _scope = self.options.enter();
            terrio::open_raster_lazy(&self.path)?
        };
        // A failed description sync means the file's band count changed since the override was set.
        // The read proceeds on this reader, and `with_reader` drops it instead of pooling it.
        let _ = self.apply_overrides(&mut r);
        Ok(r)
    }

    fn set_crs(&self, srs: &SpatialRef) {
        *self.crs_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(srs.clone());
        for reader in self.spare.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter_mut() {
            reader.assign_crs(srs);
        }
        if let Some(template) = &self.template {
            template.lock().unwrap_or_else(std::sync::PoisonError::into_inner).assign_crs(srs);
        }
    }

    fn set_band_descriptions(&self, names: &[String]) {
        *self.descriptions_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(names.to_vec());
        // Drop any pooled spare opened against a replaced file with a different band count.
        self.spare
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain_mut(|reader| reader.assign_band_descriptions(names).is_ok());
        if let Some(template) = &self.template {
            let _ = template.lock().unwrap_or_else(std::sync::PoisonError::into_inner).assign_band_descriptions(names);
        }
    }
}

#[pymethods]
impl Readers {
    /// The number of spare readers kept.
    fn __len__(&self) -> usize {
        self.spare.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }
}

impl PyRaster {
    /// Runs `read` on the raster's reader or, while another thread reads the raster, on another
    /// reader of its path (see [`Readers`]). A raster opened otherwise has one reader, which one
    /// thread at a time reads: an overlapping read raises, as before.
    pub(crate) fn with_reader<T>(slf: &Bound<'_, Self>, read: impl FnOnce(&mut LazyRaster) -> PyResult<T>) -> PyResult<T> {
        let busy = match slf.try_borrow_mut() {
            Ok(mut this) => return read(&mut this.inner),
            Err(busy) => busy,
        };
        let py = slf.py();
        let Ok(readers) = slf.getattr(pyo3::intern!(py, "_readers")) else { return Err(busy.into()) };
        let readers = readers.cast::<Readers>()?.get();
        let lock = || readers.spare.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let spare = lock().pop();
        let mut reader = match spare {
            Some(r) => r,
            None => py.detach_result(|| readers.open()).py()?,
        };
        let out = read(&mut reader);
        let mut spare = lock();
        if readers.apply_overrides(&mut reader) && spare.len() < MAX_SPARE_READERS {
            spare.push(reader);
        }
        out
    }

    fn with_readers(slf: &Bound<'_, Self>, f: impl FnOnce(&Readers)) {
        let py = slf.py();
        if let Ok(readers) = slf.getattr(pyo3::intern!(py, "_readers"))
            && let Ok(readers) = readers.cast::<Readers>()
        {
            f(readers.get());
        }
    }

    /// Wraps a raster in memory.
    pub(crate) fn from_dataset(ds: RasterDataset) -> Self {
        Self { inner: LazyRaster::from(ds) }
    }

    /// Runs `f` on the whole raster in memory, reading it first when it is lazy.
    pub(crate) fn with_dataset<R>(&mut self, f: impl FnOnce(&RasterDataset) -> terrio::Result<R>) -> terrio::Result<R> {
        match self.inner.dataset() {
            Some(ds) => f(ds),
            None => f(&self.inner.read()?),
        }
    }

    /// Writes the raster to `path` with `options`, streaming tile archives by tile row when lazy
    /// and falling back to a whole read when the source inventory is unavailable.
    pub(crate) fn write_with_options(&mut self, py: Python<'_>, path: &str, mut options: RasterWriteOptions) -> PyResult<()> {
        with_warnings(py, || {
            // A COG written from a GeoTIFF with overviews copies them in strips, as GDAL's COG driver does.
            if self.inner.copies_overviews(path, &options)? {
                return self.inner.write(path, &options);
            }
            if self.inner.can_stream_tile_archive(path, &options) {
                return self.inner.write(path, &options);
            }
            // Attach the source's own mask only for the whole-read `write_raster_dataset` fallback,
            // never before `LazyRaster::write` (where `copy_decision` would mistake it for a
            // caller-supplied destination mask).
            self.inner.keep_source_mask(&mut options, path);
            // The overviews of a COG are computed in the source's blocks, as `LazyRaster::write` does.
            options.source_block_size = options.source_block_size.or(self.inner.block_size());
            self.inner.prepare_output_mask(path, &mut options, Window::full(self.inner.width(), self.inner.height()), None)?;
            self.with_dataset(|ds| terrio::write_raster_dataset(ds, path, &options))
        })
    }

    fn crs_ref(&self) -> SpatialRef {
        self.inner.crs()
    }

    /// Whether the bands are complex (each held as a real and an imaginary band), in memory or
    /// read by window (complex GeoTIFFs).
    fn is_complex(&self) -> bool {
        self.inner.is_complex()
    }
}

/// Complex values from bands of real parts followed by bands of imaginary parts (band `k`'s
/// parts are bands `2k` and `2k + 1`), as a NumPy array of `complex64` (`complex128` for
/// 64-bit floats) of the given shape.
fn complex_to_numpy<'py>(py: Python<'py>, data: RasterData, plane: usize, shape: &[usize]) -> PyResult<Bound<'py, PyAny>> {
    complex_to_numpy_as(py, data, plane, shape, false)
}

fn complex_to_numpy_as<'py>(
    py: Python<'py>,
    data: RasterData,
    plane: usize,
    shape: &[usize],
    force_double: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let double = force_double || data.data_type() == DataType::F64;
    let v = data.to_f64_vec();
    let bands = v.len() / (2 * plane).max(1);
    let pairs = (0..bands).flat_map(|b| (0..plane).map(move |i| (b, i)));
    if double {
        let c: Vec<numpy::Complex64> =
            pairs.map(|(b, i)| numpy::Complex64::new(v[2 * b * plane + i], v[(2 * b + 1) * plane + i])).collect();
        Ok(PyArray1::from_vec(py, c).reshape(shape)?.into_any())
    } else {
        let c: Vec<numpy::Complex32> =
            pairs.map(|(b, i)| numpy::Complex32::new(v[2 * b * plane + i] as f32, v[(2 * b + 1) * plane + i] as f32)).collect();
        Ok(PyArray1::from_vec(py, c).reshape(shape)?.into_any())
    }
}

/// Moves pixels into a NumPy array of the given shape, without converting them.
pub(crate) fn to_numpy<'py>(py: Python<'py>, data: RasterData, shape: &[usize]) -> PyResult<Bound<'py, PyAny>> {
    macro_rules! arr {
        ($($v:ident),*) => {
            match data {
                $(RasterData::$v(v) => PyArray1::from_vec(py, v).reshape(shape)?.into_any(),)*
            }
        };
    }
    Ok(arr!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64))
}

/// Copies a NumPy array's values, in C order, into raster pixels.
pub(crate) fn from_numpy(array: &Bound<'_, PyUntypedArray>) -> PyResult<RasterData> {
    let py = array.py();
    let dtype = array.dtype();
    macro_rules! try_types {
        ($($t:ty => $v:ident),*) => {
            $(if dtype.is_equiv_to(&numpy::dtype::<$t>(py)) {
                // A slice copy, numpy making strided arrays contiguous first: walking the array
                // element by element cost a bounds-checked iterator step per value, where a
                // slice copy is one memcpy.
                // Only C-contiguous arrays are read in place: `as_slice` on a Fortran-ordered
                // array returns its memory order, not C order, so other layouts go through numpy.
                let a = array.cast::<PyArrayDyn<$t>>()?;
                if a.is_c_contiguous() && let Ok(values) = a.readonly().as_slice() {
                    return Ok(RasterData::$v(values.to_vec()));
                }
                let c = py.import("numpy")?.call_method1("ascontiguousarray", (a,))?;
                let c = c.cast::<PyArrayDyn<$t>>()?.readonly();
                return Ok(RasterData::$v(c.as_slice().map_err(|e| invalid(e.to_string()))?.to_vec()));
            })*
        };
    }
    try_types!(u8 => U8, i8 => I8, u16 => U16, i16 => I16, u32 => U32, i32 => I32, u64 => U64, i64 => I64, f32 => F32, f64 => F64);
    if dtype.is_equiv_to(&numpy::dtype::<bool>(py)) {
        let a = array.cast::<PyArrayDyn<bool>>()?.readonly();
        return Ok(RasterData::U8(a.as_array().iter().map(|b| *b as u8).collect()));
    }
    Err(invalid(format!("unsupported array dtype {dtype}: use a supported array in native byte order")))
}

/// The physical component type selected by a complex NumPy/GDAL sample name.
pub(crate) fn complex_dtype(dtype: &str) -> Option<DataType> {
    match dtype.to_ascii_lowercase().as_str() {
        "complex_int16" | "cint16" => Some(DataType::I16),
        "complex_int32" | "cint32" => Some(DataType::I32),
        "complex64" | "cfloat32" => Some(DataType::F32),
        "complex128" | "cfloat64" => Some(DataType::F64),
        _ => None,
    }
}

/// The physical storage type and complex flag shared by both TIFF row writers.
pub(crate) fn storage_type(dtype: &str) -> PyResult<(DataType, bool)> {
    if let Some(component) = complex_dtype(dtype) {
        return Ok((component, true));
    }
    let data_type = match dtype {
        "uint8" | "bool" => DataType::U8,
        "int8" => DataType::I8,
        "uint16" => DataType::U16,
        "int16" => DataType::I16,
        "uint32" => DataType::U32,
        "int32" => DataType::I32,
        "uint64" => DataType::U64,
        "int64" => DataType::I64,
        "float32" => DataType::F32,
        "float64" => DataType::F64,
        other => return Err(invalid(format!("unsupported dtype {other}"))),
    };
    Ok((data_type, false))
}

/// The rows of a writer's mask as `write_rows` takes them, checked to be `rows` of `width`.
fn mask_rows(mask: Option<numpy::PyReadonlyArray2<'_, u8>>, rows: usize, width: usize) -> PyResult<Option<Vec<u8>>> {
    match mask {
        // Flattened, a mask of the same size in another shape would mask other pixels.
        Some(m) if m.shape() != [rows, width].as_slice() => {
            Err(invalid(format!("expected a mask of {rows} rows of {width} columns, got one of shape {:?}", m.shape())))
        }
        Some(m) => Ok(Some(m.as_array().iter().copied().collect())),
        None => Ok(None),
    }
}

/// Appends an array's rows, and their mask's, to a writer of `count` bands of `width` columns and
/// of a data type, complex or not (`GeoTiffWriter.write` and `CogWriter.write`).
pub(crate) fn write_rows(
    py: Python<'_>,
    writer: &mut terrio::GeoTiffWriter,
    array: &Bound<'_, PyUntypedArray>,
    mask: Option<numpy::PyReadonlyArray2<'_, u8>>,
    (count, width): (usize, usize),
    (data_type, is_complex): (DataType, bool),
) -> PyResult<()> {
    let (bands, rows, cols) = match array.shape()[..] {
        [r, c] => (1, r, c),
        [b, r, c] => (b, r, c),
        _ => return Err(invalid("expected a 2-D or 3-D array")),
    };
    if bands != count || cols != width {
        return Err(invalid(format!("expected {count} bands of {width} columns, got {bands} of {cols}")));
    }
    let (data, complex) = raster_array_data(array, is_complex.then_some(data_type))?;
    if complex != is_complex || data.data_type() != data_type {
        return Err(invalid("the array's dtype is not the writer's"));
    }
    let mask = mask_rows(mask, rows, width)?;
    with_warnings(py, || writer.write_rows(&data, rows, mask.as_deref()))
}

/// A raster in memory of the shape `(bands, rows, cols)`, of the samples `data` gives and whether
/// they are complex.
#[allow(clippy::too_many_arguments)]
fn raster_of(
    py: Python<'_>,
    (bands, rows, cols): (usize, usize, usize),
    data: impl FnOnce() -> PyResult<(RasterData, bool)>,
    transform: [f64; 6],
    crs: Option<&str>,
    nodata: Option<NodataArg>,
    metadata: Option<&Bound<'_, PyAny>>,
    keep_nodata: bool,
) -> PyResult<PyRaster> {
    let metadata = metadata.map(string_pairs).transpose()?.unwrap_or_default();
    let crs = crs.map(SpatialRef::parse_literal).transpose().py()?.unwrap_or_default();
    let (data, complex) = data()?;
    let bands = bands * if complex { 2 } else { 1 };
    let dt = data.data_type();
    let float = matches!(dt, DataType::F32 | DataType::F64);
    let (mut declared, mut kept, mut lost) = (None, None, None);
    match nodata {
        Some(NodataArg { value, .. }) if keep_nodata => kept = Some(value),
        // Exact integer checks on integer dtypes: reject out-of-range integers (including
        // `2**64` on `uint64` and `2**63` on `int64`, which are exact in `f64`), and reject
        // in-range integers that `f64` rounds except `u64::MAX` and `i64::MAX`, which core
        // matches via the cast back.
        Some(NodataArg { integer: Some((digits, exact)), value }) if !float => {
            if !integer_fits_dtype(&digits, dt) {
                lost = Some(format!("nodata value {digits} cannot be held by {} pixels; the raster has no nodata value", dt.as_str()));
            } else if !exact
                && !(dt == DataType::U64 && digits == u64::MAX.to_string())
                && !(dt == DataType::I64 && digits == i64::MAX.to_string())
            {
                lost = Some(format!(
                    "nodata value {digits} cannot be held exactly by a 64-bit float, as nodata is stored; the raster has no nodata value"
                ));
            } else {
                declared = Some(value);
            }
        }
        Some(NodataArg { value, .. }) => declared = Some(value),
        None => {}
    }
    let mut ds = with_warnings(py, || terrio::dataset_from_array(data, bands, rows, cols, transform, &crs, declared))?;
    issue_warnings(py, lost.into_iter().collect())?;
    ds.raster.metadata = metadata;
    ds.complex = complex;
    if let Some(value) = kept {
        ds.raster.nodata = value;
        ds.has_nodata = true;
    }
    Ok(PyRaster::from_dataset(ds))
}

/// Complex band-major arrays become adjacent real/imaginary component planes.
pub(crate) fn raster_array_data(array: &Bound<'_, PyUntypedArray>, target: Option<DataType>) -> PyResult<(RasterData, bool)> {
    let py = array.py();
    let dtype = array.dtype();
    let shape = array.shape();
    if shape.len() < 2 {
        return Err(invalid("expected nonempty raster rows and columns"));
    }
    let plane = shape[shape.len() - 2] * shape[shape.len() - 1];
    macro_rules! complex {
        ($c:ty, $variant:ident, $to_f64:expr) => {
            if dtype.is_equiv_to(&numpy::dtype::<$c>(py)) {
                let contiguous = py.import("numpy")?.call_method1("ascontiguousarray", (array,))?;
                let readonly = contiguous.cast::<PyArrayDyn<$c>>()?.readonly();
                let values = readonly.as_slice().map_err(|e| invalid(e.to_string()))?;
                if let Some(target) = target {
                    // Band-major, each band's real plane then its imaginary plane. An empty array
                    // has no bands, so the chunk size only has to be nonzero.
                    let components = values
                        .chunks_exact(plane.max(1))
                        .flat_map(|band| band.iter().map(|v| $to_f64(v.re)).chain(band.iter().map(|v| $to_f64(v.im))));
                    return Ok((terrio::complex_components_from_iter(components, target).py()?, true));
                }
                let mut parts = Vec::with_capacity(values.len() * 2);
                if plane != 0 {
                    for band in values.chunks_exact(plane) {
                        parts.extend(band.iter().map(|v| v.re));
                        parts.extend(band.iter().map(|v| v.im));
                    }
                }
                let data = RasterData::$variant(parts);
                return Ok((data, true));
            }
        };
    }
    complex!(numpy::Complex32, F32, f64::from);
    complex!(numpy::Complex64, F64, std::convert::identity::<f64>);
    if target.is_some() {
        return Err(invalid("a complex sample type requires a complex NumPy array in native byte order"));
    }
    Ok((from_numpy(array)?, false))
}

/// Runs `f` on a NumPy array's values in C order, read where they are when the array is
/// C-contiguous and not writeable, copied first (`from_numpy`) otherwise. `f` may release the
/// GIL only when `borrowed` is false. A read-only flag does not exclude writable aliases, so
/// the borrowed path must keep Python threads from mutating those aliases. As with other NumPy
/// borrows, callers must exclude native writers already running outside the GIL. While borrowed,
/// `f` must not call Python (including warning callbacks or error conversion).
pub(crate) fn with_numpy<R>(array: &Bound<'_, PyUntypedArray>, f: impl FnOnce(RasterDataRef<'_>, bool) -> R) -> PyResult<R> {
    let py = array.py();
    let writeable: bool = array.getattr("flags")?.getattr("writeable")?.extract()?;
    if !writeable && array.is_c_contiguous() {
        let dtype = array.dtype();
        macro_rules! try_types {
            ($($t:ty => $v:ident),*) => {
                $(if dtype.is_equiv_to(&numpy::dtype::<$t>(py))
                    && let Ok(a) = array.cast::<PyArrayDyn<$t>>()
                    && let Ok(a) = a.try_readonly()
                    && let Ok(values) = a.as_slice()
                {
                    return Ok(f(RasterDataRef::$v(values), true));
                })*
            };
        }
        try_types!(u8 => U8, i8 => I8, u16 => U16, i16 => I16, u32 => U32, i32 => I32, u64 => U64, i64 => I64, f32 => F32, f64 => F64);
    }
    let data = from_numpy(array)?;
    Ok(f(RasterDataRef::from(&data), false))
}

/// A 4-element integer pixel window `(col_off, row_off, width, height)` parsed from Python.
///
/// Negative values and integers larger than `usize::MAX` are kept as formatted strings so
/// callers can raise the same out-of-bounds `InvalidArgumentError` as [`Window::check`] (or
/// `xyz`'s `srcwin` check) instead of PyO3's `OverflowError`.
pub(crate) enum WindowArg {
    /// All four components fit in `usize`.
    Valid(Window),
    /// At least one component was an integer outside `0..=usize::MAX`.
    OutOfRange { x: String, y: String, width: String, height: String },
}

impl WindowArg {
    /// Resolves this window against an image (or overview) of `width` x `height` pixels,
    /// returning a [`terrio::Error::InvalidArgument`] matching [`Window::check`] when any
    /// component is negative or exceeds `usize::MAX`.
    pub(crate) fn resolve_window(&self, width: usize, height: usize) -> terrio::Result<Window> {
        match self {
            Self::Valid(w) => Ok(*w),
            Self::OutOfRange { x, y, width: w, height: h } => {
                Err(terrio::Error::InvalidArgument(format!("window {w}x{h} at ({x}, {y}) is outside the {width}x{height} image")))
            }
        }
    }

    /// Resolves this window for `xyz`'s `srcwin` against a raster of `width` x `height` pixels,
    /// returning a [`terrio::Error::InvalidArgument`] matching `check_xyz` when any component is
    /// negative or exceeds `usize::MAX`.
    pub(crate) fn resolve_xyz_srcwin(&self, width: usize, height: usize) -> terrio::Result<[usize; 4]> {
        match self {
            Self::Valid(w) => Ok([w.x, w.y, w.width, w.height]),
            Self::OutOfRange { x, y, width: w, height: h } => {
                Err(terrio::Error::InvalidArgument(format!("srcwin {x} {y} {w} {h} is outside the {width}x{height} raster")))
            }
        }
    }
}

/// Parses one integer component of a pixel window from Python.
fn parse_window_int(value: &Bound<'_, PyAny>, name: &str) -> PyResult<Result<usize, String>> {
    let bad = || invalid(format!("{name} must be a 4-tuple of integers (col_off, row_off, width, height)"));
    if value.is_instance_of::<PyBool>() {
        return Err(bad());
    }
    let int_obj = if value.is_instance_of::<PyInt>() {
        value.clone()
    } else {
        let py = value.py();
        py.import(pyo3::intern!(py, "operator"))?.call_method1(pyo3::intern!(py, "index"), (value,)).map_err(|_| bad())?
    };
    match int_obj.extract::<usize>() {
        Ok(n) => Ok(Ok(n)),
        Err(_) => {
            let text = int_obj
                .str()
                .map(|s| s.to_string())
                .unwrap_or_else(|_| if int_obj.lt(0).unwrap_or(false) { "<negative overflow>".into() } else { "<overflow>".into() });
            Ok(Err(text))
        }
    }
}

/// Parses a `(col_off, row_off, width, height)` pixel window from Python without raising
/// `OverflowError` on negative or overflowing integer components.
pub(crate) fn parse_window(obj: &Bound<'_, PyAny>, name: &str) -> PyResult<WindowArg> {
    let bad = || invalid(format!("{name} must be a 4-tuple of integers (col_off, row_off, width, height)"));
    let items: [Bound<'_, PyAny>; 4] = if let Ok(tuple) = obj.cast::<PyTuple>() {
        if tuple.len() != 4 {
            return Err(bad());
        }
        [tuple.get_item(0)?, tuple.get_item(1)?, tuple.get_item(2)?, tuple.get_item(3)?]
    } else if let Ok(list) = obj.cast::<PyList>() {
        if list.len() != 4 {
            return Err(bad());
        }
        [list.get_item(0)?, list.get_item(1)?, list.get_item(2)?, list.get_item(3)?]
    } else {
        return Err(bad());
    };
    let parsed = [
        parse_window_int(&items[0], name)?,
        parse_window_int(&items[1], name)?,
        parse_window_int(&items[2], name)?,
        parse_window_int(&items[3], name)?,
    ];
    match parsed {
        [Ok(x), Ok(y), Ok(w), Ok(h)] => Ok(WindowArg::Valid(Window::new(x, y, w, h))),
        [x, y, w, h] => {
            let fmt = |v: Result<usize, String>| v.map_or_else(|s| s, |n| n.to_string());
            Ok(WindowArg::OutOfRange { x: fmt(x), y: fmt(y), width: fmt(w), height: fmt(h) })
        }
    }
}

/// The pixel dimensions `(width, height)` of the raster or its selected overview.
fn level_size(inner: &LazyRaster, overview: Option<usize>) -> PyResult<(usize, usize)> {
    match overview {
        None => Ok((inner.width(), inner.height())),
        Some(i) => inner
            .overviews()
            .get(i)
            .copied()
            .ok_or_else(|| invalid(format!("no overview {i}: the raster has {} overview(s)", inner.overviews().len()))),
    }
}

/// Parses a `band` argument: `None` (all bands), an int, or a sequence of ints. Returns the bands
/// and whether a single band was asked for.
fn parse_bands(band: Option<&Bound<'_, PyAny>>) -> PyResult<(Vec<usize>, bool)> {
    match band {
        None => Ok((Vec::new(), false)),
        Some(b) => match b.extract::<usize>() {
            Ok(i) => Ok((vec![i], true)),
            Err(_) => Ok((b.extract::<Vec<usize>>().map_err(|_| invalid("band must be an int or a sequence of ints"))?, false)),
        },
    }
}

/// Parses the `overview` argument of a resampled read: `"AUTO"`, `"AUTO-n"`, `"NONE"`, an
/// overview number (an int or its digits), or `None` for `"AUTO"`.
fn parse_overview_selection(overview: Option<&Bound<'_, PyAny>>) -> PyResult<OverviewSelection> {
    match overview {
        None => Ok(OverviewSelection::Auto),
        Some(o) => match o.extract::<usize>() {
            Ok(i) => Ok(OverviewSelection::Level(i)),
            Err(_) => {
                let text =
                    o.extract::<String>().map_err(|_| invalid("overview must be \"AUTO\", \"AUTO-n\", \"NONE\" or an overview number"))?;
                OverviewSelection::parse(&text).py()
            }
        },
    }
}

impl PyRaster {
    /// The options of a resampled read, from the arguments `read_resampled` takes, with the bands
    /// as the raster numbers them (a complex band's real and imaginary parts), and whether a
    /// single band was asked for.
    fn resampled_options(
        &self,
        size: (usize, usize),
        band: Option<&Bound<'_, PyAny>>,
        window: Option<(f64, f64, f64, f64)>,
        resampling: &str,
        overview: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(ResampledReadOptions, bool)> {
        let (mut bands, single) = parse_bands(band)?;
        if self.is_complex() {
            if bands.is_empty() {
                bands = (1..=self.inner.band_count()).collect();
            } else {
                let count = self.inner.band_count() / 2;
                if let Some(b) = bands.iter().find(|b| **b == 0 || **b > count) {
                    return Err(invalid(format!("no band {b}: the raster has {count} band(s)")));
                }
                bands = bands.iter().flat_map(|b| [2 * b - 1, 2 * b]).collect();
            }
        }
        let options = ResampledReadOptions {
            bands,
            window,
            size,
            resampling: Resampling::parse(resampling).py()?,
            overview: parse_overview_selection(overview)?,
        };
        Ok((options, single))
    }
}

#[pymethods]
impl PyRaster {
    /// The width in pixels.
    #[getter]
    fn width(&self) -> usize {
        self.inner.width()
    }

    /// The height in pixels.
    #[getter]
    fn height(&self) -> usize {
        self.inner.height()
    }

    /// The number of bands.
    #[getter]
    fn count(&self) -> usize {
        if self.is_complex() { self.inner.band_count() / 2 } else { self.inner.band_count() }
    }

    /// The shape of the array `read()` returns: `(count, height, width)`.
    #[getter]
    fn shape(&self) -> (usize, usize, usize) {
        (self.count(), self.inner.height(), self.inner.width())
    }

    /// The pixel type, as a NumPy dtype name such as `"uint8"` or `"float32"`; `"complex64"` or
    /// `"complex128"` for complex bands (GDAL's `CInt16`... `CFloat64`).
    #[getter]
    fn dtype(&self) -> &'static str {
        match (self.is_complex(), self.inner.data_type()) {
            (true, DataType::F64) => "complex128",
            (true, _) => "complex64",
            (false, t) => t.as_str(),
        }
    }

    /// GDAL's name of the bands' data type: `Byte`, `UInt16`, `Float32`... and `CInt16`,
    /// `CInt32`, `CFloat32` or `CFloat64` for complex bands (whose `dtype` is `complex64` or
    /// `complex128`).
    #[getter]
    fn data_type(&self) -> String {
        let name = terrio::info::gdal_type_name(self.inner.data_type());
        if self.is_complex() { format!("C{name}") } else { name.to_string() }
    }

    /// Where the longitude and latitude of each pixel are, for swaths and other rasters
    /// georeferenced by geolocation arrays: GDAL's `GEOLOCATION` metadata items (`X_DATASET`,
    /// `Y_DATASET`, `PIXEL_STEP`...), or `None`.
    #[getter]
    fn geolocation(&self) -> Option<Vec<(String, String)>> {
        self.inner.dataset().and_then(|d| d.geolocation.as_ref()).map(|g| g.items())
    }

    /// The description and metadata of each band, for formats that report them per band:
    /// one dictionary per band with its `description`, `color_interp` (GDAL's name, or `None`),
    /// `items` (GDAL's default domain), and optionally `scale`, `offset` and `unit` (when the
    /// band declares them, in the file or its `.aux.xml` sidecar, as GeoTIFF and VRT bands can),
    /// `color_association`, `categories`, and `rat` (in `gdalinfo -json` structure), or an empty list.
    #[getter]
    fn band_metadata<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDict>>> {
        self.inner
            .band_metadata()
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let d = PyDict::new(py);
                d.set_item("description", &m.description)?;
                d.set_item("color_interp", &m.color_interp)?;
                // Only those the band declares, as `Raster.write` takes them.
                for (key, value) in [("scale", m.scale), ("offset", m.offset)] {
                    if let Some(value) = value {
                        d.set_item(key, value)?;
                    }
                }
                if let Some(unit) = &m.unit {
                    d.set_item("unit", unit)?;
                }
                if let Some(association) = m.color_association {
                    d.set_item("color_association", association)?;
                }
                let items = PyDict::new(py);
                for (k, v) in &m.items {
                    items.set_item(k, v)?;
                }
                d.set_item("items", items)?;
                if !m.categories.is_empty() {
                    d.set_item("categories", &m.categories)?;
                }
                let ct = self.inner.band_color_table(i + 1);
                if !ct.is_empty() {
                    let entries: Vec<(u8, u8, u8, u8)> = ct.iter().map(|c| (c[0], c[1], c[2], c[3])).collect();
                    d.set_item("color_table", entries)?;
                }
                if let Some(rat) = m.rat.as_ref().filter(|r| !r.is_empty()) {
                    d.set_item("rat", rat_to_py(py, rat)?)?;
                }
                Ok(d)
            })
            .collect()
    }

    /// The description of each band (one per complex band for complex rasters), `None` where a
    /// band has none.
    #[getter]
    fn band_descriptions(&self) -> Vec<Option<String>> {
        let n = self.count();
        let meta = self.inner.band_metadata();
        (0..n).map(|i| meta.get(i).and_then(|m| m.description.clone())).collect()
    }

    /// The color table of a one-based band: `(r, g, b, a)` entries from index 0 (GDAL's
    /// `GetColorTable`), or `None` when the band has none.
    #[pyo3(signature = (band=1))]
    fn band_color_table(&self, band: usize) -> Option<Vec<(u8, u8, u8, u8)>> {
        let table = self.inner.band_color_table(band);
        (!table.is_empty()).then(|| table.iter().map(|c| (c[0], c[1], c[2], c[3])).collect())
    }

    /// Category names of a one-based band, indexed from 0 (GDAL's `GetCategoryNames`), or an
    /// empty list when the band has none.
    #[pyo3(signature = (band=1))]
    fn band_categories(&self, band: usize) -> Vec<String> {
        self.inner.band_categories(band).to_vec()
    }

    /// The raster attribute table of a one-based band (GDAL's `GetDefaultRAT`), in `gdalinfo
    /// -json`'s `rat` format, or `None` when the band has none.
    #[pyo3(signature = (band=1))]
    fn band_rat<'py>(&self, py: Python<'py>, band: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        self.inner.band_rat(band).filter(|r| !r.is_empty()).map(|rat| rat_to_py(py, rat)).transpose()
    }

    /// The nodata value of each band, when the bands declare different ones (GRIB); otherwise an
    /// empty list (every band has `nodata`).
    #[getter]
    fn band_nodata(&self) -> Vec<Option<f64>> {
        self.inner.band_nodata_values().to_vec()
    }

    /// Metadata domains other than the default one, as GDAL reports them, for formats that report
    /// them (JPEG 2000's `IMAGE_STRUCTURE`): `(band, domain, items)` triples, the band from 1, 0
    /// for the dataset.
    #[getter]
    fn metadata_domains(&self) -> Vec<BandDomain> {
        self.inner.metadata_domains().iter().map(|(b, d, items)| (b.map_or(0, |b| b + 1), d.clone(), items.clone())).collect()
    }

    /// The color table of band 1: `(r, g, b, a)` entries from index 0, or `None` when the raster
    /// has none.
    #[getter]
    fn color_table(&self) -> Option<Vec<(u8, u8, u8, u8)>> {
        let table = self.inner.color_table();
        (!table.is_empty()).then(|| table.iter().map(|c| (c[0], c[1], c[2], c[3])).collect())
    }

    /// The metadata items a driver other than the GeoTIFF one read, as `(key, value)` pairs:
    /// dataset items (netCDF's `NC_GLOBAL#title`, `NETCDF_DIM_time_VALUES`...), band items as
    /// `BAND_<n>#<key>`, and subdatasets as `SUBDATASET_<n>_NAME`. Empty for GeoTIFFs, whose
    /// metadata is in their `GDAL_METADATA` tag.
    #[getter]
    fn metadata(&self) -> Vec<(String, String)> {
        self.inner.metadata()
    }

    /// Names of subdatasets declared in the open raster's metadata, without reopening it.
    #[getter]
    fn subdatasets(&self) -> Vec<String> {
        self.inner.subdatasets().into_iter().map(|s| s.name).collect()
    }

    /// The nodata value, or `None` when the raster declares none.
    #[getter]
    fn nodata(&self) -> Option<f64> {
        self.inner.nodata()
    }

    /// The CRS: `"EPSG:xxxx"` (or `"ESRI:xxxx"`) when its code is known, otherwise its WKT, or
    /// `None`.
    #[getter]
    fn crs(&self) -> Option<String> {
        crs_string(&self.crs_ref())
    }

    /// The CRS as WKT, or `None` when it is unknown.
    #[getter]
    fn crs_wkt(&self) -> Option<String> {
        self.crs_ref().to_wkt()
    }

    /// Assigns `crs` as the raster's CRS without reprojecting, as `gdal_translate -a_srs` does
    /// (reference: GDAL 3.13.3). `None` or `""` removes it. Pixels are not read, and the source
    /// file is unchanged.
    ///
    /// Args:
    ///     crs: The CRS (`"EPSG:4326"`, WKT, PROJ string), or `None` / `""` to clear it.
    ///
    /// Raises:
    ///     CRSError: If `crs` cannot be parsed.
    ///     InvalidArgumentError: If a read is currently in progress on this raster.
    #[pyo3(signature = (crs=None))]
    fn assign_crs(slf: &Bound<'_, Self>, crs: Option<&str>) -> PyResult<()> {
        let srs = match crs {
            Some(s) if !s.is_empty() => SpatialRef::parse_literal(s).py()?,
            _ => SpatialRef::default(),
        };
        let mut this = slf.try_borrow_mut().map_err(|_| invalid("cannot modify raster while a read is in progress"))?;
        this.inner.assign_crs(&srs);
        Self::with_readers(slf, |readers| readers.set_crs(&srs));
        Ok(())
    }

    /// Assigns per-band descriptions without reading pixels, as `gdal raster edit
    /// --band-description` applied to a virtual copy (reference: GDAL 3.13.3). `None` or `""`
    /// clears a band's description, and the source file is unchanged.
    ///
    /// Args:
    ///     descriptions: Sequence of strings or `None`, one entry per band (per complex band for
    ///         complex rasters).
    ///
    /// Raises:
    ///     InvalidArgumentError: If `descriptions` is not a sequence, contains an element that is
    ///         neither a string nor `None`, its length mismatches the raster's band count, or a
    ///         read is currently in progress on this raster.
    fn assign_band_descriptions(slf: &Bound<'_, Self>, descriptions: &Bound<'_, PyAny>) -> PyResult<()> {
        if descriptions.is_instance_of::<pyo3::types::PyString>() || descriptions.is_instance_of::<pyo3::types::PyBytes>() {
            return Err(invalid("descriptions must be a sequence of strings or None, not a single string"));
        }
        let seq =
            descriptions.cast::<pyo3::types::PySequence>().map_err(|_| invalid("descriptions must be a sequence of strings or None"))?;
        let names: Vec<String> = seq
            .try_iter()
            .map_err(|_| invalid("descriptions must be a sequence of strings or None"))?
            .map(|item| {
                let item = item?;
                if item.is_none() {
                    Ok(String::new())
                } else {
                    item.extract::<String>().map_err(|_| invalid("each band description must be a string or None"))
                }
            })
            .collect::<PyResult<_>>()?;
        let mut this = slf.try_borrow_mut().map_err(|_| invalid("cannot modify raster while a read is in progress"))?;
        this.inner.assign_band_descriptions(&names).py()?;
        Self::with_readers(slf, |readers| readers.set_band_descriptions(&names));
        Ok(())
    }

    /// The GDAL-style geotransform `(x_origin, pixel_width, row_rotation, y_origin,
    /// column_rotation, pixel_height)`.
    #[getter]
    fn transform(&self) -> (f64, f64, f64, f64, f64, f64) {
        let g = self.inner.geo_transform();
        (g[0], g[1], g[2], g[3], g[4], g[5])
    }

    /// Whether the raster has a geotransform of its own: `False` for an unreferenced image or a
    /// GCP-only dataset, whose `transform` is the unit-pixel fallback `(0, 1, 0, height, 0, -1)`.
    #[getter]
    fn has_transform(&self) -> bool {
        self.inner.has_geo_transform()
    }

    /// Ground control points of the raster, as `(pixel, line, x, y, z)` tuples.
    #[getter]
    fn gcps(&self) -> Vec<(f64, f64, f64, f64, f64)> {
        self.inner.gcps().iter().map(|g| (g.pixel, g.line, g.x, g.y, g.z)).collect()
    }

    /// The pixel size `(x_resolution, y_resolution)`, both positive.
    #[getter]
    fn res(&self) -> (f64, f64) {
        let g = self.inner.geo_transform();
        (g[1].hypot(g[4]), g[2].hypot(g[5]))
    }

    /// The extent `(min_x, min_y, max_x, max_y)` in CRS units.
    #[getter]
    fn bounds(&self) -> (f64, f64, f64, f64) {
        let e = self.inner.extent();
        (e.x_min, e.y_min, e.x_max, e.y_max)
    }

    /// The name of the format driver that read the raster, such as `"GTiff"`.
    #[getter]
    fn driver(&self) -> &'static str {
        self.inner.driver().name()
    }

    /// The overview sizes `[(width, height), ...]`, largest first. Empty unless lazy.
    #[getter]
    fn overviews(&self) -> Vec<(usize, usize)> {
        self.inner.overviews()
    }

    /// Whether pixels are read on demand from the file, rather than held in memory.
    #[getter]
    fn is_lazy(&self) -> bool {
        self.inner.is_lazy()
    }

    /// Reads pixels into a NumPy array of the raster's own dtype.
    ///
    /// Args:
    ///     band: The band to read (an int, numbered from 1), a sequence of bands, or `None` for
    ///         all bands.
    ///     window: The pixels to read, `(col_off, row_off, width, height)`, or `None` for the
    ///         whole image. With `overview`, in the overview's pixels.
    ///     overview: Read this overview (0 is the largest) instead of the full resolution.
    ///     out_dtype: NumPy output dtype. complex128 preserves every Int32 complex component.
    ///
    /// Returns:
    ///     numpy.ndarray: An array of shape `(rows, cols)` when `band` is an int, otherwise
    ///     `(bands, rows, cols)`; complex bands come as `complex64` (or `complex128`) values.
    ///
    /// Raises:
    ///     InvalidArgumentError: If a band, the window or the overview does not exist.
    ///     ResourceLimitError: If the native read exceeds its resource policy, or its subsequent
    ///         NumPy conversion exceeds usable memory. Native window storage is checked by the
    ///         reader; NumPy working buffers are checked after that read and before conversion.
    ///         Conversion admission applies to both real and complex rasters.
    #[pyo3(signature = (band=None, window=None, overview=None, *, out_dtype=None))]
    fn read<'py>(
        slf: &Bound<'py, Self>,
        band: Option<&Bound<'py, PyAny>>,
        window: Option<&Bound<'py, PyAny>>,
        overview: Option<usize>,
        out_dtype: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let out_dtype = out_dtype.map(|d| py.import("numpy")?.call_method1("dtype", (d,))).transpose()?;
        let dtype_name = out_dtype.as_ref().map(|d| d.getattr("name")?.extract::<String>()).transpose()?;
        let double = matches!(dtype_name.as_deref(), Some("complex128" | "float64" | "int32" | "uint32" | "int64" | "uint64"));
        let (mut bands, single) = parse_bands(band)?;
        let window = window.map(|w| parse_window(w, "window")).transpose()?;
        Self::with_reader(slf, |inner| {
            let complex = inner.is_complex();
            if complex {
                // A complex band's real and imaginary parts.
                if bands.is_empty() {
                    bands = (1..=inner.band_count()).collect();
                } else {
                    // Checked by the complex bands' numbers, which the parts' numbers are not.
                    let count = inner.band_count() / 2;
                    if let Some(b) = bands.iter().find(|b| **b == 0 || **b > count) {
                        return Err(invalid(format!("no band {b}: the raster has {count} band(s)")));
                    }
                    bands = bands.iter().flat_map(|b| [2 * b - 1, 2 * b]).collect();
                }
            }
            let (lw, lh) = level_size(inner, overview)?;
            let window = match window {
                Some(ref w) => w.resolve_window(lw, lh).py()?,
                None => Window::full(lw, lh),
            };
            let options = WindowOptions { bands, overview };
            let ds = py.detach_result(|| inner.read_window_with_cancel(window, &options, cancel.as_ref())).py()?;
            let r = ds.raster;
            let count = if complex { r.bands / 2 } else { r.bands };
            let shape = if single { vec![r.rows, r.cols] } else { vec![count, r.rows, r.cols] };
            // Admit NumPy's result and known conversion buffers, which can be wider
            // than the component pixels returned by Rust's window reader.
            let wide_complex = complex && (double || r.data_type == DataType::F64);
            let working_size = if complex { if wide_complex { 16 } else { 8 } } else { r.data_type.size_bytes() };
            let working_name = if complex { if wide_complex { "complex128" } else { "complex64" } } else { r.data_type.as_str() };
            let itemsize = out_dtype.as_ref().map(|d| d.getattr("itemsize")?.extract::<usize>()).transpose()?.unwrap_or(working_size);
            let casts = match &out_dtype {
                Some(d) => dtype_name.as_deref() != Some(working_name) || !d.getattr("isnative")?.extract::<bool>()?,
                None => false,
            };
            let samples = count.checked_mul(r.rows).and_then(|n| n.checked_mul(r.cols));
            let native_bytes = samples.and_then(|n| n.checked_mul(working_size));
            let conversion_peak = if complex {
                r.data
                    .len()
                    .checked_mul(r.data_type.size_bytes())
                    .and_then(|raw| r.data.len().checked_mul(std::mem::size_of::<f64>()).and_then(|float| raw.checked_add(float)))
                    .and_then(|held| native_bytes.and_then(|output| held.checked_add(output)))
            } else {
                native_bytes
            };
            let cast_peak = if casts {
                native_bytes.and_then(|held| samples.and_then(|n| n.checked_mul(itemsize)).and_then(|output| held.checked_add(output)))
            } else {
                native_bytes
            };
            let bytes = conversion_peak
                .zip(cast_peak)
                .map(|(a, b)| a.max(b))
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(|| terrio::Error::ResourceLimit("a NumPy raster window exceeds the address space".into()))
                .py()?;
            if bytes > 1 << 24
                && let Some(most) = terrio::usable_memory()
                && bytes as u64 > most
            {
                return Err(terrio::Error::ResourceLimit(format!(
                    "a NumPy raster window working set requires {bytes} bytes, more than the {most} bytes of memory the process can use"
                )))
                .py();
            }
            let array =
                if complex { complex_to_numpy_as(py, r.data, r.rows * r.cols, &shape, double)? } else { to_numpy(py, r.data, &shape)? };
            match &out_dtype {
                Some(d) => {
                    let options = PyDict::new(py);
                    options.set_item("copy", false)?;
                    array.call_method("astype", (d,), Some(&options))
                }
                None => Ok(array),
            }
        })
    }

    /// Fetches the bytes of a window of a remote raster, or of one of its overviews, which the
    /// next read of it decodes without a request (as far as the raster's block cache holds them).
    #[pyo3(signature = (window, overview=None))]
    fn _prefetch_window(&mut self, py: Python<'_>, window: &Bound<'_, PyAny>, overview: Option<usize>) -> PyResult<()> {
        let window = parse_window(window, "window")?;
        let (width, height) = level_size(&self.inner, overview)?;
        let window = window.resolve_window(width, height).py()?;
        let options = WindowOptions { bands: Vec::new(), overview };
        py.detach_result(|| self.inner.prefetch_window(window, &options)).py()
    }

    /// Reads the pixels at some columns of some rows, as nearest-neighbour resampling picks them,
    /// from the blocks that hold them alone (GDAL's decimated read), when the format's reader can
    /// (Zarr).
    ///
    /// Args:
    ///     bands: The bands, numbered from 1 (empty for all).
    ///     cols: The column of each output column, in the level's pixels.
    ///     rows: The row of each output row.
    ///     overview: Read this overview (0 is the largest) instead of the full resolution.
    ///
    /// Returns:
    ///     numpy.ndarray | None: `(bands, len(rows), len(cols))` in the raster's own dtype, or
    ///     `None` when the reader reads the window spanning the pixels instead (other formats,
    ///     complex bands).
    ///
    /// Raises:
    ///     InvalidArgumentError: If a band, a pixel or the overview does not exist.
    #[pyo3(signature = (bands, cols, rows, overview=None))]
    fn read_sampled<'py>(
        &mut self,
        py: Python<'py>,
        bands: Vec<usize>,
        cols: Vec<usize>,
        rows: Vec<usize>,
        overview: Option<usize>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        if self.is_complex() {
            return Ok(None);
        }
        let options = WindowOptions { bands, overview };
        let inner = &mut self.inner;
        let data = py.detach_result(|| inner.read_sampled_with_cancel(&cols, &rows, &options, cancel.as_ref())).py()?;
        let count = if options.bands.is_empty() { self.inner.band_count() } else { options.bands.len() };
        data.map(|d| to_numpy(py, d, &[count, rows.len(), cols.len()])).transpose()
    }

    /// Reads a window into an output of another size, as GDAL's `RasterIO` reads it
    /// (`gdal_translate -outsize`, rasterio's `read(window=..., out_shape=..., resampling=...)`).
    ///
    /// The stored resolution is the overview `RasterIO` would choose (or the one `overview`
    /// names), so a small output of a large raster reads only an overview's blocks, and for a
    /// remote COG fetches only its tiles. Invalid pixels (masked out, nodata, or transparent in an
    /// alpha band) carry no weight in the kernels.
    ///
    /// Args:
    ///     size: The output `(width, height)`.
    ///     band: The band to read (an int, numbered from 1), a sequence of bands, or `None` for
    ///         all bands.
    ///     window: The source window `(col_off, row_off, width, height)` in full-resolution
    ///         pixels, possibly fractional, within the raster; `None` for the whole raster.
    ///     resampling: `"nearest"` (the default), `"bilinear"`, `"cubic"`, `"cubicspline"`,
    ///         `"lanczos"`, `"average"`, `"rms"` or `"mode"`.
    ///     overview: The stored resolution read, as `gdal_translate -ovr` takes it: `"AUTO"` (the
    ///         default, `RasterIO`'s choice), `"AUTO-n"`, `"NONE"` (full resolution) or an
    ///         overview number (0 is the largest). The window stays in full-resolution pixels.
    ///
    /// Returns:
    ///     numpy.ndarray: The pixels in the raster's own dtype, `(height, width)` when `band` is
    ///     an int, otherwise `(bands, height, width)`.
    ///
    /// Raises:
    ///     InvalidArgumentError: If a band does not exist, the output or the window is empty,
    ///         the window is not within the raster, or the method is not a known name.
    ///     UnsupportedError: If the method applies to warps only (`min`, `max`, `med`, `q1`,
    ///         `q3`, `sum`).
    #[pyo3(signature = (size, band=None, window=None, resampling="nearest", overview=None))]
    fn read_resampled<'py>(
        &mut self,
        py: Python<'py>,
        size: (usize, usize),
        band: Option<&Bound<'py, PyAny>>,
        window: Option<(f64, f64, f64, f64)>,
        resampling: &str,
        overview: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let (options, single) = self.resampled_options(size, band, window, resampling, overview)?;
        let complex = self.is_complex();
        let inner = &mut self.inner;
        let r = py.detach_result(|| inner.read_resampled_with_cancel(&options, cancel.as_ref())).py()?.raster;
        let bands = if complex { r.bands / 2 } else { r.bands };
        let shape = if single { vec![r.rows, r.cols] } else { vec![bands, r.rows, r.cols] };
        if complex {
            return complex_to_numpy(py, r.data, r.rows * r.cols, &shape);
        }
        to_numpy(py, r.data, &shape)
    }

    /// Reads the mask bands of the bands `read_resampled` reads, with the same arguments, as
    /// GDAL's `GetMaskBand()->RasterIO()` reads them.
    ///
    /// A per-dataset mask is resampled from its own overviews; a nodata value masks the pixels
    /// `read_resampled` reads that are that value; an alpha band is the other bands' mask; bands
    /// without one are all valid. Bands with a nodata value are read for their masks:
    /// `read_resampled_with_masks` reads pixels and masks without reading them twice.
    ///
    /// Args:
    ///     size: The output `(width, height)`.
    ///     band: The band (an int, numbered from 1), a sequence of bands, or `None` for all.
    ///     window: The source window, as for `read_resampled`.
    ///     resampling: The method, as for `read_resampled`.
    ///     overview: The stored resolution, as for `read_resampled`.
    ///
    /// Returns:
    ///     numpy.ndarray: uint8, 0 for invalid pixels and 255 for valid ones (or values between
    ///     where a kernel resampled the mask), `(height, width)` when `band` is an int, otherwise
    ///     `(bands, height, width)`.
    ///
    /// Raises:
    ///     InvalidArgumentError: As `read_resampled`.
    #[pyo3(signature = (size, band=None, window=None, resampling="nearest", overview=None))]
    fn read_resampled_masks<'py>(
        &mut self,
        py: Python<'py>,
        size: (usize, usize),
        band: Option<&Bound<'py, PyAny>>,
        window: Option<(f64, f64, f64, f64)>,
        resampling: &str,
        overview: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let (options, single) = self.resampled_options(size, band, window, resampling, overview)?;
        let complex = self.is_complex();
        let inner = &mut self.inner;
        let mut masks = py.detach_result(|| inner.read_resampled_masks_with_cancel(&options, cancel.as_ref())).py()?;
        let (w, h) = size;
        let plane = w * h;
        if complex {
            // A complex band's mask is its real part's.
            masks = masks.chunks(plane).step_by(2).flatten().copied().collect();
        }
        let bands = masks.len() / plane.max(1);
        let shape = if single { vec![h, w] } else { vec![bands, h, w] };
        to_numpy(py, RasterData::U8(masks), &shape)
    }

    /// Reads what `read_resampled` and `read_resampled_masks` read, at once: nodata masks are
    /// computed from the pixels read, rather than from a second read of their bands.
    ///
    /// Args:
    ///     size: The output `(width, height)`.
    ///     band: The band (an int, numbered from 1), a sequence of bands, or `None` for all.
    ///     window: The source window, as for `read_resampled`.
    ///     resampling: The method, as for `read_resampled`.
    ///     overview: The stored resolution, as for `read_resampled`.
    ///
    /// Returns:
    ///     tuple[numpy.ndarray, numpy.ndarray]: The pixels, as `read_resampled` returns them, and
    ///     the uint8 masks, as `read_resampled_masks` returns them.
    ///
    /// Raises:
    ///     InvalidArgumentError: As `read_resampled`.
    #[pyo3(signature = (size, band=None, window=None, resampling="nearest", overview=None))]
    fn read_resampled_with_masks<'py>(
        &mut self,
        py: Python<'py>,
        size: (usize, usize),
        band: Option<&Bound<'py, PyAny>>,
        window: Option<(f64, f64, f64, f64)>,
        resampling: &str,
        overview: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
        let cancel = crate::cancel::current_cancellation(py)?;
        if let Some(c) = &cancel {
            c.check().py()?;
        }
        let (options, single) = self.resampled_options(size, band, window, resampling, overview)?;
        let complex = self.is_complex();
        let inner = &mut self.inner;
        let (ds, mut masks) = py.detach_result(|| inner.read_resampled_with_masks_and_cancel(&options, cancel.as_ref())).py()?;
        let r = ds.raster;
        let plane = r.rows * r.cols;
        let bands = if complex { r.bands / 2 } else { r.bands };
        let shape = if single { vec![r.rows, r.cols] } else { vec![bands, r.rows, r.cols] };
        if complex {
            // A complex band's mask is its real part's.
            masks = masks.chunks(plane).step_by(2).flatten().copied().collect();
        }
        let masks = to_numpy(py, RasterData::U8(masks), &shape)?;
        let pixels = if complex { complex_to_numpy(py, r.data, plane, &shape)? } else { to_numpy(py, r.data, &shape)? };
        Ok((pixels, masks))
    }

    /// Whether the raster has a per-dataset mask (a GeoTIFF's internal mask, GDAL's
    /// `GMF_PER_DATASET`).
    #[getter]
    fn has_mask(&self) -> bool {
        self.inner.has_mask()
    }

    /// The block (tile or strip) size `(width, height)` reads are best aligned to, when the raster
    /// is read on demand.
    #[getter]
    fn block_size(&self) -> Option<(usize, usize)> {
        self.inner.block_size()
    }

    /// A TIFF block's file offset and byte count without decoding pixels.
    ///
    /// Args:
    ///     band: Band numbered from 1.
    ///     x: Block column numbered from 0.
    ///     y: Block row numbered from 0.
    ///     overview: Overview numbered from 0, or None for the base image.
    ///
    /// Returns:
    ///     tuple[int, int] | None: Offset and size, or None if absent.
    #[pyo3(signature = (band, x, y, overview=None))]
    fn _tiff_block_range(
        &mut self,
        py: Python<'_>,
        band: usize,
        x: usize,
        y: usize,
        overview: Option<usize>,
    ) -> PyResult<Option<(u64, u64)>> {
        if band == 0 || band > self.count() {
            return Ok(None);
        }
        let band = if self.is_complex() { (band - 1) * 2 + 1 } else { band };
        py.detach_result(|| self.inner.tiff_block_range(band, x, y, overview)).py()
    }

    /// Reads the per-dataset mask: 255 for valid pixels, 0 for invalid ones.
    ///
    /// Args:
    ///     window: The pixels to read, `(col_off, row_off, width, height)`, or `None` for the
    ///         whole image (of the overview, with `overview`).
    ///     overview: Read the mask of this overview (0 is the largest).
    ///
    /// Returns:
    ///     numpy.ndarray | None: A uint8 array `(rows, cols)`, or `None` without a mask.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the window or the overview does not exist.
    #[pyo3(signature = (window=None, overview=None))]
    fn read_mask<'py>(
        slf: &Bound<'py, Self>,
        window: Option<&Bound<'py, PyAny>>,
        overview: Option<usize>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let py = slf.py();
        if let Some(cancel) = crate::cancel::current_cancellation(py)? {
            cancel.check().py()?;
        }
        let window = window.map(|w| parse_window(w, "window")).transpose()?;
        Self::with_reader(slf, |inner| {
            let (lw, lh) = level_size(inner, overview)?;
            let window = match window {
                Some(ref w) => w.resolve_window(lw, lh).py()?,
                None => Window::full(lw, lh),
            };
            let mask = py.detach_result(|| inner.read_mask(window, overview)).py()?;
            mask.map(|m| to_numpy(py, RasterData::U8(m), &[window.height, window.width])).transpose()
        })
    }

    /// Internal metadata-only TIFF width policy, shared with native copies.
    #[staticmethod]
    #[pyo3(signature = (dtype, widths, nodata, compression, predictor, driver))]
    fn _inherited_sample_bits(
        dtype: &str,
        widths: Vec<Option<String>>,
        nodata: Vec<Option<f64>>,
        compression: Option<&str>,
        predictor: &str,
        driver: &str,
    ) -> Option<u16> {
        let data_type = match dtype {
            "uint8" => DataType::U8,
            "uint16" => DataType::U16,
            "uint32" => DataType::U32,
            _ => return None,
        };
        let widths: Vec<_> = widths.into_iter().map(|value| value.and_then(|value| value.parse().ok())).collect();
        let options = RasterWriteOptions {
            compression: compression.map(str::to_string),
            creation_options: vec![("PREDICTOR".into(), predictor.into())],
            ..Default::default()
        };
        options.inherited_sample_bits(RasterDriver::from_name(driver)?, data_type, &widths, &nodata)
    }

    /// Internal stored sample-width metadata, including a selected overview, without pixel I/O.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the overview index does not exist.
    #[pyo3(signature = (overview=None))]
    fn _sample_bits(&self, overview: Option<usize>) -> PyResult<Option<u16>> {
        if let Some(index) = overview {
            self.inner.overviews().get(index).ok_or_else(|| invalid(format!("no overview {index}")))?;
        }
        Ok(self.inner.level_sample_bits(overview))
    }

    /// Internal native TIFF IFD identity, without additional file reads (GDAL 3.13.3).
    fn _tiff_overview_ifd(&self, overview: usize) -> PyResult<Option<(bool, usize)>> {
        self.inner.overviews().get(overview).ok_or_else(|| invalid(format!("no overview {overview}")))?;
        Ok(self.inner.tiff_overview_ifd(overview))
    }

    /// Internal shared width policy for copies of a selected level and its descendants.
    #[pyo3(signature = (overview, dtype, inherited))]
    fn _copy_sample_bits_for_output(&self, overview: Option<usize>, dtype: &str, inherited: u16) -> PyResult<Option<u16>> {
        if let Some(index) = overview {
            self.inner.overviews().get(index).ok_or_else(|| invalid(format!("no overview {index}")))?;
        }
        let data_type = match dtype {
            "uint8" => DataType::U8,
            "uint16" => DataType::U16,
            "uint32" => DataType::U32,
            _ => return Ok(None),
        };
        Ok(self.inner.copy_sample_bits_for_output(overview, data_type, inherited))
    }

    /// Internal overview metadata from the native mask discovery, without reading pixels.
    fn _overview_has_mask(&self, overview: usize) -> PyResult<bool> {
        self.inner.overviews().get(overview).ok_or_else(|| invalid(format!("no overview {overview}")))?;
        Ok(self.inner.level_has_own_mask(overview))
    }

    /// Internal xarray metadata for a selected overview's own nodata values.
    fn _overview_nodata(&self, overview: usize) -> PyResult<Vec<Option<f64>>> {
        self.inner.overviews().get(overview).ok_or_else(|| invalid(format!("no overview {overview}")))?;
        let bands: Vec<usize> = (1..=self.inner.band_count()).collect();
        Ok(self.inner.level_band_nodata(&bands, Some(overview)))
    }

    /// Internal xarray mask read: only the selected level's own dataset mask, without
    /// sampling the full-resolution mask when an overview has none (GDAL 3.13.3).
    #[pyo3(signature = (window, overview=None))]
    fn _read_level_mask<'py>(
        slf: &Bound<'py, Self>,
        window: &Bound<'py, PyAny>,
        overview: Option<usize>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let py = slf.py();
        let window = parse_window(window, "window")?;
        Self::with_reader(slf, |inner| {
            let (lw, lh) = level_size(inner, overview)?;
            let window = window.resolve_window(lw, lh).py()?;
            let mask = py.detach_result(|| inner.read_level_mask(window, overview)).py()?;
            mask.map(|m| to_numpy(py, RasterData::U8(m), &[window.height, window.width])).transpose()
        })
    }

    /// Creates a raster from a NumPy array.
    ///
    /// Args:
    ///     array: A 2-D `(rows, cols)` or 3-D `(bands, rows, cols)` integer, float or complex
    ///         array (booleans are stored as uint8). Complex bands count once.
    ///     complex_dtype: Optional CInt16, CInt32, CFloat32 or CFloat64 output sample type for
    ///         complex input; complex_int16/complex_int32/complex64/complex128 are aliases.
    ///         Integer components are rounded and saturated as GDAL 3.13.3 does.
    ///     transform: The GDAL-style geotransform `(x_origin, pixel_width, row_rotation,
    ///         y_origin, column_rotation, pixel_height)`: north-up, rotated or south-up.
    ///     crs: The CRS: `"EPSG:4326"`, WKT or a PROJ string. `None` leaves it unknown.
    ///     nodata: The nodata value. `None` declares none. NaN in float data is a pixel value,
    ///         nodata only when `nodata` is NaN. A value the dtype cannot hold (for complex
    ///         input, the dtype of its parts) is left out with a `UserWarning`, and the raster
    ///         has no nodata value: integers are not clamped or rounded. So is, for an integer
    ///         dtype, an integer that a 64-bit float, as nodata is stored, cannot hold exactly
    ///         (the largest int64 and uint64 work).
    ///         On float32 the nearest float32 is declared: 0.1 becomes 0.10000000149011612.
    ///     metadata: Dataset metadata items: a mapping, or `(key, value)` pairs. GeoTIFFs store
    ///         them in the `GDAL_METADATA` tag.
    ///
    /// Returns:
    ///     Raster: The raster, in memory.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the array is not supported or the transform not invertible.
    ///     CRSError: If the CRS cannot be parsed.
    #[staticmethod]
    #[pyo3(signature = (array, transform, crs=None, nodata=None, metadata=None, *, complex_dtype=None, _keep_nodata=false))]
    #[allow(clippy::too_many_arguments)]
    fn from_array(
        array: &Bound<'_, PyUntypedArray>,
        transform: [f64; 6],
        crs: Option<&str>,
        nodata: Option<NodataArg>,
        metadata: Option<&Bound<'_, PyAny>>,
        complex_dtype: Option<&str>,
        // Private: `terrio.rio` and `terrio.xarray` preserve their dataset's nodata value as given,
        // without dropping unrepresentable values or rounding float32.
        _keep_nodata: bool,
    ) -> PyResult<Self> {
        let shape = array.shape().to_vec();
        let shape = match shape[..] {
            [r, c] => (1, r, c),
            [b, r, c] => (b, r, c),
            _ => return Err(invalid(format!("expected a 2-D or 3-D array, got {} dimensions", shape.len()))),
        };
        let data = || {
            let target = complex_dtype
                .map(|name| self::complex_dtype(name).ok_or_else(|| invalid(format!("unsupported complex sample type {name}"))))
                .transpose()?;
            raster_array_data(array, target)
        };
        raster_of(array.py(), shape, data, transform, crs, nodata, metadata, _keep_nodata)
    }

    /// Creates a raster from the pixels of a file of real samples, read whole, with the header
    /// given: `from_array` of them, without the array.
    #[staticmethod]
    fn _from_pixels_of(
        py: Python<'_>,
        path: &str,
        transform: [f64; 6],
        crs: Option<&str>,
        nodata: Option<NodataArg>,
        metadata: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let raster = py.detach_result(|| terrio::open_raster(path)).py()?.raster;
        raster_of(py, (raster.bands, raster.rows, raster.cols), || Ok((raster.data, false)), transform, crs, nodata, metadata, true)
    }

    /// Writes the raster to a file.
    ///
    /// Args:
    ///     path: The output path. Its extension tells the format unless `driver` is given.
    ///     driver: The format's short name, such as `"GTiff"`, `"COG"` or `"AAIGrid"`.
    ///     compress: GeoTIFF/COG compression: `"NONE"`, `"LZW"`, `"DEFLATE"`, `"PACKBITS"`,
    ///         `"JPEG"` or `"WEBP"`.
    ///     tile_size: Write GeoTIFF tiles of this size (COG tiles default to 512).
    ///     bigtiff: Write a BigTIFF.
    ///     options: Format-specific creation options, as GDAL names them, such as
    ///         `{"TILED": "YES", "BLOCKXSIZE": "256", "INTERLEAVE": "BAND"}` for GeoTIFF,
    ///         or `{"OVERVIEWS": "IGNORE_EXISTING"}` for a COG: a lazy raster (`open_raster(path,
    ///         lazy=True)`) of a GeoTIFF with overviews writes them to a COG as they are, as
    ///         GDAL's COG driver does with its default `OVERVIEWS=AUTO` (`FORCE_USE_EXISTING`
    ///         too; `IGNORE_EXISTING` computes new ones, `NONE` writes none, `OVERVIEW_COUNT`
    ///         keeps the first levels; a raster read whole has no overviews to copy),
    ///         `{"FORMAT": "ZARR_V3", "GEOREFERENCING_CONVENTION": "SPATIAL_PROJ"}` for Zarr, or
    ///         `{"FORMAT": "NC4", "COMPRESS": "DEFLATE", "ZLEVEL": "6"}` for netCDF-4.
    ///     band_metadata: Band metadata, one dictionary per band with any of the keys
    ///         `description`, `scale`, `offset`, `unit`, `color_interp` (a GDAL name such as
    ///         `"Red"`) and `items` (a mapping of metadata items). JPEG 2000 also accepts
    ///         `color_association` to retain a stored CDEF colour association when copying;
    ///         leave it unset when assigning new colour roles.
    ///     colormap: The color table of a single-band Byte or UInt16 GeoTIFF: `(r, g, b, a)`
    ///         entries from index 0.
    ///     overviews: GeoTIFF overviews to build, as decimation factors such as `[2, 4]`; or
    ///         GeoTIFF/COG overviews to write as they are, from the largest: `Raster`s or
    ///         `(rows, cols)` / `(bands, rows, cols)` arrays of the raster's bands and dtype, each
    ///         smaller than the level before it (`gdaladdo`'s `ceil(n / factor)` sizes qualify).
    ///         As GDAL's COG driver writes a source's existing overviews with `OVERVIEWS=AUTO`
    ///         or `FORCE_USE_EXISTING`; `OVERVIEWS=NONE` or `IGNORE_EXISTING` and an overview
    ///         resampling refuse them. Only their pixels are read.
    ///     overview_resampling: As GDAL names them: `"nearest"`, `"average"`, `"rms"`,
    ///         `"bilinear"`, `"cubic"`, `"cubicspline"`, `"lanczos"`, `"mode"` (and terrio's
    ///         `"min"` and `"max"` for GeoTIFF overviews). GeoTIFF overviews default to
    ///         `"nearest"`; COGs to GDAL's COG driver's `"cubic"` (`"nearest"` when paletted).
    ///         The `OVERVIEW_RESAMPLING` and `RESAMPLING` creation options come first.
    ///         terrio's `"area_matched"` (`"area_matched_mode"` for classes) builds GeoTIFF and
    ///         COG overviews that keep the valid area of a raster with nodata, and records the
    ///         area each level keeps in the band metadata items `OVERVIEW_AREA_RATIOS` and
    ///         `OVERVIEW_BASE_VALID_PIXELS`.
    ///     gcps: GeoTIFF ground control points, in the raster's CRS: `(pixel, line, x, y, z)`
    ///         tuples, written as tie points instead of the geotransform.
    ///     mask: A per-dataset validity mask, a 2-D uint8 array (0 for invalid pixels), written
    ///         as GDAL's internal GeoTIFF mask. If omitted, GeoTIFF/COG preserve the source mask.
    ///     rpc: The 92 rational polynomial coefficients of the GeoTIFF `RPCCoefficientTag`.
    ///     metadata: Dataset metadata items (GDAL's default domain) set over the raster's own, as
    ///         `gdal_translate -mo` sets them: a mapping, or `(key, value)` pairs. GeoTIFF and COG
    ///         store them in the `GDAL_METADATA` tag; other formats refuse them.
    ///
    /// Raises:
    ///     TerrioError: If the raster cannot be written.
    #[pyo3(signature = (
        path, driver=None, compress=None, tile_size=None, bigtiff=false, options=None, *,
        band_metadata=None, colormap=None, overviews=None, overview_resampling=None, gcps=None,
        mask=None, rpc=None, metadata=None
    ))]
    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        py: Python<'_>,
        path: &str,
        driver: Option<&str>,
        compress: Option<String>,
        tile_size: Option<u32>,
        bigtiff: bool,
        options: Option<std::collections::BTreeMap<String, String>>,
        band_metadata: Option<Vec<Bound<'_, PyDict>>>,
        colormap: Option<Vec<[u8; 4]>>,
        overviews: Option<Vec<Bound<'_, PyAny>>>,
        overview_resampling: Option<String>,
        gcps: Option<Vec<GcpTuple>>,
        mask: Option<numpy::PyReadonlyArray2<'_, u8>>,
        rpc: Option<Vec<f64>>,
        metadata: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let mut options_ = write_options(driver, compress, tile_size, bigtiff)?;
        options_.gcps = parse_gcps(gcps);
        options_.rpc = rpc.unwrap_or_default();
        if let Some(m) = mask {
            let shape = m.shape();
            if shape != [self.inner.height(), self.inner.width()] {
                return Err(invalid(format!(
                    "the mask is {}x{}, the raster {}x{}",
                    shape[0],
                    shape[1],
                    self.inner.height(),
                    self.inner.width()
                )));
            }
            options_.mask = Some(m.as_array().iter().copied().collect());
        }
        options_.creation_options = validated_creation_options(options)?;
        options_.band_metadata = band_metadata.unwrap_or_default().iter().map(parse_band_metadata).collect::<PyResult<_>>()?;
        options_.color_table = promote_band1_color_table(&mut options_.band_metadata, colormap.unwrap_or_default())?;
        let overviews = overviews.unwrap_or_default();
        let factors: Vec<Option<usize>> = overviews.iter().map(|o| o.extract::<usize>().ok()).collect();
        if factors.iter().all(Option::is_some) {
            options_.overviews = factors.into_iter().flatten().collect();
        } else if factors.iter().all(Option::is_none) {
            let complex = self.is_complex();
            let component = self.inner.data_type();
            options_.overview_data = overviews.iter().map(|o| overview_raster(o, complex, component)).collect::<PyResult<_>>()?;
        } else {
            return Err(invalid("overviews are all factors (ints) or all levels (Rasters or arrays)"));
        }
        options_.overview_resampling = overview_resampling;
        options_.metadata = metadata.map(string_pairs).transpose()?.unwrap_or_default();
        self.write_with_options(py, path, options_)
    }

    /// Encodes the raster in a file format, in memory, preserving its dataset mask for GeoTIFF/COG.
    ///
    /// Args:
    ///     filename: A file name whose extension tells the format, such as `"out.tif"`.
    ///     driver: The format's short name, overriding the extension.
    ///     compress: GeoTIFF/COG compression, as for `write`.
    ///     tile_size: GeoTIFF tile size, as for `write`.
    ///
    /// Returns:
    ///     bytes: The file's contents, as `write` writes them. A COG copies the overviews of its
    ///         GeoTIFF source; those of a masked source, or too large to hold in memory, are
    ///         computed, with a warning. Formats made of several files come as a zip archive.
    #[pyo3(signature = (filename="raster.tif", driver=None, compress=None, tile_size=None))]
    #[allow(clippy::wrong_self_convention)]
    fn to_bytes<'py>(
        &mut self,
        py: Python<'py>,
        filename: &str,
        driver: Option<&str>,
        compress: Option<String>,
        tile_size: Option<u32>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let mut options = write_options(driver, compress, tile_size, false)?;
        let bytes = with_warnings(py, || {
            // A COG from a GeoTIFF with overviews copies them, as `write` does.
            options = self.inner.with_copied_overviews(filename, &options)?;
            self.inner.prepare_output_mask(filename, &mut options, Window::full(self.inner.width(), self.inner.height()), None)?;
            self.with_dataset(|ds| terrio::memory::write_raster_bytes(ds, filename, &options))
        })?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Reads the whole raster, for `numpy.asarray(raster)`.
    ///
    /// Args:
    ///     dtype: The dtype to convert to, or `None` for the raster's own.
    ///     copy: Accepted for NumPy compatibility.
    ///
    /// Returns:
    ///     numpy.ndarray: The pixels, `(bands, rows, cols)`.
    #[pyo3(signature = (dtype=None, copy=None))]
    fn __array__<'py>(slf: &Bound<'py, Self>, dtype: Option<&Bound<'py, PyAny>>, copy: Option<bool>) -> PyResult<Bound<'py, PyAny>> {
        let _ = copy;
        Self::read(slf, None, None, None, dtype)
    }

    /// The raster as a PNG of up to 512 pixels a side, which notebooks display; `None` when it
    /// cannot be drawn (complex bands, say), so that the notebook falls back to the text form.
    fn _repr_png_(&mut self, py: Python<'_>) -> Option<Py<pyo3::types::PyBytes>> {
        let options = terrio::ops::render::RenderOptions { max_size: crate::render::NOTEBOOK_SIZE, ..Default::default() };
        let inner = &mut self.inner;
        let png = py.detach_result(|| terrio::ops::render::render_raster(inner, &options)?.to_png()).ok()?;
        Some(pyo3::types::PyBytes::new(py, &png).unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "<terrio.Raster {}x{}x{} {} crs={} driver={}{}>",
            self.inner.band_count(),
            self.inner.height(),
            self.inner.width(),
            self.dtype(),
            self.crs_ref().label(),
            self.driver(),
            if self.inner.is_lazy() { " lazy" } else { "" }
        )
    }
}

/// A supplied overview: a `Raster` (read whole), or a `(rows, cols)` or `(bands, rows, cols)`
/// array (complex dtypes as for `Raster.from_array`). Only its pixels are written, so an array
/// needs no georeferencing. A level's bands are complex exactly when the raster's are (`complex`):
/// each complex band is two component bands, so a level of the other kind can match their count
/// and type and would otherwise be written as the wrong samples.
fn overview_raster(obj: &Bound<'_, PyAny>, complex: bool, component: DataType) -> PyResult<std::sync::Arc<terrio::Raster>> {
    let kind = |c: bool| if c { "complex" } else { "real" };
    let check = |level: bool| {
        if level == complex {
            Ok(())
        } else {
            Err(invalid(format!("an overview's bands are {}, the raster's {}", kind(level), kind(complex))))
        }
    };
    if let Ok(r) = obj.cast::<PyRaster>() {
        // `write` already holds this raster's borrow when it is its own overview.
        let mut r = r.try_borrow_mut().map_err(|_| invalid("a raster cannot be its own overview"))?;
        let (raster, level) = r.with_dataset(|ds| Ok((ds.raster.clone(), ds.complex))).py()?;
        check(level)?;
        return Ok(std::sync::Arc::new(raster));
    }
    let array = obj.cast::<PyUntypedArray>().map_err(|_| invalid("an overview is a Raster or a NumPy array (or every one a factor)"))?;
    let (bands, rows, cols) = match array.shape()[..] {
        [r, c] => (1, r, c),
        [b, r, c] => (b, r, c),
        _ => return Err(invalid("an overview array is 2-D (rows, cols) or 3-D (bands, rows, cols)")),
    };
    let (data, level) = raster_array_data(array, complex.then_some(component))?;
    check(level)?;
    let cfg =
        terrio::RasterConfig { cols, rows, bands: bands * if level { 2 } else { 1 }, data_type: data.data_type(), ..Default::default() };
    Ok(std::sync::Arc::new(terrio::raster_from_data(cfg, data).py()?))
}

/// A GCP as Python gives it: `(pixel, line, x, y, z)`.
pub(crate) type GcpTuple = (f64, f64, f64, f64, f64);

/// GCPs from `(pixel, line, x, y, z)` tuples.
pub(crate) fn parse_gcps(gcps: Option<Vec<GcpTuple>>) -> Vec<terrio::Gcp> {
    gcps.unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, (pixel, line, x, y, z))| terrio::Gcp { id: (i + 1).to_string(), info: String::new(), pixel, line, x, y, z })
        .collect()
}

/// Raster write options from Python arguments.
pub(crate) fn write_options(
    driver: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
) -> PyResult<RasterWriteOptions> {
    let driver = driver.map(|d| RasterDriver::from_name(d).ok_or_else(|| invalid(format!("unknown raster format '{d}'")))).transpose()?;
    Ok(RasterWriteOptions { driver, compression: compress, tile_size, bigtiff, ..Default::default() })
}

/// Output options shared by operations that write a raster destination.
pub(crate) fn write_options_with_creation(
    driver: Option<&str>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    creation_options: Option<std::collections::BTreeMap<String, String>>,
) -> PyResult<RasterWriteOptions> {
    let mut options = write_options(driver, compress, tile_size, bigtiff)?;
    options.creation_options = validated_creation_options(creation_options)?;
    Ok(options)
}

/// Raster creation-option mappings have case-insensitive, unambiguous names across writers.
pub(crate) fn validated_creation_options(mapping: Option<std::collections::BTreeMap<String, String>>) -> PyResult<Vec<(String, String)>> {
    let mut keys = std::collections::HashSet::new();
    let mut options = Vec::new();
    for (key, value) in mapping.unwrap_or_default() {
        if !keys.insert(key.to_ascii_uppercase()) {
            return Err(invalid(format!("duplicate creation option '{key}' (names are case-insensitive)")));
        }
        options.push((key, value));
    }
    Ok(options)
}

/// `(key, value)` string pairs from a mapping or a sequence of pairs, in order.
pub(crate) fn string_pairs(obj: &Bound<'_, PyAny>) -> PyResult<Vec<(String, String)>> {
    let items = if obj.hasattr("items")? { obj.call_method0("items")? } else { obj.clone() };
    let mut out = Vec::new();
    for item in items.try_iter()? {
        let (k, v): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item?.extract()?;
        out.push((k.str()?.to_string(), v.str()?.to_string()));
    }
    Ok(out)
}

fn rat_to_py<'py>(py: Python<'py>, rat: &terrio::RasterAttributeTable) -> PyResult<Bound<'py, PyAny>> {
    let text = serde_json::to_string(rat).map_err(|e| invalid(e.to_string()))?;
    py.import("json")?.call_method1("loads", (text,))
}

fn parse_rat_dict(d: &Bound<'_, PyDict>) -> PyResult<terrio::RasterAttributeTable> {
    let get = |key: &str| -> PyResult<Option<Bound<'_, PyAny>>> { Ok(d.get_item(key)?.filter(|v| !v.is_none())) };
    let table_type = match get("tableType")?.map(|v| v.extract::<String>()).transpose()? {
        Some(s) => terrio::RatTableType::from_str_name(&s)
            .ok_or_else(|| invalid(format!("unknown RAT tableType '{s}' (expected 'thematic' or 'athematic')")))?,
        None => terrio::RatTableType::Thematic,
    };
    let linear_binning =
        match (get("row0Min")?.map(|v| v.extract::<f64>()).transpose()?, get("binSize")?.map(|v| v.extract::<f64>()).transpose()?) {
            (Some(row0_min), Some(bin_size)) => Some(terrio::RatLinearBinning { row0_min, bin_size }),
            (None, None) => None,
            _ => return Err(invalid("RAT linear binning requires both 'row0Min' and 'binSize'")),
        };
    let mut columns = Vec::new();
    if let Some(fields) = get("fieldDefn")? {
        for item in fields.try_iter()? {
            let f = item?;
            let f = f.cast::<PyDict>()?;
            let name: String = f.get_item("name")?.ok_or_else(|| invalid("RAT fieldDefn missing 'name'"))?.extract()?;
            let type_any = f.get_item("type")?.ok_or_else(|| invalid("RAT fieldDefn missing 'type'"))?;
            let field_type = if let Ok(code) = type_any.extract::<u32>() {
                terrio::RatFieldType::from_code(code).ok_or_else(|| invalid(format!("unknown RAT field type {code}")))?
            } else {
                let s: String = type_any.extract()?;
                terrio::RatFieldType::from_str_name(&s).ok_or_else(|| invalid(format!("unknown RAT field type '{s}'")))?
            };
            let usage = match f.get_item("usage")? {
                None => terrio::RatFieldUsage::Generic,
                Some(u) if u.is_none() => terrio::RatFieldUsage::Generic,
                Some(u) => {
                    if let Ok(code) = u.extract::<u32>() {
                        terrio::RatFieldUsage::from_code(code).ok_or_else(|| invalid(format!("unknown RAT field usage {code}")))?
                    } else {
                        let s: String = u.extract()?;
                        terrio::RatFieldUsage::from_str_name(&s).ok_or_else(|| invalid(format!("unknown RAT field usage '{s}'")))?
                    }
                }
            };
            columns.push(terrio::RatColumn { name, field_type, usage });
        }
    }
    let mut rows = Vec::new();
    if let Some(row_list) = get("row")? {
        for item in row_list.try_iter()? {
            let r = item?;
            let r = r.cast::<PyDict>()?;
            let f = r.get_item("f")?.ok_or_else(|| invalid("RAT row missing 'f'"))?;
            let vals: Vec<Bound<'_, PyAny>> = f.try_iter()?.collect::<PyResult<_>>()?;
            let mut row = Vec::with_capacity(columns.len());
            for (i, col) in columns.iter().enumerate() {
                let cell = match vals.get(i) {
                    None => col.field_type.default_value(),
                    Some(v) => match col.field_type {
                        terrio::RatFieldType::Integer => terrio::RatValue::Integer(v.extract()?),
                        terrio::RatFieldType::Real => terrio::RatValue::Real(match v.extract::<String>() {
                            Ok(s) => match s.as_str() {
                                "NaN" => f64::NAN,
                                "Infinity" => f64::INFINITY,
                                "-Infinity" => f64::NEG_INFINITY,
                                _ => return Err(invalid(format!("invalid RAT real value '{s}'"))),
                            },
                            Err(_) => v.extract()?,
                        }),
                        terrio::RatFieldType::String => terrio::RatValue::String(if v.is_none() { String::new() } else { v.extract()? }),
                        terrio::RatFieldType::Boolean => terrio::RatValue::Boolean(v.extract()?),
                        terrio::RatFieldType::DateTime => terrio::RatValue::DateTime(if v.is_none() { None } else { Some(v.extract()?) }),
                        terrio::RatFieldType::WkbGeometry => {
                            terrio::RatValue::WkbGeometry(if v.is_none() { None } else { Some(v.extract()?) })
                        }
                    },
                };
                row.push(cell);
            }
            rows.push(row);
        }
    }
    Ok(terrio::RasterAttributeTable { table_type, linear_binning, columns, rows })
}

/// Promotes a band-1 `color_table` supplied via `band_metadata[0]` into the canonical
/// `RasterWriteOptions::color_table`, rejecting conflicting definitions when `colormap` is also
/// provided.
pub(crate) fn promote_band1_color_table(
    band_metadata: &mut [terrio::BandMetadata],
    mut color_table: Vec<[u8; 4]>,
) -> PyResult<Vec<[u8; 4]>> {
    if let Some(first) = band_metadata.first_mut()
        && !first.color_table.is_empty()
    {
        let meta_ct = std::mem::take(&mut first.color_table);
        if color_table.is_empty() {
            color_table = meta_ct;
        } else if color_table != meta_ct {
            return Err(invalid("conflicting color_table in colormap and band_metadata[0]"));
        }
    }
    Ok(color_table)
}

/// A band's metadata from a dictionary with the keys `description`, `scale`, `offset`, `unit`,
/// `color_interp`, `color_association`, `items`, `color_table`, `categories`, and `rat`.
pub(crate) fn parse_band_metadata(d: &Bound<'_, PyDict>) -> PyResult<terrio::BandMetadata> {
    let get = |key: &str| -> PyResult<Option<Bound<'_, PyAny>>> { Ok(d.get_item(key)?.filter(|v| !v.is_none())) };
    for key in d.keys() {
        let key: String = key.extract()?;
        if !matches!(
            key.as_str(),
            "description"
                | "scale"
                | "offset"
                | "unit"
                | "color_interp"
                | "color_association"
                | "items"
                | "color_table"
                | "categories"
                | "rat"
        ) {
            return Err(invalid(format!("unknown band metadata key '{key}'")));
        }
    }
    let color_table = get("color_table")?
        .map(|v| -> PyResult<Vec<[u8; 4]>> {
            let entries: Vec<(u8, u8, u8, u8)> = v.extract()?;
            Ok(entries.into_iter().map(|(r, g, b, a)| [r, g, b, a]).collect())
        })
        .transpose()?
        .unwrap_or_default();
    Ok(terrio::BandMetadata {
        description: get("description")?.map(|v| v.extract()).transpose()?,
        scale: get("scale")?.map(|v| v.extract()).transpose()?,
        offset: get("offset")?.map(|v| v.extract()).transpose()?,
        unit: get("unit")?.map(|v| v.extract()).transpose()?,
        color_interp: get("color_interp")?.map(|v| v.extract()).transpose()?,
        color_association: get("color_association")?.map(|v| v.extract()).transpose()?,
        items: get("items")?.map(|v| string_pairs(&v)).transpose()?.unwrap_or_default(),
        color_table,
        categories: get("categories")?.map(|v| v.extract()).transpose()?.unwrap_or_default(),
        rat: get("rat")?.map(|v| parse_rat_dict(v.cast::<PyDict>()?)).transpose()?,
    })
}

/// A GeoTIFF written a few rows at a time, without the whole raster in memory: rows of blocks are
/// compressed and written as soon as they are complete, the image directory at the end. The
/// lossless compressions, tiles or strips, interleaving, georeferencing (rotated or by GCPs),
/// metadata, color tables, RPCs and an internal mask are written as `Raster.write` writes them;
/// overviews and COGs, which need the whole raster, are not.
///
/// Args:
///     path: The output path.
///     width: The number of columns.
///     height: The number of rows.
///     count: The number of bands.
///     dtype: The NumPy data type name, such as `"uint16"`.
///     transform: The GDAL-style geotransform (north-up, rotated or south-up).
///     crs: The CRS, or `None`.
///     nodata: The nodata value, or `None`.
///     metadata: Dataset metadata items.
///     compress: `"NONE"`, `"LZW"`, `"DEFLATE"`, `"ZSTD"` or `"PACKBITS"`.
///     tile_size: Tiles of this size (else strips).
///     bigtiff: Write a BigTIFF (by default, when the file may exceed 4 GB).
///     options: GDAL creation options (`TILED`, `BLOCKXSIZE`, `BLOCKYSIZE`, `INTERLEAVE`,
///         `PHOTOMETRIC`, `ALPHA`, `PREDICTOR`, `GEOREFERENCED`).
///     band_metadata: One dictionary per band, as for `Raster.write`.
///     colormap: A color table, as for `Raster.write`.
///     gcps: Ground control points `(pixel, line, x, y, z)`, written instead of the transform.
///     rpc: The 92 RPC coefficients.
///     mask: Write an internal mask, whose rows `write` then takes too.
///
/// Raises:
///     TerrioError: If the options are not supported or the file cannot be created.
#[pyclass(module = "terrio", name = "GeoTiffWriter")]
pub struct PyGeoTiffWriter {
    inner: Option<terrio::GeoTiffWriter>,
    width: usize,
    height: usize,
    count: usize,
    data_type: DataType,
    complex: bool,
}

/// The header and options of a [`PyGeoTiffWriter`], from the arguments of its constructor.
#[allow(clippy::too_many_arguments)]
fn writer_header(
    (width, height, count): (usize, usize, usize),
    (data_type, complex): (DataType, bool),
    transform: [f64; 6],
    crs: Option<&str>,
    nodata: Option<f64>,
    metadata: Option<&Bound<'_, PyAny>>,
    compress: Option<String>,
    tile_size: Option<u32>,
    bigtiff: bool,
    options: Option<std::collections::BTreeMap<String, String>>,
    band_metadata: Option<Vec<Bound<'_, PyDict>>>,
    colormap: Option<Vec<[u8; 4]>>,
    gcps: Option<Vec<GcpTuple>>,
    rpc: Option<Vec<f64>>,
    mask: bool,
) -> PyResult<(RasterDataset, terrio::RasterWriteOptions)> {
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
    raster.bands =
        count.checked_mul(if complex { 2 } else { 1 }).ok_or_else(|| pyo3::exceptions::PyValueError::new_err("band count overflows"))?;
    raster.data = RasterData::new_filled(data_type, 0, 0.0);
    let mut header = RasterDataset::new(raster, nodata.is_some());
    header.complex = complex;
    header.set_geo_transform(transform);
    let mut o = write_options(Some("GTiff"), compress, tile_size, bigtiff)?;
    o.creation_options = validated_creation_options(options)?;
    o.band_metadata = band_metadata.unwrap_or_default().iter().map(parse_band_metadata).collect::<PyResult<_>>()?;
    o.color_table = promote_band1_color_table(&mut o.band_metadata, colormap.unwrap_or_default())?;
    o.gcps = parse_gcps(gcps);
    o.rpc = rpc.unwrap_or_default();
    if mask {
        o.mask = Some(Vec::new());
    }
    Ok((header, o))
}

#[pymethods]
impl PyGeoTiffWriter {
    #[new]
    #[pyo3(signature = (
        path, width, height, count, dtype, transform, crs=None, nodata=None, metadata=None, *,
        compress=None, tile_size=None, bigtiff=false, options=None, band_metadata=None, colormap=None,
        gcps=None, rpc=None, mask=false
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
        tile_size: Option<u32>,
        bigtiff: bool,
        options: Option<std::collections::BTreeMap<String, String>>,
        band_metadata: Option<Vec<Bound<'_, PyDict>>>,
        colormap: Option<Vec<[u8; 4]>>,
        gcps: Option<Vec<GcpTuple>>,
        rpc: Option<Vec<f64>>,
        mask: bool,
    ) -> PyResult<Self> {
        if width == 0 || height == 0 || count == 0 {
            return Err(invalid("the raster is empty"));
        }
        let (data_type, complex) = storage_type(dtype)?;
        let (header, o) = writer_header(
            (width, height, count),
            (data_type, complex),
            transform,
            crs,
            nodata,
            metadata,
            compress,
            tile_size,
            bigtiff,
            options,
            band_metadata,
            colormap,
            gcps,
            rpc,
            mask,
        )?;
        let inner = crate::with_warnings(py, || terrio::GeoTiffWriter::create(path, &header, &o))?;
        Ok(Self { inner: Some(inner), width, height, count, data_type, complex })
    }

    /// The number of rows written so far.
    #[getter]
    fn rows_written(&self) -> usize {
        self.inner.as_ref().map_or(0, |w| w.rows_written())
    }

    /// The block dimensions `(block_rows, block_cols)` of the output file.
    #[getter]
    fn block_shape(&self) -> PyResult<(usize, usize)> {
        let w = self.inner.as_ref().ok_or_else(|| invalid("the writer is closed"))?;
        Ok(w.block_shape())
    }

    /// The number of TIFF planes (`1` for pixel-interleaved or single-band; `count` for planar).
    #[getter]
    fn planes(&self) -> PyResult<usize> {
        let w = self.inner.as_ref().ok_or_else(|| invalid("the writer is closed"))?;
        Ok(w.planes())
    }

    /// Appends `rows` full rows filled with the writer's nodata value (or 0), without
    /// materializing samples for complete block rows. For complex outputs, both real and
    /// imaginary components receive the fill value, matching how left-out (`SPARSE_OK`) complex
    /// blocks read back.
    ///
    /// Args:
    ///     rows: Number of fill rows to append.
    ///     mask: Optional `(rows, width)` uint8 mask when the writer has an internal mask.
    #[pyo3(signature = (rows, mask=None))]
    fn write_fill(&mut self, py: Python<'_>, rows: usize, mask: Option<numpy::PyReadonlyArray2<'_, u8>>) -> PyResult<()> {
        let w = self.inner.as_mut().ok_or_else(|| invalid("the writer is closed"))?;
        let mask = mask_rows(mask, rows, self.width)?;
        with_warnings(py, || w.write_fill_rows(rows, mask.as_deref()))
    }

    /// Writes one complete block row from only its populated blocks `(plane, block_col, array)`,
    /// treating every other block in the row as fill (nodata, or 0; for complex outputs, both
    /// real and imaginary components receive the fill value, matching `SPARSE_OK` read-back).
    ///
    /// Args:
    ///     blocks: Sequence of `(plane, block_col, array)` tuples for populated blocks in the
    ///         current block row.
    ///     mask: Optional `(rows, width)` uint8 mask for this block row (fewer rows than
    ///         `block_rows` for the last, partial row) when the writer has an internal mask.
    #[pyo3(signature = (blocks, mask=None))]
    fn write_block_row(
        &mut self,
        py: Python<'_>,
        blocks: Vec<(usize, usize, Bound<'_, PyUntypedArray>)>,
        mask: Option<numpy::PyReadonlyArray2<'_, u8>>,
    ) -> PyResult<()> {
        let w = self.inner.as_mut().ok_or_else(|| invalid("the writer is closed"))?;
        if w.rows_written() >= self.height {
            return Err(invalid(format!("{} rows past the raster's {}", w.rows_written() + 1, self.height)));
        }
        let planes = w.planes();
        let expected_bands = if planes > 1 { 1 } else { self.count };
        let (block_rows, block_cols) = w.block_shape();
        let across = self.width.div_ceil(block_cols);
        let expected_rows = block_rows.min(self.height - w.rows_written());
        // Validate all block coordinates, uniqueness, and shapes before copying any pixel arrays.
        let mut seen = std::collections::HashSet::with_capacity(blocks.len());
        for &(plane, col, ref array) in &blocks {
            if plane >= planes {
                return Err(invalid(format!("plane {plane} out of range (expected < {planes})")));
            }
            if col >= across {
                return Err(invalid(format!("block column {col} out of range (expected < {across})")));
            }
            if !seen.insert((plane, col)) {
                return Err(invalid(format!("duplicate block (plane {plane}, col {col})")));
            }
            let shape = array.shape().to_vec();
            let (bands, rows, cols) = match shape[..] {
                [r, c] => (1, r, c),
                [b, r, c] => (b, r, c),
                _ => return Err(invalid("expected a 2-D or 3-D array for each block")),
            };
            if bands != expected_bands {
                return Err(invalid(format!("expected {expected_bands} band(s) per block, got {bands}")));
            }
            let expected_cols = block_cols.min(self.width - col * block_cols);
            if rows != expected_rows || cols != expected_cols {
                return Err(invalid(format!(
                    "block (plane {plane}, col {col}) has shape ({rows}, {cols}), expected ({expected_rows}, {expected_cols})"
                )));
            }
        }
        let mut parsed = Vec::with_capacity(blocks.len());
        for (plane, col, array) in blocks {
            let (data, complex) = raster_array_data(&array, self.complex.then_some(self.data_type))?;
            if complex != self.complex || data.data_type() != self.data_type {
                return Err(invalid("a block array's dtype is not the writer's"));
            }
            parsed.push((plane, col, data));
        }
        let mask = mask_rows(mask, expected_rows, self.width)?;
        with_warnings(py, || w.write_block_row(&parsed, mask.as_deref()))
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
        write_rows(py, w, array, mask, (self.count, self.width), (self.data_type, self.complex))
    }

    /// Writes the directory and closes the file.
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

    /// Replaces what the constructor was given but the size, data type and path, for a header
    /// known once pixels are written. With `mask`, the mask of the rows written follows, given to
    /// `_write_late_mask`, when the writer was created without one.
    #[pyo3(signature = (
        transform, crs=None, nodata=None, metadata=None, *, compress=None, options=None, band_metadata=None,
        colormap=None, gcps=None, rpc=None, mask=false
    ))]
    #[allow(clippy::too_many_arguments)]
    fn _replace_header(
        &mut self,
        py: Python<'_>,
        transform: [f64; 6],
        crs: Option<&str>,
        nodata: Option<f64>,
        metadata: Option<&Bound<'_, PyAny>>,
        compress: Option<String>,
        options: Option<std::collections::BTreeMap<String, String>>,
        band_metadata: Option<Vec<Bound<'_, PyDict>>>,
        colormap: Option<Vec<[u8; 4]>>,
        gcps: Option<Vec<GcpTuple>>,
        rpc: Option<Vec<f64>>,
        mask: bool,
    ) -> PyResult<()> {
        let w = self.inner.as_mut().ok_or_else(|| invalid("the writer is closed"))?;
        let (header, o) = writer_header(
            (self.width, self.height, self.count),
            (self.data_type, self.complex),
            transform,
            crs,
            nodata,
            metadata,
            compress,
            None,
            false,
            options,
            band_metadata,
            colormap,
            gcps,
            rpc,
            mask,
        )?;
        with_warnings(py, || w.replace_header(&header, &o))
    }

    /// Appends the mask of rows written before `_replace_header` asked for one, from the top, whole
    /// rows of blocks at a time.
    fn _write_late_mask(&mut self, py: Python<'_>, mask: numpy::PyReadonlyArray2<'_, u8>) -> PyResult<()> {
        let w = self.inner.as_mut().ok_or_else(|| invalid("the writer is closed"))?;
        let rows = mask.shape()[0];
        let mask = mask_rows(Some(mask), rows, self.width)?.unwrap_or_default();
        with_warnings(py, || w.write_late_mask(&mask))
    }

    /// Closes the file with the rows written so far, to read them back.
    fn _finish_incomplete(&mut self, py: Python<'_>) -> PyResult<()> {
        self.inner.take().map_or(Ok(()), |w| with_warnings(py, || w.finish_incomplete()))
    }
}
