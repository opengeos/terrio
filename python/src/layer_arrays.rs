//! Layers from NumPy arrays: `Layer.from_arrays`.

use crate::{Detach, PyResultExt, invalid};
use numpy::{PyArray1, PyArrayDescrMethods, PyArrayMethods, PyUntypedArray, PyUntypedArrayMethods};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};
use terrio::vector::ragged::geometries_from_ragged;
use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer};

/// `values` as a NumPy array whose dtype is of one of the `kinds`.
fn array<'py>(values: &Bound<'py, PyAny>, what: &str, kinds: &str) -> PyResult<Bound<'py, PyUntypedArray>> {
    let np = values.py().import("numpy")?;
    if np.getattr("ma")?.call_method1("is_masked", (values,))?.extract::<bool>()? {
        return Err(invalid(format!("{what} have masked values")));
    }
    let array = np.call_method1("asarray", (values,))?.cast_into::<PyUntypedArray>()?;
    let kind = array.dtype().kind();
    // NumPy infers float for an empty list of offsets. Its length is checked separately.
    let empty_sequence = kind == b'f' && array.shape().contains(&0) && values.cast::<PyUntypedArray>().is_err();
    if !kinds.as_bytes().contains(&kind) && !empty_sequence {
        return Err(invalid(format!("{what} are an array of {}", array.dtype())));
    }
    Ok(array)
}

/// The values of an array, row after row, as `T`, which `dtype` names.
fn flat<T: numpy::Element + Clone>(array: &Bound<'_, PyAny>, dtype: &str) -> PyResult<Vec<T>> {
    let np = array.py().import("numpy")?;
    let flat = np.call_method1("ascontiguousarray", (array, dtype))?.call_method1("reshape", (-1,))?;
    Ok(flat.cast::<PyArray1<T>>()?.to_vec()?)
}

/// One level of offsets.
fn level(offsets: &Bound<'_, PyAny>) -> PyResult<Vec<usize>> {
    let array = array(offsets, "offsets", "iu")?;
    if array.ndim() != 1 {
        return Err(invalid(format!("offsets have {} dimensions: give one array, or a tuple of them", array.ndim())));
    }
    let values: Vec<i64> = flat(&array, "int64")?;
    values.into_iter().map(|v| usize::try_from(v).map_err(|_| invalid(format!("offset {v} is out of range")))).collect()
}

/// The levels of offsets: those given, or parts of `corners` vertices.
fn levels(offsets: Option<&Bound<'_, PyAny>>, corners: Option<(usize, usize)>) -> PyResult<Vec<Vec<usize>>> {
    match (offsets, corners) {
        (Some(_), Some(_)) => Err(invalid("coordinates of shape (n, k, 2) or (n, k, 3) take no offsets")),
        (None, Some((n, k))) => Ok(vec![(0..=n).map(|i| i * k).collect()]),
        (None, None) => Ok(Vec::new()),
        (Some(offsets), None) => match offsets.cast::<PyTuple>() {
            // A tuple of integers is one level, as a list of them is.
            Ok(arrays) if arrays.iter().all(|a| a.len().is_ok()) => arrays.iter().map(|a| level(&a)).collect(),
            _ => Ok(vec![level(offsets)?]),
        },
    }
}

/// A field of `n` values and its type.
fn field(name: &str, values: &Bound<'_, PyAny>, n: usize) -> PyResult<(FieldType, Vec<FieldValue>)> {
    let np = values.py().import("numpy")?;
    let ma = np.getattr("ma")?;
    let masked = ma.call_method1("is_masked", (values,))?.extract::<bool>()?;
    let data = if masked { ma.call_method1("getdata", (values,))? } else { values.clone() };
    let array = array(&data, &format!("the values of field '{name}'"), "biufUTO")?;
    if array.shape() != [n] {
        return Err(invalid(format!("field '{name}' has shape {:?}: give one value for each of the {n} geometries", array.shape())));
    }
    // Convert only visible values. A masked entry need not contain a valid value for the field.
    let visible = masked
        .then(|| {
            let mask = ma.call_method1("getmaskarray", (values,))?;
            np.call_method1("logical_not", (mask,))
        })
        .transpose()?;
    let selected = visible.as_ref().map(|visible| array.get_item(visible)).transpose()?;
    let payload = selected.as_ref().unwrap_or(array.as_any());
    let kind = array.dtype().kind();
    let (field_type, values) = match kind {
        b'b' => (FieldType::Boolean, flat::<bool>(payload, "bool")?.into_iter().map(FieldValue::Boolean).collect()),
        b'u' => {
            let whole =
                |v: u64| i64::try_from(v).map(FieldValue::Integer).map_err(|_| invalid(format!("field '{name}': {v} exceeds int64")));
            (FieldType::Integer, flat::<u64>(payload, "uint64")?.into_iter().map(whole).collect::<PyResult<Vec<_>>>()?)
        }
        b'i' => (FieldType::Integer, flat::<i64>(payload, "int64")?.into_iter().map(FieldValue::Integer).collect()),
        b'f' => (FieldType::Float, flat::<f64>(payload, "float64")?.into_iter().map(FieldValue::Float).collect()),
        _ => {
            // NumPy can infer a text dtype for a mixed sequence. Validate its original values.
            let text = if matches!(kind, b'U' | b'T') && data.cast::<PyUntypedArray>().is_err() {
                np.call_method1("asarray", (&data, "object"))?
            } else {
                payload.clone()
            };
            let texts = text.call_method0("tolist")?.extract::<Vec<Option<String>>>();
            let texts = texts.map_err(|_| {
                invalid(format!("field '{name}' mixes types: give numbers as an array of them, a masked array when some are missing, and text as str or None"))
            })?;
            (FieldType::Text, texts.into_iter().map(|t| t.map_or(FieldValue::Null, FieldValue::Text)).collect::<Vec<_>>())
        }
    };
    let Some(visible) = visible else {
        return Ok((field_type, values));
    };
    let mut selected_values = values.into_iter();
    let mut values = Vec::with_capacity(n);
    for present in flat::<bool>(&visible, "bool")? {
        values.push(if present { selected_values.next().expect("each visible row has a selected value") } else { FieldValue::Null });
    }
    Ok((field_type, values))
}

/// The layer `Layer.from_arrays` returns, without its CRS.
pub(crate) fn layer_from_arrays(
    coords: &Bound<'_, PyAny>,
    offsets: Option<&Bound<'_, PyAny>>,
    fields: Option<&Bound<'_, PyDict>>,
    geometry_type: &str,
    name: &str,
) -> PyResult<Layer> {
    let py = coords.py();
    let types = [
        GeometryType::Point,
        GeometryType::LineString,
        GeometryType::Polygon,
        GeometryType::MultiPoint,
        GeometryType::MultiLineString,
        GeometryType::MultiPolygon,
    ];
    let geometry_type = types
        .into_iter()
        .find(|t| t.as_str().eq_ignore_ascii_case(geometry_type))
        .ok_or_else(|| invalid(format!("unknown geometry type '{geometry_type}': give {}", types.map(GeometryType::as_str).join(", "))))?;
    let array = array(coords, "coordinates", "iuf")?;
    let (dims, corners) = match *array.shape() {
        [_, dims @ (2 | 3)] => (dims, None),
        [n, k, dims @ (2 | 3)] => (dims, Some((n, k))),
        ref shape => return Err(invalid(format!("coordinates have shape {shape:?}: give (n, 2), (n, 3), (n, k, 2) or (n, k, 3)"))),
    };
    let values: Vec<f64> = flat(&array, "float64")?;
    let offsets = levels(offsets, corners)?;
    let geometries = py.detach_result(|| {
        let levels: Vec<&[usize]> = offsets.iter().map(Vec::as_slice).collect();
        geometries_from_ragged(geometry_type, &values, dims, &levels)
    });
    let geometries = geometries.py()?;

    let mut layer = Layer::new(name).with_geom_type(geometry_type);
    let mut columns = Vec::new();
    for (key, values) in fields.into_iter().flatten() {
        let key: String = key.extract()?;
        let (field_type, values) = field(&key, &values, geometries.len())?;
        layer.add_field(FieldDef::new(key, field_type));
        columns.push(values.into_iter());
    }
    layer.features = geometries
        .into_iter()
        .enumerate()
        .map(|(fid, geometry)| {
            // An empty ragged point has NaN in both horizontal coordinates.
            let geometry = (!matches!(&geometry, Geometry::Point(p) if p.x.is_nan() && p.y.is_nan())).then_some(geometry);
            Feature { fid: fid as u64, geometry, attributes: columns.iter_mut().map(|c| c.next().unwrap_or(FieldValue::Null)).collect() }
        })
        .collect();
    Ok(layer)
}
