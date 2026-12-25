//! The reading half of `terrio.pyogrio`: a vector layer as pyogrio's `read` returns it, opened
//! through `terrio::open_vector` or `terrio::stream::open_layers` (and so through the driver
//! allow-list).

use crate::vector::value_to_py;
use crate::{Detach, PyResultExt};
use numpy::PyArray1;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use serde::de::DeserializeOwned;
use terrio::arrow::arrow_array::cast::AsArray;
use terrio::arrow::arrow_array::types::{ArrowPrimitiveType, Float32Type, Float64Type};
use terrio::arrow::arrow_array::{Array, PrimitiveArray};
use terrio::arrow::arrow_schema::DataType;
use terrio::formats::VectorDriver;
use terrio::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType, list_values};
use terrio::stream::RealLists;
use terrio::vector::FieldType;
use terrio::{Feature, FieldValue, Geometry, VectorDataset, VectorOpenOptions};

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(pyogrio_read, m)?)?;
    Ok(())
}

/// Reads one layer of a vector dataset, keeping the features `skip_features` to
/// `skip_features + max_features`: the layer named `layer` (as `terrio.list_layers` names it), or
/// the first. With `where`, an OGR SQL expression, only the features it matches are kept, before
/// the range is taken (as GDAL's attribute filter); an expression that does not parse or names no
/// field of the layer is a `ValueError`, as pyogrio raises it.
///
/// Returns a dict: `crs` (`"EPSG:xxxx"`, WKT or None), `crs_wkt`, `driver`, `encoding`
/// (`"UTF-8"` or `"ISO-8859-1"` for unrecoded Shapefiles, as pyogrio reports it), `layer`,
/// `layers` (the names of the layers read: every layer of the dataset when `layer` is None),
/// `feature_count` (of the range), `fields` (`(name, type, width, precision)` per field),
/// `columns` (a list of values per field: int, float, bool, str or None; for a field that holds
/// lists, whose type is `"IntegerList"`, `"BooleanList"`, `"Integer64List"`, `"RealList"`,
/// `"Float32List"` or `"StringList"`, a NumPy array, or a list of str, per value), `wkb` (ISO WKB per
/// feature, without M values, None for no geometry; None when `read_geometry` is false), `fids`,
/// and `geometry_type`: the layer geometry type GDAL's GeoJSON drivers declare for a GeoJSON or
/// GeoJSONSeq layer (as pyogrio names it), None for other drivers.
///
/// With `columns`, `fields` and `columns` are those of the fields it names only, and a GeoParquet
/// file's other columns are not read.
///
/// `bbox` `(min_x, min_y, max_x, max_y)` lets the drivers that find features by their bounding
/// boxes (GeoParquet, GeoPackage, FlatGeobuf, Shapefile) leave out those whose box does not meet
/// it, before the range is taken; the others keep every feature. The caller tests the geometries.
///
/// With `summarize`, `wkb` is None, `geometry_type` is that of the features where the driver
/// declares none (None without geometries), and `total_bounds` holds the bounds of all the
/// geometries (None without geometries, NaNs without coordinates).
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (path, skip_features=0, max_features=None, read_geometry=true, layer=None, encoding=None, r#where=None, summarize=false, columns=None, bbox=None))]
fn pyogrio_read<'py>(
    py: Python<'py>,
    path: &str,
    skip_features: usize,
    max_features: Option<usize>,
    read_geometry: bool,
    layer: Option<String>,
    encoding: Option<String>,
    r#where: Option<String>,
    summarize: bool,
    columns: Option<Vec<String>>,
    bbox: Option<(f64, f64, f64, f64)>,
) -> PyResult<Bound<'py, PyDict>> {
    // The range is read by the driver: the Shapefile driver decodes only those records. A named
    // layer is the only one read, and the range is that layer's. With a filter, the range is that
    // of the matching features, so every feature is read.
    let r#where = r#where.filter(|w| !w.is_empty());
    let (driver_skip, driver_max) = if r#where.is_some() { (0, None) } else { (skip_features, max_features) };
    // Named by the path of a URL, without its query (a signed one).
    let by_name = VectorDriver::for_extension(&terrio::vfs::Location::parse(path).file_name());
    let mut options = VectorOpenOptions {
        skip_features: driver_skip,
        max_features: driver_max,
        layers: layer.iter().cloned().collect(),
        spatial_filter: bbox.filter(|_| {
            use VectorDriver::{FlatGeobuf, GPKG, Parquet, Shapefile};
            matches!(by_name, Some(Parquet | GPKG | FlatGeobuf | Shapefile))
        }),
        ..Default::default()
    };
    if let Some(enc) = encoding {
        options.set("ENCODING", &enc).map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
    }
    let skip_geometry = !read_geometry && !summarize;
    let ((ds, declared), encodings) = terrio::vector::with_declared_encodings(|| {
        terrio::vector::with_declared_geometry_types(|| {
            crate::with_warnings(py, || {
                if by_name == Some(VectorDriver::Parquet) {
                    open_parquet_fields(path, &options, columns.as_deref(), r#where.as_deref(), skip_geometry)
                } else {
                    Ok((terrio::open_vector(path, &options)?, None))
                }
            })
        })
    });
    let (mut ds, lists) = ds?;
    ds.resolve_styles();
    // One layer read by a GeoJSON driver: the type it declares; else the reader infers one.
    let geometry_type = match (ds.driver, declared.as_slice()) {
        (VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq, [declared]) => Some(declared.clone()),
        _ => None,
    };
    let driver = ds.driver.name().to_string();
    let names: Vec<String> = ds.layers.iter().map(|l| l.name.clone()).collect();
    // The layer named, found by its name among the layers read (a `STAC:` asset reads them all
    // whatever is asked); else the first.
    let index = match &layer {
        Some(name) => names.iter().position(|n| n == name),
        None => Some(0),
    };
    let named = layer.map(|n| format!(" named {n}")).unwrap_or_default();
    let Some(mut layer) = index.and_then(|i| std::mem::take(&mut ds.layers).into_iter().nth(i)) else {
        return Err(crate::invalid(format!("'{}' has no layer{named}", terrio::vsi::redact_diagnostic_location(path))));
    };
    if let Some(text) = &r#where {
        let filtered = py.detach_value(|| {
            let filter = terrio::ops::sql::Expression::parse(text).and_then(|e| e.bind(&layer.schema))?;
            layer.features.retain(|f| filter.matches(f));
            layer.features.drain(..skip_features.min(layer.features.len()));
            if let Some(max) = max_features {
                layer.features.truncate(max);
            }
            terrio::Result::Ok(())
        })?;
        filtered.map_err(|_| pyo3::exceptions::PyValueError::new_err(format!("Invalid SQL query for layer '{}': '{text}'", layer.name)))?;
    }
    let resolved_encoding = if ds.driver == VectorDriver::Shapefile {
        encodings
            .iter()
            .find_map(|(name, enc)| (name == &layer.name).then_some(*enc))
            .or(match encodings.as_slice() {
                [(_, enc)] => Some(*enc),
                _ => None,
            })
            .unwrap_or("UTF-8")
    } else {
        "UTF-8"
    };
    let total = layer.features.len();

    let srs = terrio::crs::SpatialRef::from_layer(&layer);
    let out = PyDict::new(py);
    out.set_item("crs", crate::crs_string(&srs))?;
    out.set_item("crs_wkt", layer.crs_wkt())?;
    out.set_item("driver", driver)?;
    out.set_item("encoding", resolved_encoding)?;
    out.set_item("layer", &layer.name)?;
    out.set_item("layers", names)?;
    out.set_item("feature_count", total)?;
    if summarize {
        let (types, bounds) = py.detach_value(|| summary(layer.features.iter().filter_map(|f| f.geometry.as_ref())))?;
        out.set_item("geometry_type", geometry_type.or(types))?;
        out.set_item("total_bounds", bounds)?;
    } else {
        out.set_item("geometry_type", geometry_type)?;
    }
    let mut fields: Vec<(&str, &str, usize, usize)> = Vec::new();
    let values_of = PyList::empty(py);
    let arrays = match &lists {
        Some(lists) => py.detach_result(|| lists.arrays(&layer.features)).py()?,
        None => Vec::new(),
    };
    for (i, f) in layer.schema.fields().iter().enumerate() {
        if columns.as_ref().is_some_and(|c| !c.contains(&f.name)) {
            continue;
        }
        let list = if f.field_type == FieldType::Json { list_name(ds.ogr_type(&layer, i)) } else { None };
        fields.push((&f.name, list.unwrap_or(f.field_type.as_str()), f.width, f.precision));
        if let Some(at) = lists.as_ref().and_then(|l| l.fields().iter().position(|&field| field == i)) {
            let values = PyList::empty(py);
            for run in &arrays {
                append_lists(&values, run[at].as_ref())?;
            }
            values_of.append(values)?;
            continue;
        }
        if let Some(list) = list {
            values_of.append(list_column(py, &layer.features, i, list)?)?;
            continue;
        }
        let values: Vec<Bound<'py, PyAny>> =
            layer.features.iter().map(|f| value_to_py(py, f.attributes.get(i).unwrap_or(&FieldValue::Null))).collect::<PyResult<_>>()?;
        values_of.append(PyList::new(py, values)?)?;
    }
    out.set_item("fields", fields)?;
    out.set_item("columns", values_of)?;
    if read_geometry && !summarize {
        let wkb: Vec<Bound<'py, PyAny>> = layer
            .features
            .iter()
            .map(|f| match &f.geometry {
                Some(g) => {
                    let mut buf = Vec::new();
                    iso_wkb(g, &mut buf);
                    PyBytes::new(py, &buf).into_any()
                }
                None => py.None().into_bound(py),
            })
            .collect();
        out.set_item("wkb", PyList::new(py, wkb)?)?;
    } else {
        out.set_item("wkb", py.None())?;
    }
    // OGR FIDs are signed: a GeoPackage rowid of -1 is -1, not u64::MAX.
    out.set_item("fids", layer.features.iter().map(terrio::signed_fid).collect::<Vec<i64>>())?;
    Ok(out)
}

/// The GeoParquet layer at `path` with the fields `names` (all without it) and those the filter
/// `where` tests, and without its geometries with `skip_geometry`: the other columns are neither
/// read (nor fetched, from a URL) nor decoded. Its lists of reals are beside it, as Arrow arrays.
fn open_parquet_fields(
    path: &str,
    options: &VectorOpenOptions,
    names: Option<&[String]>,
    r#where: Option<&str>,
    skip_geometry: bool,
) -> terrio::Result<(VectorDataset, Option<RealLists>)> {
    match open_parquet_fields_native(path, options, names, r#where, skip_geometry) {
        Ok(Some(ds)) => Ok(ds),
        Ok(None) => Ok((terrio::open_vector(path, options)?, None)),
        // A file the native reader refuses goes through `open_vector`, which may hand it to GDAL.
        #[cfg(feature = "gdal")]
        Err(_) => Ok((terrio::open_vector(path, options)?, None)),
        #[cfg(not(feature = "gdal"))]
        Err(e) => Err(e),
    }
}

/// `None` when [`terrio::open_vector`] is to read the file: it does not have one layer.
fn open_parquet_fields_native(
    path: &str,
    options: &VectorOpenOptions,
    names: Option<&[String]>,
    r#where: Option<&str>,
    skip_geometry: bool,
) -> terrio::Result<Option<(VectorDataset, Option<RealLists>)>> {
    const BATCH: usize = 65536;
    let mut readers = terrio::stream::open_layers(path, options, BATCH)?;
    let (Some(mut reader), true) = (readers.pop(), readers.is_empty()) else { return Ok(None) };
    // A filter that does not parse is refused by the caller, which names the layer.
    let filter = r#where.and_then(|text| terrio::ops::sql::Expression::parse(text).ok());
    let tested: Vec<String> = filter.iter().flat_map(|f| f.fields()).map(|f| f.to_string()).collect();
    if let Some(names) = names {
        let fields = reader.layer().schema.fields().iter().map(|f| f.name.clone());
        let read: Vec<String> = fields.filter(|n| names.contains(n) || tested.iter().any(|t| t.eq_ignore_ascii_case(n))).collect();
        reader = reader.select_fields(&read, BATCH)?;
    }
    if skip_geometry {
        reader.skip_geometry()?;
    }
    let real_lists = reader.take_real_lists(&tested);
    let lists = reader.list_types().clone();
    // Read whole, by another driver, when the file is not what its name says.
    let driver = reader.driver().unwrap_or(VectorDriver::Parquet);
    let layer = reader.read_all()?;
    let list_types = [(layer.name.clone(), lists)].into();
    let ds = VectorDataset { list_types, ..VectorDataset::new(vec![layer], driver) };
    Ok(Some((ds, real_lists)))
}

/// Appends the lists of an array [`RealLists::arrays`] gives to `out`, each as a NumPy array.
fn append_lists(out: &Bound<'_, PyList>, lists: &dyn Array) -> PyResult<()> {
    for row in 0..lists.len() {
        if lists.is_null(row) {
            out.append(out.py().None())?;
            continue;
        }
        let items = match lists.data_type() {
            DataType::LargeList(_) => lists.as_list::<i64>().value(row),
            DataType::FixedSizeList(..) => lists.as_fixed_size_list().value(row),
            _ => lists.as_list::<i32>().value(row),
        };
        match items.data_type() {
            DataType::Float32 => out.append(reals::<Float32Type>(out.py(), items.as_primitive(), f32::NAN))?,
            _ => out.append(reals::<Float64Type>(out.py(), items.as_primitive(), f64::NAN))?,
        }
    }
    Ok(())
}

/// The items of a list, `missing` for the null ones.
fn reals<'py, T: ArrowPrimitiveType<Native: numpy::Element>>(
    py: Python<'py>,
    items: &PrimitiveArray<T>,
    missing: T::Native,
) -> Bound<'py, PyArray1<T::Native>> {
    match items.null_count() {
        0 => PyArray1::from_slice(py, items.values()),
        _ => PyArray1::from_iter(py, items.iter().map(|v| v.unwrap_or(missing))),
    }
}

/// How `pyogrio_read` names the type of a field that holds lists; `None` for other fields.
fn list_name(t: OgrType) -> Option<&'static str> {
    Some(match (t.field_type, t.subtype) {
        (OgrFieldType::IntegerList, OgrFieldSubType::Boolean) => "BooleanList",
        (OgrFieldType::IntegerList, _) => "IntegerList",
        (OgrFieldType::Integer64List, _) => "Integer64List",
        (OgrFieldType::RealList, OgrFieldSubType::Float32) => "Float32List",
        (OgrFieldType::RealList, _) => "RealList",
        (OgrFieldType::StringList, _) => "StringList",
        _ => return None,
    })
}

/// The values of field `i`, which holds lists of the type `list` (see [`list_name`]) as JSON text.
fn list_column<'py>(py: Python<'py>, features: &[Feature], i: usize, list: &str) -> PyResult<Bound<'py, PyList>> {
    match list {
        "BooleanList" => arrays(py, features, i, i32::from as fn(bool) -> i32),
        "IntegerList" => arrays(py, features, i, |x: i32| x),
        "Integer64List" => arrays(py, features, i, |x: i64| x),
        // JSON has no NaN: it is null.
        "RealList" => arrays(py, features, i, |x: Option<f64>| x.unwrap_or(f64::NAN)),
        "Float32List" => arrays(py, features, i, |x: Option<f64>| x.map_or(f32::NAN, |x| x as f32)),
        _ => PyList::new(py, py.detach_result(|| list_values(features, i, |x: String| x)).py()?),
    }
}

/// The lists of field `i` as NumPy arrays, each item converted by `item`.
fn arrays<'py, T: DeserializeOwned, U: numpy::Element + Send>(
    py: Python<'py>,
    features: &[Feature],
    i: usize,
    item: impl Fn(T) -> U + Send + Sync,
) -> PyResult<Bound<'py, PyList>> {
    let values = py.detach_result(|| list_values(features, i, item)).py()?;
    PyList::new(py, values.into_iter().map(|v| v.map(|v| PyArray1::from_vec(py, v))))
}

/// `(min_x, min_y, max_x, max_y)`.
type Bounds = (f64, f64, f64, f64);

/// The type of geometries, as pyogrio names a layer's (`"Unknown"` for several types, with `" Z"`
/// when one has heights), and their bounds: both None without geometries.
///
/// Curves have the type of the linear geometries they are read as.
fn summary<'a>(geometries: impl Iterator<Item = &'a Geometry>) -> (Option<String>, Option<Bounds>) {
    let (mut name, mut has_z) = (None, false);
    let (mut min, mut max) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for g in geometries {
        let this = match g {
            Geometry::Point(_) => "Point",
            Geometry::LineString(_) | Geometry::CircularString(_) | Geometry::CompoundCurve(_) => "LineString",
            Geometry::Polygon { .. } | Geometry::CurvePolygon { .. } => "Polygon",
            Geometry::MultiPoint(_) => "MultiPoint",
            Geometry::MultiLineString(_) | Geometry::MultiCurve(_) => "MultiLineString",
            Geometry::MultiPolygon(_) | Geometry::MultiSurface(_) => "MultiPolygon",
            Geometry::GeometryCollection(_) => "GeometryCollection",
        };
        name = Some(if name.is_none_or(|n| n == this) { this } else { "Unknown" });
        has_z = has_z || terrio::vector::geometry_has_z(g);
        if let Some(b) = g.bbox() {
            min = [min[0].min(b.min_x), min[1].min(b.min_y)];
            max = [max[0].max(b.max_x), max[1].max(b.max_y)];
        }
    }
    for (min, max) in min.iter_mut().zip(&mut max) {
        if *min > *max {
            (*min, *max) = (f64::NAN, f64::NAN);
        }
    }
    let name = name.map(|n| if has_z { format!("{n} Z") } else { n.to_string() });
    let bounds = name.is_some().then_some((min[0], min[1], max[0], max[1]));
    (name, bounds)
}

/// ISO WKB, little endian, as GDAL exports geometries to pyogrio: Z kept, M dropped (pyogrio
/// reads measured geometries without their measures), rings closed, and an empty exterior ring
/// written as an empty polygon.
fn iso_wkb(g: &Geometry, out: &mut Vec<u8>) {
    if g.is_curved() {
        return iso_wkb(&g.to_linear(), out);
    }
    let z = terrio::vector::geometry_has_z(g);
    let head = |out: &mut Vec<u8>, code: u32| {
        out.push(1);
        out.extend_from_slice(&(code + if z { 1000 } else { 0 }).to_le_bytes());
    };
    let coord = |out: &mut Vec<u8>, c: &terrio::vector::Coord| {
        out.extend_from_slice(&c.x.to_le_bytes());
        out.extend_from_slice(&c.y.to_le_bytes());
        if z {
            out.extend_from_slice(&c.z.unwrap_or(0.0).to_le_bytes());
        }
    };
    let points = |out: &mut Vec<u8>, cs: &[terrio::vector::Coord]| {
        out.extend_from_slice(&(cs.len() as u32).to_le_bytes());
        cs.iter().for_each(|c| coord(out, c));
    };
    let ring = |out: &mut Vec<u8>, r: &terrio::vector::Ring| {
        let cs = &r.0;
        let needs_close = terrio::vector::ring_needs_closing(cs);
        out.extend_from_slice(&((cs.len() + usize::from(needs_close)) as u32).to_le_bytes());
        cs.iter().for_each(|c| coord(out, c));
        if needs_close {
            coord(out, &cs[0]);
        }
    };
    let polygon = |out: &mut Vec<u8>, e: &terrio::vector::Ring, holes: &[terrio::vector::Ring]| {
        head(out, 3);
        if e.0.is_empty() && holes.is_empty() {
            out.extend_from_slice(&0u32.to_le_bytes());
            return;
        }
        out.extend_from_slice(&((1 + holes.len()) as u32).to_le_bytes());
        ring(out, e);
        holes.iter().for_each(|h| ring(out, h));
    };
    match g {
        Geometry::Point(c) => {
            head(out, 1);
            coord(out, c);
        }
        Geometry::LineString(cs) => {
            head(out, 2);
            points(out, cs);
        }
        Geometry::Polygon { exterior, interiors } => polygon(out, exterior, interiors),
        Geometry::MultiPoint(cs) => {
            head(out, 4);
            out.extend_from_slice(&(cs.len() as u32).to_le_bytes());
            for c in cs {
                head(out, 1);
                coord(out, c);
            }
        }
        Geometry::MultiLineString(ls) => {
            head(out, 5);
            out.extend_from_slice(&(ls.len() as u32).to_le_bytes());
            for l in ls {
                head(out, 2);
                points(out, l);
            }
        }
        Geometry::MultiPolygon(ps) => {
            head(out, 6);
            out.extend_from_slice(&(ps.len() as u32).to_le_bytes());
            for (e, holes) in ps {
                polygon(out, e, holes);
            }
        }
        Geometry::GeometryCollection(gs) => {
            head(out, 7);
            out.extend_from_slice(&(gs.len() as u32).to_le_bytes());
            for g in gs {
                iso_wkb(g, out);
            }
        }
        Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => unreachable!("linearized above"),
    }
}
