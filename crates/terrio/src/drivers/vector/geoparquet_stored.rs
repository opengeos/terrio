//! The attribute columns of a GeoParquet file converted to GeoParquet, handed from the reader to
//! the writer as the Arrow arrays the file holds. A [`crate::Feature`] has fewer types than Arrow:
//! through it a list (an embedding, say) becomes JSON text, a Float32 a Float64, an Int8 an Int32
//! and a UTC timestamp one in milliseconds without its time zone. GDAL 3.13.3 keeps the types too.
//!
//! The features still go through the filters and the geometry operations. Each keeps the number of
//! its row in the file (its `fid`), by which the writer finds the values of its columns here.

use super::geoparquet::{NestedArray, perr};
use crate::vector::Feature;
use crate::{Error, Result};
use arrow_array::cast::AsArray;
use arrow_array::types::{ArrowDictionaryKeyType, Int8Type, Int16Type, Int32Type, UInt8Type, UInt16Type};
use arrow_array::{Array, ArrayRef, BooleanArray, DictionaryArray, UInt64Array};
use arrow_schema::{DataType, Field, Schema};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const LOST: &str = "Parquet: the columns of a feature were not kept";

/// The batches holding a set of rows and each row's `(batch, index)` in them, `None` where absent.
pub(crate) struct LocatedRows {
    pub(crate) batches: Vec<Vec<ArrayRef>>,
    pub(crate) positions: Vec<Option<(usize, usize)>>,
}

/// The columns of some features read, one row each.
struct Rows {
    /// In increasing order.
    fids: Vec<u64>,
    columns: Vec<ArrayRef>,
    bytes: usize,
}

/// The retained row batches and their running byte total.
#[derive(Default)]
struct RowQueue {
    rows: VecDeque<Rows>,
    bytes: usize,
}

/// The attribute columns written as the source file stores them: their types, and the rows read
/// but not written yet. The clones share the rows.
#[derive(Clone)]
pub(crate) struct StoredColumns {
    /// Each column written: its path in the source file, through struct members, and its field.
    columns: Vec<(Vec<usize>, Field)>,
    rows: Arc<Mutex<RowQueue>>,
    /// Whether the features are written in another order than the file's, so that those written
    /// together come from any of the batches read.
    any_order: bool,
    /// The geometry types the `geo` metadata lists first, for features sorted by bounding box: it lists
    /// them in the order of the file.
    pub(crate) type_names: Vec<String>,
    /// How many fields follow these columns, the last of the layer, written from the features.
    pub(crate) joined: usize,
}

impl std::fmt::Debug for StoredColumns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredColumns").field("columns", &self.columns).finish_non_exhaustive()
    }
}

impl PartialEq for StoredColumns {
    fn eq(&self, other: &Self) -> bool {
        self.columns == other.columns && Arc::ptr_eq(&self.rows, &other.rows)
    }
}

impl StoredColumns {
    /// The columns `columns` of a file (their paths and fields), no row read yet. `None`
    /// when the writer has no Parquet type for one of them, or stores it as another: it writes a
    /// Date64, a Parquet date in the source, as an integer.
    pub(crate) fn new(columns: Vec<(Vec<usize>, Field)>) -> Option<Self> {
        let schema = Schema::new(columns.iter().map(|(_, field)| field.clone()).collect::<Vec<_>>());
        parquet::arrow::ArrowSchemaConverter::new().convert(&schema).ok()?;
        if columns.iter().any(|(_, f)| contains(f.data_type(), &|dt| *dt == DataType::Date64)) {
            return None;
        }
        Some(Self { columns, rows: Arc::default(), any_order: false, type_names: Vec::new(), joined: 0 })
    }

    fn queue(&self) -> MutexGuard<'_, RowQueue> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has the features written in another order than the file's, once all the rows are read and none
    /// dropped. The values of a dictionary column then come from the dictionaries of several batches,
    /// which keys of 8 or 16 bits may not tell apart: they become keys of 32 bits. `false`, and nothing
    /// is changed, when such a dictionary is inside a list or a struct.
    pub(crate) fn write_in_any_order(&mut self) -> Result<bool> {
        let inside = |dt: &DataType| match dt {
            DataType::Dictionary(_, value) => contains(value, &has_small_keys),
            dt => contains(dt, &has_small_keys),
        };
        if self.columns.iter().any(|(_, f)| inside(f.data_type())) {
            return Ok(false);
        }
        for (i, (_, field)) in self.columns.iter_mut().enumerate().filter(|(_, (_, f))| has_small_keys(f.data_type())) {
            let DataType::Dictionary(_, value) = field.data_type() else { continue };
            *field = field.clone().with_data_type(DataType::Dictionary(Box::new(DataType::Int32), value.clone()));
            let q = &mut *self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            for r in q.rows.iter_mut() {
                let old = r.columns[i].to_data().get_slice_memory_size().unwrap_or(0);
                let widened = with_wide_keys(&r.columns[i])?;
                let new = widened.to_data().get_slice_memory_size().unwrap_or(0);
                r.columns[i] = widened;
                r.bytes = r.bytes.saturating_sub(old).saturating_add(new);
                q.bytes = q.bytes.saturating_sub(old).saturating_add(new);
            }
        }
        self.any_order = true;
        Ok(true)
    }

    /// Whether another file's columns have the names and types of these.
    pub(crate) fn same_fields(&self, other: &Self) -> bool {
        self.fields().eq(other.fields())
    }

    /// The same columns, no row in them yet.
    pub(crate) fn without_rows(&self) -> Self {
        Self { rows: Arc::default(), ..self.clone() }
    }

    /// Takes the rows read from another file with the [same fields](Self::same_fields), whose features
    /// are numbered `shift` further here than there.
    pub(crate) fn take_rows(&self, other: &Self, shift: u64) {
        let taken = std::mem::take(&mut *other.queue());
        let mut q = self.queue();
        q.bytes = q.bytes.saturating_add(taken.bytes);
        q.rows.extend(taken.rows.into_iter().map(|r| Rows { fids: r.fids.iter().map(|fid| fid + shift).collect(), ..r }));
    }

    /// The bytes of the rows held.
    pub(crate) fn bytes(&self) -> usize {
        self.queue().bytes
    }

    /// The columns' fields.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &Field> {
        self.columns.iter().map(|(_, field)| field)
    }

    /// The columns' paths in the source file.
    pub(super) fn paths(&self) -> impl Iterator<Item = &[usize]> {
        self.columns.iter().map(|(path, _)| path.as_slice())
    }

    /// Adds the rows of a record batch that gave a feature: `features` has one entry a row, and
    /// `columns` the array of each of [`Self::paths`].
    /// Returns the bytes of each of these rows, on average.
    pub(super) fn push(&self, features: &[Option<Feature>], columns: &[NestedArray]) -> Result<usize> {
        let fids: Vec<u64> = features.iter().flatten().map(|f| f.fid).collect();
        if fids.is_empty() {
            return Ok(0);
        }
        let kept = (fids.len() < features.len()).then(|| features.iter().map(|f| Some(f.is_some())).collect::<BooleanArray>());
        let columns = crate::par::map_range(columns.len(), |i| {
            let column = with_parent_nulls(&columns[i])?;
            match &kept {
                Some(kept) => arrow_select::filter::filter(&column, kept).map_err(|e| perr(&e)),
                None => Ok(column),
            }
        });
        let columns = columns.into_iter().collect::<Result<Vec<_>>>()?;
        let bytes: usize = columns.iter().map(|c| c.to_data().get_slice_memory_size().unwrap_or(0)).sum();
        let each = bytes / fids.len();
        let mut q = self.queue();
        q.bytes = q.bytes.saturating_add(bytes);
        q.rows.push_back(Rows { fids, columns, bytes });
        Ok(each)
    }

    /// Adds rows, the first of them that of the feature `fid`, the others of those that follow.
    pub(crate) fn push_rows(&self, fid: u64, rows: usize, columns: Vec<ArrayRef>) {
        if rows == 0 {
            return;
        }
        let bytes = columns.iter().map(|c| c.to_data().get_slice_memory_size().unwrap_or(0)).sum();
        let mut q = self.queue();
        q.bytes = q.bytes.saturating_add(bytes);
        q.rows.push_back(Rows { fids: (fid..fid + rows as u64).collect(), columns, bytes });
    }

    /// Drops the rows before that of the feature `fid`: they are written, or were filtered out.
    pub(crate) fn drop_before(&self, fid: u64) {
        let mut q = self.queue();
        while q.rows.front().is_some_and(|r| r.fids.last().is_none_or(|&last| last < fid)) {
            if let Some(r) = q.rows.pop_front() {
                q.bytes = q.bytes.saturating_sub(r.bytes);
            }
        }
    }

    /// Splits `features`, in the order of the file, where they pass from one batch read to the next:
    /// the columns of each part are then mostly a slice of its batch, not a copy.
    pub(crate) fn split<'a>(&self, features: &'a [Feature]) -> Vec<&'a [Feature]> {
        if self.any_order {
            return vec![features];
        }
        let q = self.queue();
        let batch = |f: &Feature| q.rows.partition_point(|r| r.fids.last().is_some_and(|&end| end < f.fid));
        features.chunk_by(|a, b| batch(a) == batch(b)).collect()
    }

    /// The batches that hold the rows `fids` and each row's `(batch, index)` in them, `None` where
    /// `fid` is `None`.
    pub(crate) fn locate(&self, fids: impl ExactSizeIterator<Item = Option<u64>>) -> Result<LocatedRows> {
        let count = fids.len();
        if count == 0 {
            return Ok(LocatedRows { batches: Vec::new(), positions: Vec::new() });
        }
        let q = self.queue();
        let place = |fid: Option<u64>| {
            let Some(fid) = fid else { return Some(None) };
            let batch = q.rows.partition_point(|r| r.fids.last().is_some_and(|&last| last < fid));
            Some(Some((batch, q.rows.get(batch)?.fids.binary_search(&fid).ok()?)))
        };
        let mut positions = fids.map(place).collect::<Option<Vec<_>>>().ok_or_else(|| Error::InvalidData(LOST.into()))?;
        let cap = count.min(q.rows.len());
        let mut remap = HashMap::with_capacity(cap);
        let mut batches: Vec<Vec<ArrayRef>> = Vec::with_capacity(cap);
        for (batch, _) in positions.iter_mut().flatten() {
            let local = *remap.entry(*batch).or_insert_with(|| {
                let next = batches.len();
                batches.push(q.rows[*batch].columns.clone());
                next
            });
            *batch = local;
        }
        Ok(LocatedRows { batches, positions })
    }

    /// The columns with the values of the rows `fids`, in this order, and null where there is none.
    pub(crate) fn gather(&self, fids: impl ExactSizeIterator<Item = Option<u64>>) -> Result<Vec<ArrayRef>> {
        if fids.len() == 0 {
            return Ok(self.columns.iter().map(|(_, f)| arrow_array::new_empty_array(f.data_type())).collect());
        }
        let LocatedRows { mut batches, positions } = self.locate(fids)?;
        let mut null_batch = None;
        let at: Vec<(usize, usize)> = positions
            .into_iter()
            .map(|p| {
                p.unwrap_or_else(|| {
                    let b = *null_batch.get_or_insert_with(|| {
                        let next = batches.len();
                        batches.push(self.fields().map(|f| arrow_array::new_null_array(f.data_type(), 1)).collect());
                        next
                    });
                    (b, 0)
                })
            })
            .collect();
        let columns = crate::par::map_range(self.columns.len(), |i| {
            let arrays: Vec<&dyn Array> = batches.iter().map(|b| b[i].as_ref()).collect();
            arrow_select::interleave::interleave(&arrays, &at).map_err(|e| perr(&e))
        });
        columns.into_iter().collect()
    }

    /// The columns written for `features`, a part [`Self::split`] gives; several may come from one
    /// row (the parts of its geometry).
    pub(crate) fn columns(&self, features: &[Feature]) -> Result<Vec<ArrayRef>> {
        if self.any_order {
            return self.gather(features.iter().map(|f| Some(f.fid)));
        }
        let lost = || Error::InvalidData(LOST.into());
        let first = features.first().ok_or_else(lost)?.fid;
        let (at, batch_len, columns) = {
            let q = self.queue();
            let r = q.rows.get(q.rows.partition_point(|r| r.fids.last().is_some_and(|&last| last < first))).ok_or_else(lost)?;
            let at = features.iter().map(|f| r.fids.binary_search(&f.fid).ok()).collect::<Option<Vec<_>>>().ok_or_else(lost)?;
            (at, r.fids.len(), r.columns.clone())
        };
        // Only slice zero-copy when the surviving contiguous run covers a meaningful share of the
        // source batch; a sparse slice would otherwise keep the whole source buffer alive in the
        // writer's pending row group across many input batches.
        let slice = at.windows(2).all(|w| w[1] == w[0] + 1) && at.len().saturating_mul(4) >= batch_len;
        let indices = (!slice).then(|| UInt64Array::from_iter_values(at.iter().map(|&row| row as u64)));
        let columns = crate::par::map_range(columns.len(), |i| {
            let column = &columns[i];
            match &indices {
                Some(indices) => arrow_select::take::take(column, indices, None).map_err(|e| perr(&e)),
                None => Ok(column.slice(at[0], at.len())),
            }
        });
        columns.into_iter().collect()
    }
}

/// Whether `is` holds for `dt` or a type nested in it (`Dictionary`, `Struct`, lists, `Map`, `Union`,
/// `RunEndEncoded`).
fn contains(dt: &DataType, is: &dyn Fn(&DataType) -> bool) -> bool {
    is(dt)
        || match dt {
            DataType::Dictionary(_, value) => contains(value, is),
            DataType::List(f)
            | DataType::LargeList(f)
            | DataType::FixedSizeList(f, _)
            | DataType::ListView(f)
            | DataType::LargeListView(f)
            | DataType::Map(f, _)
            | DataType::RunEndEncoded(_, f) => contains(f.data_type(), is),
            DataType::Struct(fields) => fields.iter().any(|f| contains(f.data_type(), is)),
            DataType::Union(fields, _) => fields.iter().any(|(_, f)| contains(f.data_type(), is)),
            _ => false,
        }
}

/// Whether `dt` is a dictionary with keys of 8 or 16 bits.
fn has_small_keys(dt: &DataType) -> bool {
    use DataType::{Int8, Int16, UInt8, UInt16};
    matches!(dt, DataType::Dictionary(key, _) if matches!(**key, Int8 | Int16 | UInt8 | UInt16))
}

/// A dictionary array of keys of 8 or 16 bits, with keys of 32 bits.
fn with_wide_keys(column: &ArrayRef) -> Result<ArrayRef> {
    fn widen<K: ArrowDictionaryKeyType<Native: Into<i32>>>(column: &ArrayRef) -> Result<ArrayRef> {
        let d = column.as_dictionary::<K>();
        let keys = d.keys().unary::<_, Int32Type>(Into::into);
        Ok(Arc::new(DictionaryArray::try_new(keys, d.values().clone()).map_err(|e| perr(&e))?))
    }
    match column.data_type() {
        DataType::Dictionary(key, _) => match **key {
            DataType::Int8 => widen::<Int8Type>(column),
            DataType::Int16 => widen::<Int16Type>(column),
            DataType::UInt8 => widen::<UInt8Type>(column),
            DataType::UInt16 => widen::<UInt16Type>(column),
            _ => Ok(column.clone()),
        },
        _ => Ok(column.clone()),
    }
}

/// A member of struct columns, null where one of them is.
fn with_parent_nulls(a: &NestedArray) -> Result<ArrayRef> {
    // Arrow refuses a null mask on the type whose values are all null.
    let Some(parents) = a.parent_nulls.as_ref().filter(|_| *a.array.data_type() != DataType::Null) else {
        return Ok(a.array.clone());
    };
    let nulls = arrow_buffer::NullBuffer::union(Some(parents), a.array.nulls());
    let data = a.array.to_data().into_builder().nulls(nulls).build().map_err(|e| perr(&e))?;
    Ok(arrow_array::make_array(data))
}

#[cfg(test)]
mod tests {
    use crate::crs::SpatialRef;
    use crate::drivers::vector::geoparquet_zstd;
    use crate::ops::vector_filter::{GeometryConversion, VectorTranslateOptions as Translate};
    use crate::ops::vector_geom::GeometryOp;
    use crate::stream::{ConvertOptions, convert};
    use crate::vector::{Coord, Geometry};
    use arrow_array::types::{Float32Type, Int32Type};
    use arrow_array::*;
    use arrow_schema::{DataType, Field, Fields};
    use parquet::arrow::ProjectionMask;
    use parquet::arrow::arrow_reader::ArrowReaderMetadata;
    use std::sync::Arc;

    const ROWS: usize = 100;

    /// Columns of the types a feature has not, with nulls, in row groups of 20 rows. Row `i` is a
    /// multipoint at `(i, 0)`, of two points where `i` is odd.
    fn source() -> RecordBatch {
        let some = |i: usize, every: usize| !i.is_multiple_of(every);
        let rows = 0..ROWS;
        let geometry = |i: usize| {
            let points = (0..=i % 2).map(|k| Coord::xy(i as f64, k as f64)).collect();
            Geometry::MultiPoint(points).to_wkb()
        };
        let embedding = rows.clone().map(|i| some(i, 7).then(|| [i as f32 + 0.1, f32::NAN, -0.0].map(Some)));
        let mut tags = builder::ListBuilder::new(builder::StringBuilder::new());
        for i in rows.clone() {
            (0..i % 3).for_each(|k| tags.values().append_option((k == 0).then(|| format!("tag {i}"))));
            tags.append(some(i, 11));
        }
        let members = Fields::from(vec![
            Field::new("a", DataType::Int8, true),
            Field::new("b", DataType::Utf8, true),
            Field::new("none", DataType::Null, true),
        ]);
        let a = Int8Array::from_iter(rows.clone().map(|i| some(i, 3).then_some(i as i8)));
        let b = StringArray::from_iter(rows.clone().map(|i| some(i, 4).then(|| i.to_string())));
        let parents = arrow_buffer::NullBuffer::from_iter(rows.clone().map(|i| some(i, 5)));
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("id", Arc::new(Int64Array::from_iter_values(rows.clone().map(|i| i as i64)))),
            ("embedding", Arc::new(FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(embedding, 3))),
            ("tags", Arc::new(tags.finish())),
            ("small", Arc::new(Int8Array::from_iter(rows.clone().map(|i| some(i, 9).then_some(i as i8 - 50))))),
            ("unsigned", Arc::new(UInt16Array::from_iter_values(rows.clone().map(|i| u16::MAX - i as u16)))),
            ("single", Arc::new(Float32Array::from_iter(rows.clone().map(|i| some(i, 6).then_some(i as f32 / 3.0))))),
            (
                "at",
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(rows.clone().map(|i| 1_700_000_000_123_456 + i as i64))
                        .with_timezone("UTC"),
                ),
            ),
            (
                "price",
                Arc::new(
                    Decimal128Array::from_iter(rows.clone().map(|i| some(i, 8).then_some(i as i128 * 101)))
                        .with_precision_and_scale(10, 2)
                        .unwrap(),
                ),
            ),
            ("kind", Arc::new(rows.clone().map(|i| some(i, 10).then_some(["x", "y", "z"][i % 3])).collect::<DictionaryArray<Int32Type>>())),
            ("raw", Arc::new(LargeBinaryArray::from_iter(rows.clone().map(|i| some(i, 13).then(|| vec![i as u8; i % 4]))))),
            ("props", Arc::new(StructArray::new(members, vec![Arc::new(a), Arc::new(b), Arc::new(NullArray::new(ROWS))], Some(parents)))),
            ("geometry", Arc::new(BinaryArray::from_iter_values(rows.map(geometry)))),
        ];
        RecordBatch::try_from_iter_with_nullable(columns.into_iter().map(|(name, array)| (name, array, true))).unwrap()
    }

    fn write_source(path: &str, batch: &RecordBatch) {
        write_batches(path, std::slice::from_ref(batch));
    }

    fn write_batches(path: &str, batches: &[RecordBatch]) {
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry",
            "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["MultiPoint"]}}});
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(20))
            // A Date64 is stored as a date, as Arrow C++ writes it.
            .set_coerce_types(true)
            .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]));
        let file = std::fs::File::create(path).unwrap();
        let mut w = parquet::arrow::ArrowWriter::try_new(file, batches[0].schema(), Some(props.build())).unwrap();
        batches.iter().for_each(|batch| w.write(batch).unwrap());
        w.close().unwrap();
    }

    /// Read as terrio does, which has its own Zstandard decoder.
    fn read(path: &str) -> RecordBatch {
        let file = std::fs::File::open(path).unwrap();
        let meta = ArrowReaderMetadata::load(&file, Default::default()).unwrap();
        let (schema, groups) = (meta.schema().clone(), (0..meta.metadata().num_row_groups()).collect());
        let reader = geoparquet_zstd::reader(file, meta.metadata(), &schema, ProjectionMask::all(), groups, None, 1024).unwrap();
        arrow_select::concat::concat_batches(&schema, &reader.map(Result::unwrap).collect::<Vec<_>>()).unwrap()
    }

    /// The type each column is stored with, which another reader than Arrow's sees.
    fn stored_types(path: &str) -> std::collections::HashMap<String, String> {
        let meta = ArrowReaderMetadata::load(&std::fs::File::open(path).unwrap(), Default::default()).unwrap();
        let columns = meta.metadata().file_metadata().schema_descr().columns().to_vec();
        columns.iter().map(|c| (c.path().string(), format!("{:?} {:?}", c.physical_type(), c.logical_type_ref()))).collect()
    }

    #[cfg(feature = "vector-ops")]
    fn region(bounds: [f64; 4]) -> Box<crate::ops::vector_clip::ClipRegion> {
        Box::new(crate::ops::vector_clip::ClipRegion::bbox(bounds, None).unwrap())
    }

    /// A column of the source, or a member of its struct `props` written on its own, null where that is.
    fn written_column(source: &RecordBatch, name: &str) -> ArrayRef {
        match name {
            "props.a" => Arc::new((0..ROWS).map(|i| (i % 3 != 0 && i % 5 != 0).then_some(i as i8)).collect::<Int8Array>()),
            "props.b" => Arc::new((0..ROWS).map(|i| (i % 4 != 0 && i % 5 != 0).then(|| i.to_string())).collect::<StringArray>()),
            "props.none" => Arc::new(NullArray::new(ROWS)),
            name => source.column_by_name(name).unwrap().clone(),
        }
    }

    /// Each way to filter, select and change the features, at each chunk size and compression,
    /// writes the values and types of the rows kept as the source has them.
    #[test]
    fn converted_columns_keep_their_types_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        write_source(&path("in.parquet"), &source());
        let source = read(&path("in.parquet"));
        let source_types = stored_types(&path("in.parquet"));
        assert_eq!(source.column_by_name("props").unwrap().null_count(), 20);
        let column = |name: &str| written_column(&source, name);
        let all = ["id", "embedding", "tags", "small", "unsigned", "single", "at", "price", "kind", "raw", "props"];
        let every = || (0..ROWS).collect::<Vec<_>>();
        let filtered = |keep: fn(&usize) -> bool| (0..ROWS).filter(keep).collect::<Vec<_>>();
        let t = Translate::default;
        let cases: Vec<(&str, Translate, Vec<usize>, Vec<&str>)> = vec![
            ("plain", t(), every(), all.to_vec()),
            (
                "where",
                Translate { where_clause: Some("small > 10 AND id < 90".into()), ..t() },
                filtered(|i| *i > 60 && *i < 90 && i % 9 != 0),
                all.to_vec(),
            ),
            (
                "where on text",
                Translate { where_clause: Some("kind = 'y'".into()), ..t() },
                filtered(|i| i % 3 == 1 && i % 10 != 0),
                all.to_vec(),
            ),
            ("where on a member", Translate { where_clause: Some("\"props.a\" = 7".into()), ..t() }, vec![7], all.to_vec()),
            ("nothing kept", Translate { where_clause: Some("id < 0".into()), ..t() }, vec![], all.to_vec()),
            ("spat", Translate { spatial_filter: Some((15.5, -1.0, 45.5, 2.0)), ..t() }, (16..46).collect(), all.to_vec()),
            (
                "select",
                Translate { select: Some(["raw", "embedding", "id"].map(String::from).to_vec()), ..t() },
                every(),
                vec!["raw", "embedding", "id"],
            ),
            (
                "select and where",
                Translate { select: Some(vec!["props.b".into(), "tags".into()]), where_clause: Some("id >= 95".into()), ..t() },
                (95..100).collect(),
                vec!["props.b", "tags"],
            ),
            (
                "select and where on FID",
                Translate { select: Some(vec!["props.a".into()]), where_clause: Some("FID < 10".into()), ..t() },
                (0..10).collect(),
                vec!["props.a"],
            ),
            (
                "select duplicate field",
                Translate { select: Some(["props.a", "props.a", "id"].map(String::from).to_vec()), ..t() },
                every(),
                vec!["props.a", "id"],
            ),
            (
                "select every member",
                Translate { select: Some(["id", "props.a", "props.b", "props.none", "raw"].map(String::from).to_vec()), ..t() },
                every(),
                vec!["id", "props.a", "props.b", "props.none", "raw"],
            ),
            (
                "select the members in another order",
                Translate { select: Some(["props.b", "props.a", "props.none"].map(String::from).to_vec()), ..t() },
                every(),
                vec!["props.b", "props.a", "props.none"],
            ),
            ("limit", Translate { limit: Some(33), ..t() }, (0..33).collect(), all.to_vec()),
            ("reprojected", Translate { dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()), ..t() }, every(), all.to_vec()),
            (
                "exploded",
                Translate { explode_collections: true, ..t() },
                (0..ROWS).flat_map(|i| vec![i; 1 + i % 2]).collect(),
                all.to_vec(),
            ),
            ("no geometry", Translate { geometry_type: Some(GeometryConversion::NoGeometry), ..t() }, every(), all.to_vec()),
            ("centroid", Translate { geometry_op: Some(GeometryOp::Centroid), ..t() }, every(), all.to_vec()),
            #[cfg(feature = "vector-ops")]
            ("clip", Translate { clip: Some(region([15.5, -1.0, 45.5, 2.0])), ..t() }, (16..46).collect(), all.to_vec()),
            #[cfg(feature = "vector-ops")]
            (
                "clip, select and where",
                Translate {
                    clip: Some(region([15.5, -1.0, 45.5, 2.0])),
                    select: Some(vec!["embedding".into(), "single".into()]),
                    where_clause: Some("id < 40".into()),
                    ..t()
                },
                (16..40).collect(),
                vec!["embedding", "single"],
            ),
            #[cfg(feature = "vector-ops")]
            ("clip far away", Translate { clip: Some(region([200.0, 0.0, 201.0, 1.0])), ..t() }, vec![], all.to_vec()),
            #[cfg(feature = "vector-ops")]
            ("clean", Translate { geometry_op: Some(GeometryOp::Clean { snap_grid: 0.0 }), ..t() }, every(), all.to_vec()),
        ];
        for (name, translate, rows, columns) in cases {
            for (chunk_size, lco) in [(7, "ZSTD"), (30, "SNAPPY"), (crate::stream::DEFAULT_CHUNK, "ZSTD"), (30, "GEOARROW")] {
                let what = format!("{name}, chunks of {chunk_size}, {lco}");
                let mut options = ConvertOptions { translate: translate.clone(), chunk_size, ..Default::default() };
                options.open.spatial_filter = translate.read_filter("in.parquet");
                if lco == "GEOARROW" {
                    options.write.parquet.set("GEOMETRY_ENCODING", lco).unwrap();
                } else {
                    options.write.parquet.set("COMPRESSION", lco).unwrap();
                }
                let out = path("out.parquet");
                if let Err(e) = convert(&path("in.parquet"), &out, &options) {
                    // Without geometries there is no type for a GeoArrow column.
                    assert!(lco == "GEOARROW" && name == "no geometry" && e.to_string().contains("no geometry type"), "{what}: {e}");
                    continue;
                }
                let written = read(&out);
                let schema = written.schema();
                let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
                assert_eq!(names, [&columns[..], &["geometry", "geometry_bbox"]].concat(), "{what}");
                for (c, stored) in stored_types(&out).iter().filter(|(c, _)| !c.starts_with("geometry")) {
                    assert_eq!(Some(stored), source_types.get(c), "{what}: {c}");
                }
                let indices = UInt32Array::from_iter_values(rows.iter().map(|&i| i as u32));
                for c in columns.iter().copied() {
                    let expected = arrow_select::take::take(&column(c), &indices, None).unwrap();
                    let got = written.column_by_name(c).unwrap();
                    assert_eq!(got.data_type(), expected.data_type(), "{what}: {c}");
                    assert_eq!(got, &expected, "{what}: {c}");
                }
            }
        }
    }

    /// The columns of the first layer of a join keep their types and values, repeated for each match,
    /// beside those of the second, at each chunk size, order and encoding of the geometries.
    #[cfg(feature = "vector-ops")]
    #[test]
    fn joined_columns_keep_their_types_and_values() {
        use crate::ops::spatial_join::{JoinType, SpatialJoin, SpatialPredicate};
        use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Layer};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // A second struct, which keeps its type whatever the names of the fields joined.
        let (fields, mut arrays, _) = source().into_parts();
        let props = arrays[fields.index_of("props").unwrap()].clone();
        let other = Field::new("other", props.data_type().clone(), true);
        arrays.push(props);
        let fields: Vec<_> = fields.fields().iter().cloned().chain([Arc::new(other)]).collect();
        write_source(&path("in.parquet"), &RecordBatch::try_new(Arc::new(arrow_schema::Schema::new(fields)), arrays).unwrap());
        let source = read(&path("in.parquet"));
        // Zones that overlap, the last far away: only it has a number that needs 64 bits.
        let zones = [(-0.5, 20.5), (10.5, 45.5), (19.5, 20.5), (60.5, 61.5), (500.0, 501.0)];
        let right = |second: &str| {
            let mut layer = Layer::new("zones").with_epsg(4326);
            let fields = [("small", FieldType::Integer), (second, FieldType::Text), ("day", FieldType::Date)];
            fields.into_iter().for_each(|(name, t)| layer.schema.add_field(FieldDef::new(name, t)));
            for (k, (x0, x1)) in zones.into_iter().enumerate() {
                let number = if k == 4 { 1 << 40 } else { k as i64 };
                let day = FieldValue::Date(format!("2024-01-0{}", k + 1));
                layer.features.push(Feature {
                    fid: 7,
                    geometry: Some(Geometry::from_wkt(&format!("POLYGON (({x0} -1,{x1} -1,{x1} 2,{x0} 2,{x0} -1))")).unwrap()),
                    attributes: vec![FieldValue::Integer(number), FieldValue::Text(format!("zone {k}")), day],
                });
            }
            layer
        };
        let all = ["id", "embedding", "tags", "small", "unsigned", "single", "at", "price", "kind", "raw", "props", "other"];
        let t = Translate::default;
        let few = || Translate { select: Some(vec!["embedding".into(), "id".into()]), where_clause: Some("small > -45".into()), ..t() };
        let clip = || Translate { clip: Some(region([15.5, -1.0, 45.5, 2.0])), ..t() };
        let split: Vec<&str> = [&all[..10], &["props.a", "props.b", "props.none", "other"]].concat();
        // The rows kept, the columns of the source written, and the name of the second field joined.
        type Case<'a> = (&'a str, Translate, fn(usize) -> bool, &'a [&'a str], &'a str);
        let cases: [Case; 5] = [
            ("all", t(), |_| true, &all, "zone"),
            ("a field with the name of a struct", t(), |_| true, &split, "props"),
            ("a field with the name of a struct in another case", t(), |_| true, &split, "Props"),
            ("select and where", few(), |i| i > 5 && i % 9 != 0, &["embedding", "id"], "zone"),
            ("clip", clip(), |i| (16..46).contains(&i), &all, "zone"),
        ];
        for (name, translate, kept, columns, second) in cases {
            for (how, chunk_size, lco) in [
                (JoinType::Inner, 7, ("COMPRESSION", "ZSTD")),
                (JoinType::Left, 30, ("COMPRESSION", "SNAPPY")),
                (JoinType::Inner, crate::stream::DEFAULT_CHUNK, ("GEOMETRY_ENCODING", "GEOARROW")),
                (JoinType::Left, 7, ("SORT_BY_BBOX", "YES")),
            ] {
                let what = format!("{name}, {how:?}, chunks of {chunk_size}, {lco:?}");
                let join = SpatialJoin::new(&right(second), SpatialPredicate::Intersects, how);
                let mut options =
                    ConvertOptions { translate: Translate { join: Some(join), ..translate.clone() }, chunk_size, ..Default::default() };
                options.open.spatial_filter = options.translate.read_filter("in.parquet");
                options.write.parquet.set(lco.0, lco.1).unwrap();
                convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap_or_else(|e| panic!("{what}: {e}"));
                let mut pairs: Vec<(usize, Option<usize>)> = Vec::new();
                for i in (0..ROWS).filter(|&i| kept(i)) {
                    let found: Vec<_> = (0..zones.len()).filter(|&k| zones[k].0 < i as f64 && (i as f64) < zones[k].1).collect();
                    pairs.extend(found.iter().map(|&k| (i, Some(k))));
                    if found.is_empty() && how == JoinType::Left {
                        pairs.push((i, None));
                    }
                }
                let written = read(&path("out.parquet"));
                let small = if columns.contains(&"small") { "small_right" } else { "small" };
                let names: Vec<String> = written.schema().fields().iter().map(|f| f.name().clone()).collect();
                assert_eq!(names, [columns, &[small, second, "day", "geometry", "geometry_bbox"]].concat(), "{what}");
                let of = |name: &str| written.column_by_name(name).unwrap();
                let numbers = of(small).as_any().downcast_ref::<Int64Array>().unwrap();
                let texts = of(second).as_any().downcast_ref::<StringArray>().unwrap();
                let days = of("day").as_any().downcast_ref::<Date32Array>().unwrap();
                let ids = of("id").as_any().downcast_ref::<Int64Array>().unwrap();
                // Sorted by their boxes, the rows are in another order.
                let got: Vec<_> = (0..written.num_rows())
                    .map(|r| (ids.value(r) as usize, numbers.is_valid(r).then(|| numbers.value(r) as usize)))
                    .collect();
                if lco.0 == "SORT_BY_BBOX" {
                    let mut sorted = got.clone();
                    sorted.sort_unstable();
                    assert_eq!(sorted, pairs, "{what}");
                } else {
                    assert_eq!(got, pairs, "{what}");
                }
                for (r, (_, k)) in got.iter().enumerate() {
                    assert_eq!(texts.is_valid(r).then(|| texts.value(r).to_string()), k.map(|k| format!("zone {k}")), "{what}");
                    assert_eq!(days.is_valid(r).then(|| days.value(r)), k.map(|k| 19_723 + k as i32), "{what}");
                }
                let rows = UInt32Array::from_iter_values(got.iter().map(|&(i, _)| i as u32));
                for c in columns {
                    let expected = arrow_select::take::take(&written_column(&source, c), &rows, None).unwrap();
                    assert_eq!(of(c).data_type(), expected.data_type(), "{what}: {c}");
                    assert_eq!(of(c), &expected, "{what}: {c}");
                }
            }
        }
    }

    /// The columns of the second layer of a join keep their types and values too, null in a feature without
    /// a match, whatever the format of the first; in other outputs its values are those of its layer.
    #[cfg(feature = "vector-ops")]
    #[test]
    fn columns_joined_from_a_file_keep_their_types_and_values() {
        use crate::ops::spatial_join::{JoinType, SpatialJoin, SpatialPredicate};
        use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Layer};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // Some rows without a geometry, and a dictionary with small keys, which become larger.
        let (fields, mut arrays, _) = source().into_parts();
        let geometries = arrays.pop().unwrap();
        let has_geometry = |i: usize| i % 10 != 4;
        let geometries = (0..ROWS).map(|i| has_geometry(i).then(|| geometries.as_any().downcast_ref::<BinaryArray>().unwrap().value(i)));
        let codes: DictionaryArray<arrow_array::types::Int8Type> = (0..ROWS).map(|i| (i % 7 != 0).then_some(["u", "v"][i % 2])).collect();
        arrays.extend([Arc::new(geometries.collect::<BinaryArray>()) as ArrayRef, Arc::new(codes)]);
        let mut fields: Vec<_> = fields.fields().iter().cloned().collect();
        fields.push(Arc::new(Field::new("code", arrays.last().unwrap().data_type().clone(), true)));
        write_source(&path("right.parquet"), &RecordBatch::try_new(Arc::new(arrow_schema::Schema::new(fields)), arrays).unwrap());
        let source = read(&path("right.parquet"));
        let codes: DictionaryArray<Int32Type> = (0..ROWS).map(|i| (i % 7 != 0).then_some(["u", "v"][i % 2])).collect();
        // Zones that overlap, the last far away: only it has a number that needs 64 bits.
        let zones = [(-0.5, 20.5), (10.5, 45.5), (19.5, 20.5), (60.5, 61.5), (500.0, 501.0)];
        let mut left = Layer::new("zones").with_epsg(4326);
        for (name, t) in [("small", FieldType::Integer), ("zone", FieldType::Text)] {
            left.schema.add_field(FieldDef::new(name, t));
        }
        for (k, (x0, x1)) in zones.into_iter().enumerate() {
            let number = if k == 4 { 1 << 40 } else { k as i64 };
            left.features.push(Feature {
                fid: k as u64 + 1,
                geometry: Some(Geometry::from_wkt(&format!("POLYGON (({x0} -1,{x1} -1,{x1} 2,{x0} 2,{x0} -1))")).unwrap()),
                attributes: vec![FieldValue::Integer(number), FieldValue::Text(format!("zone {k}"))],
            });
        }
        let inputs = [
            "left.parquet",
            "left.geojson",
            #[cfg(feature = "sqlite")]
            "left.gpkg",
        ];
        inputs.iter().for_each(|name| crate::write_vector(std::slice::from_ref(&left), &path(name), &Default::default()).unwrap());
        let right = crate::open_vector(&path("right.parquet"), &Default::default()).unwrap().into_resolved_layers().remove(0);
        let columns: Vec<&str> = [
            "id",
            "embedding",
            "tags",
            "small",
            "unsigned",
            "single",
            "at",
            "price",
            "kind",
            "raw",
            "props.a",
            "props.b",
            "props.none",
            "code",
        ]
        .to_vec();
        let few = Translate { select: Some(vec!["zone".into()]), where_clause: Some("small < 3".into()), ..Translate::default() };
        for (input, how) in inputs.iter().flat_map(|i| [(i, JoinType::Inner), (i, JoinType::Left)]) {
            let join = SpatialJoin::from_parquet(&path("right.parquet"), &Default::default(), SpatialPredicate::Intersects, how).unwrap();
            let mut pairs: Vec<(usize, Option<usize>)> = Vec::new();
            for (k, (x0, x1)) in zones.into_iter().enumerate() {
                let found: Vec<_> = (0..ROWS).filter(|&i| has_geometry(i) && x0 < i as f64 && (i as f64) < x1).collect();
                pairs.extend(found.iter().map(|&i| (k, Some(i))));
                if found.is_empty() && how == JoinType::Left {
                    pairs.push((k, None));
                }
            }
            for (translate, chunk_size, lco) in [
                (Translate::default(), 2, ("COMPRESSION", "ZSTD")),
                (Translate::default(), crate::stream::DEFAULT_CHUNK, ("GEOMETRY_ENCODING", "GEOARROW")),
                (Translate::default(), 2, ("ROW_GROUP_SIZE", "7")),
                (few.clone(), 30, ("COMPRESSION", "SNAPPY")),
                (Translate::default(), 2, ("SORT_BY_BBOX", "YES")),
            ] {
                let what = format!("{input}, {how:?}, chunks of {chunk_size}, {lco:?}");
                let selected = translate.select.is_some();
                // Sorted alone, the features of another format have the types of a layer.
                let keeps = lco.0 != "SORT_BY_BBOX" || *input == "left.parquet";
                let mut options =
                    ConvertOptions { translate: Translate { join: Some(join.clone()), ..translate }, chunk_size, ..Default::default() };
                options.open.spatial_filter = options.translate.read_filter(input);
                options.write.parquet.set(lco.0, lco.1).unwrap();
                convert(&path(input), &path("out.parquet"), &options).unwrap_or_else(|e| panic!("{what}: {e}"));
                let written = read(&path("out.parquet"));
                let of = |name: &str| written.column_by_name(name).unwrap_or_else(|| panic!("{what}: {name}"));
                let name = |c: &str| if c == "small" && !selected { "small_right".to_string() } else { c.to_string() };
                let mut names: Vec<String> = if selected { vec!["zone".into()] } else { vec!["small".into(), "zone".into()] };
                names.extend(columns.iter().map(|c| name(c)).chain(["geometry", "geometry_bbox"].map(String::from)));
                assert_eq!(written.schema().fields().iter().map(|f| f.name().clone()).collect::<Vec<_>>(), names, "{what}");
                let (zone, id) = (of("zone").as_any().downcast_ref::<StringArray>().unwrap(), of("id"));
                let id = id.as_any().downcast_ref::<Int64Array>().unwrap();
                let got: Vec<(usize, Option<usize>)> = (0..written.num_rows())
                    .map(|r| (zone.value(r)[5..].parse().unwrap(), id.is_valid(r).then(|| id.value(r) as usize)))
                    .collect();
                let mut expected = pairs.clone();
                expected.retain(|(k, _)| !selected || *k < 3);
                let mut sorted = got.clone();
                if lco.0 == "SORT_BY_BBOX" {
                    sorted.sort_unstable();
                }
                assert_eq!(sorted, expected, "{what}");
                let rows = UInt32Array::from_iter(got.iter().map(|(_, i)| i.map(|i| i as u32)));
                for c in columns.iter().filter(|_| keeps) {
                    let column = if *c == "code" { Arc::new(codes.clone()) } else { written_column(&source, c) };
                    let expected = arrow_select::take::take(&column, &rows, None).unwrap();
                    let got = of(&name(c));
                    assert_eq!(got.data_type(), expected.data_type(), "{what}: {c}");
                    assert_eq!(got, &expected, "{what}: {c}");
                }
            }
            for out in [
                "out.geojson",
                "out.csv",
                #[cfg(feature = "sqlite")]
                "out.gpkg",
            ] {
                let read = [join.clone(), SpatialJoin::new(&right, SpatialPredicate::Intersects, how)].map(|join| {
                    let options = ConvertOptions { translate: Translate { join: Some(join), ..Default::default() }, ..Default::default() };
                    convert(&path(input), &path(out), &options).unwrap();
                    crate::open_vector(&path(out), &Default::default()).unwrap().into_resolved_layers()
                });
                assert_eq!(read[0][0].features.len(), pairs.len(), "{input}, {how:?}, {out}");
                let [a, b] = read.each_ref().map(|l| format!("{:?} {:?}", l[0].schema.fields(), l[0].features));
                assert_eq!(a, b, "{input}, {how:?}, {out}");
            }
        }
        // Another format has no columns to keep, nor has a file that is not there.
        let keep = |name: &str| SpatialJoin::from_parquet(&path(name), &Default::default(), SpatialPredicate::Intersects, JoinType::Inner);
        assert!(keep("left.geojson").is_none() && keep("missing.parquet").is_none());
    }

    /// Locating rows directly avoids building an interleaved Arrow array, so repeated large text or
    /// binary values whose combined bytes exceed Arrow's 2 GB `i32` offset limit still succeed.
    #[test]
    fn locate_handles_repeated_large_strings_beyond_i32_offsets() {
        let payload = "x".repeat(300_000);
        let text: ArrayRef = Arc::new(StringArray::from(vec![payload.as_str()]));
        let bytes: ArrayRef = Arc::new(BinaryArray::from(vec![payload.as_bytes()]));
        let stored = super::StoredColumns::new(vec![
            (vec![0], Field::new("text", DataType::Utf8, true)),
            (vec![1], Field::new("bytes", DataType::Binary, true)),
        ])
        .unwrap();
        stored.push_rows(0, 1, vec![text, bytes]);
        // 8,000 * 300,000 = 2.4 GB > i32::MAX, which overflows `gather` (`interleave_bytes`).
        let located = stored.locate((0..8_000).map(|i| (i % 10 != 0).then_some(0))).unwrap();
        assert_eq!(located.batches.len(), 1);
        assert_eq!(located.positions.len(), 8_000);
        assert_eq!(located.positions[0], None);
        assert_eq!(located.positions[1], Some((0, 0)));
        assert_eq!(located.batches[0][0].as_any().downcast_ref::<StringArray>().unwrap().value(0).len(), 300_000);
        assert_eq!(located.batches[0][1].as_any().downcast_ref::<BinaryArray>().unwrap().value(0).len(), 300_000);
    }

    /// Record batches in memory are written with the values and types they have, in any row group size,
    /// order and encoding of the geometries, to a new file or in place of one.
    #[test]
    fn written_batches_keep_their_types_and_values() {
        use crate::arrow::write_geoparquet;
        use crate::ops::vector_filter::WriteMode;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        write_source(&path("in.parquet"), &source());
        let (source, source_types) = (read(&path("in.parquet")), stored_types(&path("in.parquet")));
        let batches: Vec<_> = (0..ROWS).step_by(37).map(|i| source.slice(i, 37.min(ROWS - i))).collect();
        let lcos: [&[(&str, &str)]; 6] = [
            &[],
            &[("COMPRESSION", "ZSTD"), ("ROW_GROUP_SIZE", "7")],
            &[("SORT_BY_BBOX", "YES"), ("ROW_GROUP_SIZE", "30")],
            &[("GEOMETRY_ENCODING", "GEOARROW"), ("ROW_GROUP_SIZE", "50")],
            &[("GEOMETRY_ENCODING", "GEOARROW"), ("SORT_BY_BBOX", "YES")],
            &[("USE_PARQUET_GEO_TYPES", "ONLY")],
        ];
        let crs = SpatialRef::from_epsg(3857).unwrap();
        let out = path("out.parquet");
        for (lco, mode) in lcos.iter().flat_map(|lco| [(lco, WriteMode::Create), (lco, WriteMode::Overwrite)]) {
            let what = format!("{lco:?}, {mode:?}");
            let mut options = crate::VectorWriteOptions::default();
            lco.iter().for_each(|(k, v)| assert!(options.parquet.set(k, v).unwrap()));
            assert!(write_geoparquet(&source.schema(), &batches, &out, Some(&crs), &options, mode).unwrap(), "{what}");
            let written = read(&out);
            let ids = written.column_by_name("id").unwrap().as_any().downcast_ref::<Int64Array>().unwrap().values().to_vec();
            // Where each row of the source is.
            let mut at: Vec<u32> = (0..ROWS as u32).collect();
            at.sort_by_key(|&i| ids[i as usize]);
            assert_eq!(options.parquet.sort_by_bbox, !ids.is_sorted(), "{what}");
            for f in source.schema().fields().iter().filter(|f| f.name() != "geometry") {
                let got =
                    arrow_select::take::take(written.column_by_name(f.name()).unwrap(), &UInt32Array::from(at.clone()), None).unwrap();
                assert_eq!(&got, source.column_by_name(f.name()).unwrap(), "{what}: {}", f.name());
            }
            for (c, stored) in stored_types(&out).iter().filter(|(c, _)| !c.starts_with("geometry")) {
                assert_eq!(Some(stored), source_types.get(c), "{what}: {c}");
            }
            let layer = crate::open_vector(&out, &Default::default()).unwrap().layers.remove(0);
            assert_eq!(layer.crs_epsg(), Some(3857), "{what}");
            for (f, id) in layer.features.iter().zip(ids) {
                let points = (0..=id % 2).map(|k| Coord::xy(id as f64, k as f64)).collect();
                assert_eq!(f.geometry, Some(Geometry::MultiPoint(points)), "{what}");
            }
        }
    }

    /// What a GeoParquet file cannot hold as it is is left to the caller, and nothing is written.
    #[test]
    fn batches_whose_types_cannot_be_kept_are_not_written() {
        use crate::arrow::write_geoparquet;
        use crate::ops::vector_filter::WriteMode;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.parquet").to_str().unwrap().to_string();
        let geometry: ArrayRef = Arc::new(BinaryArray::from_iter_values([Geometry::point(1.0, 2.0).to_wkb()]));
        let numbers: ArrayRef = Arc::new(Int64Array::from(vec![1]));
        let write = |columns: Vec<(&str, ArrayRef)>, mode| {
            let fields: Vec<_> = columns.iter().map(|(n, a)| Field::new(*n, a.data_type().clone(), true)).collect();
            let schema = Arc::new(arrow_schema::Schema::new(fields));
            let batch = RecordBatch::try_new(schema.clone(), columns.into_iter().map(|(_, a)| a).collect()).unwrap();
            write_geoparquet(&schema, &[batch], &out, None, &Default::default(), mode).unwrap()
        };
        let days: ArrayRef = Arc::new(Date64Array::from(vec![86_400_000]));
        for columns in [
            vec![("a", days), ("geometry", geometry.clone())],
            vec![("a", numbers.clone()), ("a", numbers.clone()), ("geometry", geometry.clone())],
            vec![("", numbers.clone()), ("geometry", geometry.clone())],
            vec![("geometry", numbers.clone()), ("geom", geometry.clone())],
            vec![("geometry_bbox", numbers.clone()), ("geometry", geometry.clone())],
        ] {
            assert!(!write(columns, WriteMode::Create));
            assert!(!std::path::Path::new(&out).exists());
        }
        assert!(!write(vec![("a", numbers.clone()), ("geometry", geometry.clone())], WriteMode::Append));
        assert!(!std::path::Path::new(&out).exists());
        assert!(write(vec![("a", numbers), ("geometry", geometry)], WriteMode::Create));
    }

    /// Empty batches are still checked against `schema`, and matching empty batches write a valid
    /// 0-row GeoParquet file preserving the attribute column types.
    #[test]
    fn empty_batches_validate_schema_before_writing() {
        use crate::arrow::write_geoparquet;
        use crate::ops::vector_filter::WriteMode;
        let dir = tempfile::tempdir().unwrap();
        let expected = Arc::new(arrow_schema::Schema::new(vec![
            Field::new("a", DataType::Float32, true),
            Field::new("geometry", DataType::Binary, true),
        ]));
        let wrong = Arc::new(arrow_schema::Schema::new(vec![
            Field::new("b", DataType::Utf8, true),
            Field::new("geometry", DataType::Binary, true),
        ]));
        let bad_out = dir.path().join("bad.parquet").to_str().unwrap().to_string();
        let empty_wrong = RecordBatch::new_empty(wrong);
        assert!(write_geoparquet(&expected, &[empty_wrong], &bad_out, None, &Default::default(), WriteMode::Create).is_err());
        assert!(!std::path::Path::new(&bad_out).exists());

        let ok_out = dir.path().join("ok.parquet").to_str().unwrap().to_string();
        let empty_ok = RecordBatch::new_empty(expected.clone());
        assert!(write_geoparquet(&expected, &[empty_ok], &ok_out, None, &Default::default(), WriteMode::Create).unwrap());
        let written = read(&ok_out);
        assert_eq!(written.num_rows(), 0);
        assert_eq!(written.schema().field_with_name("a").unwrap().data_type(), &DataType::Float32);
    }

    /// The lists of reals are beside the features, those of the features of a range too, and the features
    /// have null there. Other lists stay in the features, as do those asked for.
    #[test]
    fn lists_of_reals_are_read_as_the_file_stores_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet").to_str().unwrap().to_string();
        write_source(&path, &source());
        let stored = read(&path);
        let embedding = stored.column_by_name("embedding").unwrap();
        for (skip, max) in [(0, None), (0, Some(9)), (33, None), (61, Some(20)), (ROWS, None)] {
            let options = crate::VectorOpenOptions { skip_features: skip, max_features: max, ..Default::default() };
            let open = || crate::stream::open_layers(&path, &options, 7).unwrap().remove(0);
            let mut late = open();
            late.read_chunk(1).unwrap();
            assert!(late.take_real_lists(&[]).is_none());
            let mut reader = open();
            assert!(reader.take_real_lists(&["EMBEDDING".into()]).is_none());
            let lists = reader.take_real_lists(&[]).unwrap();
            let layer = reader.read_all().unwrap();
            let index = |name: &str| layer.schema.fields().iter().position(|f| f.name == name).unwrap();
            assert_eq!(lists.fields(), [index("embedding")]);
            assert!(layer.features.iter().all(|f| f.attributes[index("embedding")] == crate::FieldValue::Null));
            let rows = max.unwrap_or(ROWS).min(ROWS - skip);
            assert_eq!(layer.features.len(), rows);
            assert_eq!(layer.features.iter().any(|f| f.attributes[index("tags")] != crate::FieldValue::Null), rows > 0);
            let mut at = skip;
            for run in lists.arrays(&layer.features).unwrap() {
                assert_eq!(&run[0], &embedding.slice(at, run[0].len()));
                at += run[0].len();
            }
            assert_eq!(at, skip + rows);
        }
        // Read in chunks, a layer keeps the lists of the chunks not asked for yet only.
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        let lists = reader.take_real_lists(&[]).unwrap();
        assert!(reader.take_real_lists(&[]).is_none());
        let (mut first, mut at) = (None, 0);
        while let Some(chunk) = reader.read_chunk(14).unwrap() {
            for run in lists.arrays(&chunk.features).unwrap() {
                assert_eq!(&run[0], &embedding.slice(at, run[0].len()));
                at += run[0].len();
            }
            first.get_or_insert(chunk);
        }
        assert_eq!(at, ROWS);
        assert!(lists.arrays(&first.unwrap().features).is_err());
        // The lists are those of the fields selected before: no others can be selected after.
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        reader = reader.select_fields(&["embedding".into(), "tags".into()], 7).unwrap();
        assert_eq!(reader.take_real_lists(&[]).unwrap().fields(), [0]);
        assert!(reader.select_fields(&["tags".into()], 7).is_err());
    }

    /// A struct named as a column terrio writes is written as its members: a file with two columns of
    /// one name cannot be read. A geometry column named after a member of a whole struct is allowed,
    /// and a struct whose root name collides with another split struct's flattened member also stays
    /// split into members.
    #[test]
    fn a_struct_named_as_the_geometry_or_covering_column_is_written_as_its_members() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        write_source(&path("in.parquet"), &source());
        let expected_a = (0..ROWS).map(|i| (i % 3 != 0 && i % 5 != 0).then_some(i as i8)).collect::<Int8Array>();
        let expected_b = (0..ROWS).map(|i| (i % 4 != 0 && i % 5 != 0).then(|| i.to_string())).collect::<StringArray>();
        let expected_none = NullArray::new(ROWS);
        for (option, columns) in [("GEOMETRY_NAME", vec!["props", "props_bbox"]), ("COVERING_BBOX_NAME", vec!["props"])] {
            let mut options = ConvertOptions::default();
            options.write.parquet.set(option, "props").unwrap();
            convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap();
            let written = read(&path("out.parquet"));
            let schema = written.schema();
            let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).filter(|n| n.starts_with("props")).collect();
            assert_eq!(names, [vec!["props.a", "props.b", "props.none"], columns].concat());
            assert_eq!(written.column_by_name("props.a").unwrap().as_ref(), &expected_a as &dyn Array);
            assert_eq!(written.column_by_name("props.b").unwrap().as_ref(), &expected_b as &dyn Array);
            assert_eq!(written.column_by_name("props.none").unwrap().as_ref(), &expected_none as &dyn Array);
        }

        // Without `--select`, `props` is written whole, so `props.a` is free for the geometry column.
        let mut options = ConvertOptions::default();
        options.write.parquet.set("GEOMETRY_NAME", "props.a").unwrap();
        convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap();
        let written = read(&path("out.parquet"));
        let schema = written.schema();
        let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).filter(|n| n.starts_with("props")).collect();
        assert_eq!(names, vec!["props", "props.a", "props.a_bbox"]);

        // With `--select props.a`, `props.a` is a top-level column, so `GEOMETRY_NAME=props.a` is rejected.
        options.translate.select = Some(vec!["props.a".into()]);
        assert!(convert(&path("in.parquet"), &path("out.parquet"), &options).is_err());

        // When `props` splits into `props.a`, another struct named `props.a` must also split into
        // `props.a.b` (regardless of column order) so no duplicate `props.a` column is written.
        let geom = source().column_by_name("geometry").unwrap().clone();
        let make_struct = |member: &str, values: Int32Array| -> ArrayRef {
            Arc::new(StructArray::new(Fields::from(vec![Field::new(member, DataType::Int32, true)]), vec![Arc::new(values)], None))
        };
        let a_vals = Int32Array::from_iter((0..ROWS).map(|i| (i % 3 != 0).then_some(i as i32)));
        let b_vals = Int32Array::from_iter((0..ROWS).map(|i| (i % 4 != 0).then_some(i as i32 * 10)));
        for cols in [
            vec![("props", make_struct("a", a_vals.clone())), ("props.a", make_struct("b", b_vals.clone())), ("geometry", geom.clone())],
            vec![("props.a", make_struct("b", b_vals.clone())), ("props", make_struct("a", a_vals.clone())), ("geometry", geom.clone())],
        ] {
            let batch = RecordBatch::try_from_iter_with_nullable(cols.into_iter().map(|(n, a)| (n, a, true))).unwrap();
            write_source(&path("collide.parquet"), &batch);
            let mut options = ConvertOptions::default();
            options.write.parquet.set("GEOMETRY_NAME", "props").unwrap();
            convert(&path("collide.parquet"), &path("out.parquet"), &options).unwrap();
            let written = read(&path("out.parquet"));
            let schema = written.schema();
            let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
            assert_eq!(names.len(), 4);
            assert!(names.contains(&"props.a") && names.contains(&"props.a.b") && names.contains(&"props"));
            assert_eq!(written.column_by_name("props.a").unwrap().as_ref(), &a_vals as &dyn Array);
            assert_eq!(written.column_by_name("props.a.b").unwrap().as_ref(), &b_vals as &dyn Array);
        }
    }

    /// A Date64 column stays a date: the file is written from the features.
    #[test]
    fn files_with_a_date64_column_are_written_from_the_features() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let geometry = source().column_by_name("geometry").unwrap().clone();
        let day: ArrayRef = Arc::new(Date64Array::from_iter((0..ROWS).map(|i| (i % 12 != 0).then_some(i as i64 * 86_400_000))));
        let days = Fields::from(vec![Field::new("day", DataType::Date64, true)]);
        let nested: ArrayRef = Arc::new(StructArray::new(days.clone(), vec![day.clone()], None));
        let expected = Date32Array::from_iter((0..ROWS).map(|i| (i % 12 != 0).then_some(i as i32)));
        let dict_field = Field::new("d", DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Date64)), true);
        assert!(super::StoredColumns::new(vec![(vec![0], dict_field)]).is_none());
        let dict_struct_field =
            Field::new("d", DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Struct(days.clone()))), true);
        assert!(super::StoredColumns::new(vec![(vec![0], dict_struct_field)]).is_none());
        let list_date_field = Field::new("d", DataType::List(Arc::new(Field::new("item", DataType::Date64, true))), true);
        assert!(super::StoredColumns::new(vec![(vec![0], list_date_field)]).is_none());
        let dict: ArrayRef = Arc::new(DictionaryArray::new(Int32Array::from_iter_values((0..ROWS).map(|i| i as i32)), day.clone()));
        for column in [day, nested, dict] {
            let source = RecordBatch::try_from_iter_with_nullable([("d", column, true), ("geometry", geometry.clone(), true)]).unwrap();
            write_source(&path("in.parquet"), &source);
            convert(&path("in.parquet"), &path("out.parquet"), &ConvertOptions::default()).unwrap();
            assert_eq!(read(&path("out.parquet")).column(0).as_ref(), &expected as &dyn Array);
        }
    }

    /// Rows written in the order of their geometries keep their types and values, whatever the chunk
    /// size, the row group size and the filter.
    #[test]
    fn sorted_rows_keep_their_types_and_values() {
        use crate::ops::vector_geom::{SortMethod, sort};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // Points in no order, some at the same place, and rows without a geometry or with an empty one.
        let geometry = BinaryArray::from_iter((0..ROWS).map(|i| match i % 25 {
            3 => None,
            4 => Some(Geometry::MultiPoint(vec![]).to_wkb()),
            _ => Some(Geometry::MultiPoint(vec![Coord::xy((i * 37 % 50) as f64, (i * 61 % 20) as f64)]).to_wkb()),
        }));
        let batch = source();
        let (schema, mut columns) = (batch.schema(), batch.columns().to_vec());
        columns[schema.index_of("geometry").unwrap()] = Arc::new(geometry);
        write_source(&path("in.parquet"), &RecordBatch::try_new(schema, columns).unwrap());
        let (source, source_types) = (read(&path("in.parquet")), stored_types(&path("in.parquet")));
        let layer = crate::open_vector(&path("in.parquet"), &Default::default()).unwrap().layers.remove(0);
        let t = Translate::default;
        let cases: Vec<(&str, Translate)> = vec![
            ("plain", t()),
            ("where", Translate { where_clause: Some("small > 10 AND id < 90".into()), ..t() }),
            ("nothing kept", Translate { where_clause: Some("id < 0".into()), ..t() }),
            #[cfg(feature = "vector-ops")]
            ("clip", Translate { clip: Some(region([10.5, 2.5, 40.5, 15.5])), ..t() }),
        ];
        // With `SORT_BY_BBOX=YES` too, whose order is Hilbert's.
        for (method, by_bbox) in [(SortMethod::Hilbert, false), (SortMethod::StrTree, false), (SortMethod::Hilbert, true)] {
            for (name, translate) in &cases {
                let kept = crate::ops::vector_filter::translate(std::slice::from_ref(&layer), translate).unwrap();
                let ids = sort(&kept[0], method).features.iter().map(|f| f.attributes[0].as_i64().unwrap() as u32).collect::<Vec<_>>();
                assert!(ids.is_empty() || !ids.is_sorted());
                let indices = UInt32Array::from(ids);
                for (chunk_size, group) in [(7, "65536"), (30, "8"), (crate::stream::DEFAULT_CHUNK, "65536")] {
                    let what = format!("{method:?}, {by_bbox}, {name}, chunks of {chunk_size}, groups of {group}");
                    let mut options = ConvertOptions {
                        translate: translate.clone(),
                        chunk_size,
                        sort: (!by_bbox).then_some(method),
                        ..Default::default()
                    };
                    options.write.parquet.sort_by_bbox = by_bbox;
                    options.write.parquet.set("ROW_GROUP_SIZE", group).unwrap();
                    convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap();
                    let written = read(&path("out.parquet"));
                    for (c, stored) in stored_types(&path("out.parquet")).iter().filter(|(c, _)| !c.starts_with("geometry")) {
                        assert_eq!(Some(stored), source_types.get(c), "{what}: {c}");
                    }
                    assert_eq!(written.num_columns(), source.num_columns() + 1, "{what}");
                    for field in source.schema().fields().iter().filter(|f| f.name() != "geometry") {
                        let expected = arrow_select::take::take(source.column_by_name(field.name()).unwrap(), &indices, None).unwrap();
                        assert_eq!(written.column_by_name(field.name()).unwrap(), &expected, "{what}: {}", field.name());
                    }
                }
            }
        }
    }

    /// Files with the same columns are joined with the types and values they store, whatever the number
    /// of files and their CRS, over an existing output too; those whose columns differ, or with a field
    /// naming the source, are joined from their features, as before.
    #[test]
    fn joined_files_keep_the_types_and_values_of_their_columns() {
        use crate::ops::concat::{ConcatMode, ConcatOptions, FieldStrategy, concat_to_file};
        use arrow_array::cast::AsArray;
        use arrow_schema::Schema;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let batch = source();
        // A dictionary of its own in each file, with 8-bit keys.
        let with_class = |batch: &RecordBatch, file: usize| {
            let names = StringArray::from_iter_values((0..90).map(|k| format!("file {file}, class {k}")));
            let keys = Int8Array::from_iter((0..batch.num_rows()).map(|i| (i % 8 != 1).then_some((i * 7 % 90) as i8)));
            let mut fields = batch.schema().fields().to_vec();
            fields.push(Arc::new(Field::new("class", DataType::Dictionary(Box::new(DataType::Int8), Box::new(DataType::Utf8)), true)));
            let mut columns = batch.columns().to_vec();
            columns.push(Arc::new(DictionaryArray::new(keys, Arc::new(names))));
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
        };
        let parts: Vec<RecordBatch> =
            [(0, 35), (35, 0), (35, 1), (36, 64)].iter().enumerate().map(|(k, &(from, n))| with_class(&batch.slice(from, n), k)).collect();
        let names: Vec<String> = (0..parts.len()).map(|k| path(&format!("part{k}.parquet"))).collect();
        parts.iter().zip(&names).for_each(|(part, name)| write_source(name, part));
        // As read back: the source files are written with the names Parquet gives the members of a list.
        let parts: Vec<RecordBatch> = names.iter().map(|name| read(name)).collect();
        let single = ConcatOptions { mode: ConcatMode::Single, ..Default::default() };
        // More files than are kept open.
        let many: Vec<usize> = (0..70).map(|k| [3, 0, 1, 2][k % 4]).collect();
        let web_mercator = crate::crs::SpatialRef::from_epsg(3857).unwrap();
        for (files, options) in [
            (vec![0, 1, 2, 3], single.clone()),
            (vec![3, 0], ConcatOptions { field_strategy: FieldStrategy::Intersection, ..single.clone() }),
            (vec![1, 1], single.clone()),
            (vec![3], single.clone()),
            (many, single.clone()),
            (vec![0, 3], ConcatOptions { dst_crs: Some(web_mercator), ..single.clone() }),
        ] {
            let what = format!("{} files, {:?}, {}", files.len(), options.field_strategy, options.dst_crs.is_some());
            let inputs: Vec<String> = files.iter().map(|&k| names[k].clone()).collect();
            let expected = arrow_select::concat::concat_batches(&parts[0].schema(), files.iter().map(|&k| &parts[k]));
            // The file of the turn before is replaced.
            concat_to_file(&inputs, &[], &path("out.parquet"), &options, &Default::default()).unwrap();
            let (types, source_types) = (stored_types(&path("out.parquet")), stored_types(&names[0]));
            let written = read(&path("out.parquet"));
            for field in batch.schema().fields().iter().filter(|f| f.name() != "geometry") {
                let column = written.column_by_name(field.name()).unwrap();
                assert_eq!(column, expected.as_ref().unwrap().column_by_name(field.name()).unwrap(), "{what}: {}", field.name());
            }
            for (c, t) in types.iter().filter(|(c, _)| !c.starts_with("geometry")) {
                assert_eq!(Some(t), source_types.get(c), "{what}: {c}");
            }
            let layer = crate::open_vector(&path("out.parquet"), &Default::default()).unwrap().layers.remove(0);
            let sources = inputs.iter().map(|i| crate::open_vector(i, &Default::default()).unwrap().layers.remove(0));
            let rows: Vec<crate::Feature> = sources.flat_map(|l| l.features).collect();
            assert_eq!(layer.len(), rows.len(), "{what}");
            let class = layer.schema.fields().iter().position(|f| f.name == "class").unwrap();
            for (row, (f, source)) in layer.features.iter().zip(&rows).enumerate() {
                assert_eq!(f.attributes[class], source.attributes[class], "{what}: row {row}");
                // The first point is at (0, 0), which every CRS here keeps.
                assert_eq!(options.dst_crs.is_none() || row == 0, f.geometry == source.geometry, "{what}: row {row}");
            }
        }
        // A column of another type, one missing, the same in another order, and a field with the source.
        let part = with_class(&batch, 9);
        let (small, last) = (part.schema().index_of("small").unwrap(), part.num_columns() - 1);
        let wider = {
            let (mut fields, mut columns) = (part.schema().fields().to_vec(), part.columns().to_vec());
            fields[small] = Arc::new(Field::new("small", DataType::Int16, true));
            columns[small] =
                Arc::new(part.column(small).as_primitive::<arrow_array::types::Int8Type>().unary::<_, types::Int16Type>(i16::from));
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
        };
        let without = part.project(&(0..=last).filter(|&i| i != small).collect::<Vec<_>>()).unwrap();
        let reversed = part.project(&(0..=last).rev().collect::<Vec<_>>()).unwrap();
        let labelled = ConcatOptions { source_layer_field_name: Some("from".into()), ..single.clone() };
        for (what, other, options) in
            [("type", wider, &single), ("missing", without, &single), ("order", reversed, &single), ("label", part.clone(), &labelled)]
        {
            write_source(&path("other.parquet"), &other);
            for inputs in [[names[3].clone(), path("other.parquet")], [path("other.parquet"), names[3].clone()]] {
                concat_to_file(&inputs, &[], &path("out.parquet"), options, &Default::default()).unwrap();
                let written = read(&path("out.parquet"));
                assert_eq!(written.num_rows(), 164, "{what}");
                assert_eq!(written.column_by_name("small").unwrap().data_type(), &DataType::Int32, "{what}");
                let ids = written.column_by_name("id").unwrap().as_primitive::<arrow_array::types::Int64Type>().values().to_vec();
                let (a, b): (Vec<i64>, Vec<i64>) = ((36..100).collect(), (0..100).collect());
                assert_eq!(ids, if inputs[0] == names[3] { [a, b].concat() } else { [b, a].concat() }, "{what}");
            }
        }
    }

    /// Joining files larger than one stream chunk keeps stored column types and row alignment
    /// across chunk and batch boundaries.
    #[test]
    fn joined_multi_chunk_files_keep_types_and_alignment() {
        use crate::ops::concat::{ConcatMode, ConcatOptions, concat_to_file};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let make = |rows: std::ops::Range<usize>| {
            let point = Geometry::Point(Coord::xy(1.0, 2.0)).to_wkb();
            let columns: [(&str, ArrayRef); 3] = [
                ("small", Arc::new(Int8Array::from_iter_values(rows.clone().map(|i| (i % 120) as i8)))),
                ("score", Arc::new(Float32Array::from_iter_values(rows.clone().map(|i| i as f32 * 0.25)))),
                ("geometry", Arc::new(BinaryArray::from_iter_values(rows.map(|_| point.as_slice())))),
            ];
            RecordBatch::try_from_iter_with_nullable(columns.map(|(n, a)| (n, a, true))).unwrap()
        };
        let write_large = |name: &str, batch: &RecordBatch, group: usize| {
            let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry",
                "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}}});
            let props = parquet::file::properties::WriterProperties::builder()
                .set_max_row_group_row_count(Some(group))
                .set_key_value_metadata(Some(vec![parquet::file::metadata::KeyValue::new("geo".into(), geo.to_string())]));
            let mut w =
                parquet::arrow::ArrowWriter::try_new(std::fs::File::create(name).unwrap(), batch.schema(), Some(props.build())).unwrap();
            w.write(batch).unwrap();
            w.close().unwrap();
        };
        // Two row groups of 35,000 rows so the second spans DEFAULT_CHUNK (65,536).
        let first_n = crate::stream::DEFAULT_CHUNK + 4_464;
        let second_n = 500;
        let (a, b) = (make(0..first_n), make(first_n..first_n + second_n));
        let (p0, p1, out) = (path("a.parquet"), path("b.parquet"), path("out.parquet"));
        write_large(&p0, &a, 35_000);
        write_large(&p1, &b, 500);
        let options = ConcatOptions { mode: ConcatMode::Single, ..Default::default() };
        concat_to_file(&[p0, p1], &[], &out, &options, &Default::default()).unwrap();
        let written = read(&out);
        assert_eq!(written.num_rows(), first_n + second_n);
        assert_eq!(written.column_by_name("small").unwrap().data_type(), &DataType::Int8);
        assert_eq!(written.column_by_name("score").unwrap().data_type(), &DataType::Float32);
        let expected = arrow_select::concat::concat_batches(&a.schema(), [&a, &b]).unwrap();
        assert_eq!(written.column_by_name("small").unwrap(), expected.column_by_name("small").unwrap());
        assert_eq!(written.column_by_name("score").unwrap(), expected.column_by_name("score").unwrap());
    }

    /// A dictionary column (a pandas `category`) whose keys are too small for the values of several
    /// batches put together is sorted too: it stays a dictionary, with 32-bit keys, and in a list it is
    /// written from the features.
    #[test]
    fn sorted_dictionaries_with_small_keys_keep_their_values() {
        use crate::ops::vector_geom::SortMethod;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        const PART: usize = 100;
        let value = |part: usize, i: usize| (!i.is_multiple_of(9)).then(|| format!("part {part}, value {}", i * 7 % PART));
        // One dictionary for the whole file, or another in each part.
        for (parts, same) in [(8, true), (3, false)] {
            let text = |row: usize| value(if same { 0 } else { row / PART }, row % PART);
            let batch = |part: usize, listed: bool| {
                let names =
                    LargeStringArray::from_iter_values((0..PART).map(|k| format!("part {}, value {k}", if same { 0 } else { part })));
                let keys = Int8Array::from_iter((0..PART).map(|i| (!i.is_multiple_of(9)).then_some((i * 7 % PART) as i8)));
                let kind: ArrayRef = Arc::new(DictionaryArray::new(keys, Arc::new(names)));
                let kind: ArrayRef = if listed {
                    let field = Arc::new(Field::new("item", kind.data_type().clone(), true));
                    Arc::new(ListArray::new(field, arrow_buffer::OffsetBuffer::from_lengths([1; PART]), kind, None))
                } else {
                    kind
                };
                let rows = (part * PART..).take(PART);
                let point = |i: usize| Geometry::MultiPoint(vec![Coord::xy((i * 37 % 50) as f64, (i * 61 % 20) as f64)]).to_wkb();
                let columns: [(&str, ArrayRef); 3] = [
                    ("id", Arc::new(Int64Array::from_iter_values(rows.clone().map(|i| i as i64)))),
                    ("kind", kind),
                    ("geometry", Arc::new(BinaryArray::from_iter_values(rows.map(point)))),
                ];
                RecordBatch::try_from_iter_with_nullable(columns.map(|(name, array)| (name, array, true))).unwrap()
            };
            for (method, listed) in [(SortMethod::Hilbert, false), (SortMethod::StrTree, false), (SortMethod::Hilbert, true)] {
                let what = format!("{parts} parts, same dictionary {same}, {method:?}, in a list {listed}");
                write_batches(&path("in.parquet"), &(0..parts).map(|part| batch(part, listed)).collect::<Vec<_>>());
                let options = ConvertOptions { sort: Some(method), ..Default::default() };
                convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap_or_else(|e| panic!("{what}: {e}"));
                let written = read(&path("out.parquet"));
                let kind = written.column_by_name("kind").unwrap();
                assert_eq!(matches!(kind.data_type(), DataType::Dictionary(..)), !listed, "{what}: {}", kind.data_type());
                let layer = crate::open_vector(&path("out.parquet"), &Default::default()).unwrap().layers.remove(0);
                assert_eq!(layer.len(), parts * PART, "{what}");
                assert!(!layer.features.is_sorted_by_key(|f| f.attributes[0].as_i64()), "{what}");
                for f in &layer.features {
                    let row = f.attributes[0].as_i64().unwrap() as usize;
                    let expected = text(row);
                    let got = f.attributes[1].as_str();
                    if listed {
                        assert!(got.is_some_and(|got| got.contains(expected.as_deref().unwrap_or("null"))), "{what}, row {row}: {got:?}");
                    } else {
                        assert_eq!(got, expected.as_deref(), "{what}, row {row}");
                    }
                }
            }
        }
    }

    /// Rows sorted by bounding box leave the `geo` metadata as it is unsorted, in WKB and in GeoArrow, and
    /// are refused when they, with their columns, would take more than half the memory.
    #[test]
    fn rows_sorted_by_bbox_keep_the_metadata_and_the_memory_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        // Multipoints far away come before points near the origin, as the types are listed.
        let geometry = BinaryArray::from_iter_values((0..ROWS).map(|i| {
            let c = Coord::xy((ROWS - i) as f64, (i * 61 % 20) as f64);
            if i < 50 { Geometry::MultiPoint(vec![c]).to_wkb() } else { Geometry::Point(c).to_wkb() }
        }));
        let batch = source();
        let (schema, mut columns) = (batch.schema(), batch.columns().to_vec());
        columns[schema.index_of("geometry").unwrap()] = Arc::new(geometry);
        write_source(&path("in.parquet"), &RecordBatch::try_new(schema, columns).unwrap());
        let convert_with = |encoding: &str, sorted: bool| {
            let mut options = ConvertOptions { chunk_size: 30, ..Default::default() };
            options.write.parquet.set("GEOMETRY_ENCODING", encoding).unwrap();
            options.write.parquet.sort_by_bbox = sorted;
            convert(&path("in.parquet"), &path("out.parquet"), &options)
        };
        let geo = || {
            let meta = ArrowReaderMetadata::load(&std::fs::File::open(path("out.parquet")).unwrap(), Default::default()).unwrap();
            let pairs = meta.metadata().file_metadata().key_value_metadata().unwrap().clone();
            let text = pairs.into_iter().find(|kv| kv.key == "geo").unwrap().value.unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        for encoding in ["WKB", "GEOARROW"] {
            convert_with(encoding, false).unwrap();
            let (plain, first) = (geo(), read(&path("out.parquet")).column(0).clone());
            convert_with(encoding, true).unwrap();
            assert_eq!(geo(), plain, "{encoding}");
            let sorted = read(&path("out.parquet"));
            assert_ne!(sorted.column(0), &first, "{encoding}");
            assert_eq!(sorted.column_by_name("small").unwrap().data_type(), &DataType::Int8, "{encoding}");
        }
        std::fs::remove_file(path("out.parquet")).unwrap();
        let limited = |bytes| crate::dataset::fallible::with_usable_memory(Some(bytes), || convert_with("WKB", true));
        // A row takes about 900 bytes: its feature, and its columns counted twice.
        let refused = limited(100_000).unwrap_err();
        assert!(matches!(&refused, crate::Error::ResourceLimit(m) if m.contains("SORT_BY_BBOX")), "{refused}");
        assert!(!std::path::Path::new(&path("out.parquet")).exists());
        limited(400_000).unwrap();
    }

    /// Operations that renumber the features or add fields to them are written from the features, as
    /// before.
    #[test]
    fn conversions_that_do_not_keep_the_rows_write_the_values_of_the_features() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        write_source(&path("in.parquet"), &source());
        for (op, rows) in [(GeometryOp::Singlepart, 150), (GeometryOp::Vertices, 150), (GeometryOp::Validity, 100)] {
            let options =
                ConvertOptions { translate: Translate { geometry_op: Some(op.clone()), ..Default::default() }, ..Default::default() };
            convert(&path("in.parquet"), &path("out.parquet"), &options).unwrap();
            let written = read(&path("out.parquet"));
            assert_eq!(written.num_rows(), rows, "{op:?}");
            let small = written.column_by_name("unsigned").unwrap();
            assert_eq!((small.null_count(), small.data_type()), (0, &DataType::Int32), "{op:?}");
        }
    }

    /// The rows of the chunks written are dropped, also when none of a chunk's features is kept.
    #[test]
    fn rows_written_or_filtered_out_are_dropped() {
        let stored = super::StoredColumns::new(vec![(vec![0], Field::new("n", DataType::Int32, true))]).unwrap();
        let feature = |fid| Some(crate::Feature { fid, geometry: None, attributes: vec![] });
        // A batch of the rows `fids` of which a filter kept those from `first` on.
        let push = |fids: std::ops::Range<u64>, first: u64| {
            let array: ArrayRef = Arc::new(Int32Array::from_iter_values(fids.clone().map(|f| f as i32)));
            let column = super::NestedArray { array, parent_nulls: None };
            stored.push(&fids.map(|fid| if fid < first { None } else { feature(fid) }).collect::<Vec<_>>(), &[column]).unwrap()
        };
        push(0..10, 0);
        push(10..20, 0);
        assert_eq!(push(20..40, 30), 4, "the bytes of a row kept");
        assert_eq!(push(40..50, 50), 0);
        assert_eq!(stored.bytes(), 120);
        stored.drop_before(12);
        assert_eq!(stored.queue().rows.len(), 2);
        assert_eq!(stored.bytes(), 80);
        let features = [17, 19, 19, 30, 31].map(|fid| feature(fid).unwrap());
        let parts = stored.split(&features);
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [3, 2]);
        assert_eq!(stored.columns(parts[0]).unwrap()[0].as_ref(), &Int32Array::from(vec![17, 19, 19]) as &dyn Array);
        assert_eq!(stored.columns(parts[1]).unwrap()[0].as_ref(), &Int32Array::from(vec![30, 31]) as &dyn Array);
        assert!(stored.columns(&[feature(25).unwrap()]).is_err());
        stored.drop_before(30);
        assert_eq!(stored.queue().rows.len(), 1);
        assert_eq!(stored.bytes(), 40);
    }

    /// A sparse contiguous subset of a large batch is compacted instead of pinning the full
    /// source buffer, while a dense contiguous slice reuses it without copying.
    #[test]
    fn sparse_contiguous_rows_compact_source_buffers() {
        let n = 1024usize;
        let stored = super::StoredColumns::new(vec![(vec![0], Field::new("n", DataType::Int32, true))]).unwrap();
        let array: ArrayRef = Arc::new(Int32Array::from_iter_values(0..n as i32));
        let full_bytes = array.get_buffer_memory_size();
        let features: Vec<_> = (0..n as u64).map(|fid| Some(crate::Feature { fid, geometry: None, attributes: vec![] })).collect();
        stored.push(&features, &[super::NestedArray { array, parent_nulls: None }]).unwrap();

        let sparse = [crate::Feature { fid: 500, geometry: None, attributes: vec![] }];
        let sparse_col = stored.columns(&sparse).unwrap().pop().unwrap();
        assert_eq!(sparse_col.as_ref(), &Int32Array::from(vec![500]) as &dyn Array);
        assert!(sparse_col.get_buffer_memory_size() < full_bytes / 4, "sparse slice retained full buffer");

        let dense: Vec<_> = (0..n as u64 / 2).map(|fid| crate::Feature { fid, geometry: None, attributes: vec![] }).collect();
        let dense_col = stored.columns(&dense).unwrap().pop().unwrap();
        assert_eq!(dense_col.get_buffer_memory_size(), full_bytes, "dense contiguous slice should avoid copying");
    }
}
