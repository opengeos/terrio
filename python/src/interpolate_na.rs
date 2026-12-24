//! `interpolate_na` of `terrio.xarray`, on plain arrays.

use crate::{Detach, PyResultExt, invalid, with_warnings};
use numpy::{PyArray1, PyArray2, PyArrayMethods, PyReadonlyArray1, PyReadonlyArray2, PyUntypedArrayMethods, ToPyArray};
use pyo3::prelude::*;
use terrio::ops::interpolate_na::{ScatteredMethod, interpolate, nearest_valid};

/// Registers the functions in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(_nearest_valid, m)?)?;
    m.add_function(wrap_pyfunction!(_interpolate_na, m)?)?;
    Ok(())
}

/// An array's items in order, also when they are not contiguous (coordinates of a sliced or a
/// reversed array).
fn items(array: &PyReadonlyArray1<'_, f64>) -> Vec<f64> {
    array.as_array().iter().copied().collect()
}

/// The index, in the flattened array, of the nearest valid pixel of each pixel.
///
/// Args:
///     valid: Which pixels are valid, a row per `y` and a column per `x`.
///     x: The columns' coordinates.
///     y: The rows' coordinates.
#[pyfunction]
fn _nearest_valid<'py>(
    py: Python<'py>,
    valid: PyReadonlyArray2<'py, bool>,
    x: PyReadonlyArray1<'py, f64>,
    y: PyReadonlyArray1<'py, f64>,
) -> PyResult<Bound<'py, PyArray1<i64>>> {
    let (valid, x, y) = (valid.as_array().iter().copied().collect::<Vec<_>>(), items(&x), items(&y));
    let indices = py.detach_result(move || Ok(nearest_valid(&valid, &x, &y)?.into_iter().map(|i| i as i64).collect::<Vec<_>>())).py()?;
    Ok(PyArray1::from_vec(py, indices))
}

/// The values, with the pixels that are not valid interpolated from the others.
///
/// Args:
///     values: The values.
///     valid: Which are valid, a row per `y` and a column per `x`.
///     x: The columns' coordinates.
///     y: The rows' coordinates.
///     method: `"linear"` or `"cubic"`.
///     fill: The value outside the convex hull of the valid pixels.
#[pyfunction]
fn _interpolate_na<'py>(
    py: Python<'py>,
    values: PyReadonlyArray2<'py, f64>,
    valid: PyReadonlyArray2<'py, bool>,
    x: PyReadonlyArray1<'py, f64>,
    y: PyReadonlyArray1<'py, f64>,
    method: &str,
    fill: f64,
) -> PyResult<Bound<'py, PyArray2<f64>>> {
    let method = match method {
        "linear" => ScatteredMethod::Linear,
        "cubic" => ScatteredMethod::Cubic,
        _ => return Err(invalid("method is 'nearest', 'linear' or 'cubic'")),
    };
    let shape = [values.shape()[0], values.shape()[1]];
    let mut out: Vec<f64> = values.as_array().iter().copied().collect();
    let (valid, x, y) = (valid.as_array().iter().copied().collect::<Vec<_>>(), items(&x), items(&y));
    let out = with_warnings(py, move || {
        interpolate(&mut out, &valid, &x, &y, method, Some(fill))?;
        Ok(out)
    })?;
    out.to_pyarray(py).reshape(shape)
}
