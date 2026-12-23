//! FlatGeobuf features decoded straight into Arrow columns.
//!
//! [`super::decode_feature`] followed by [`ArrowEncoder::encode`] gives the same record batch; here
//! no [`crate::Feature`] is built on the way: the properties go from the file's bytes to their
//! columns, and the coordinates, which FlatGeobuf and WKB both store as little-endian doubles, are
//! copied as they are.

use super::{FgbGeometry, FgbHeader, FgbType, bad, to_geometry, validate_geometry, verifier};
use crate::Error;
use crate::arrow::{ArrowEncoder, Kind};
use crate::drivers::vector::datetime;
use crate::drivers::vector::wkb::write_iso_wkb;
use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder, TimestampMillisecondBuilder};
use arrow_array::{ArrayRef, BinaryArray, Int64Array, RecordBatch};
use flatgeobuf::ColumnType;
use std::sync::Arc;

/// A column being filled, with the type of the file's column it is read from.
enum Column {
    Int64(Int64Builder, ColumnType),
    Float64(Float64Builder, ColumnType),
    Bool(BooleanBuilder),
    Text(StringBuilder),
    Binary(BinaryBuilder),
    Timestamp(TimestampMillisecondBuilder, bool),
}

impl Column {
    /// A column of `kind` for a file's column of type `t`; `None` when the two are not one of the
    /// pairs a FlatGeobuf header gives.
    fn new(kind: Kind, t: ColumnType, rows: usize) -> Option<Self> {
        let text = matches!(t, ColumnType::String | ColumnType::Json | ColumnType::DateTime);
        Some(match kind {
            Kind::Int64 if fixed_size(t).is_some() && !matches!(t, ColumnType::Bool | ColumnType::Float | ColumnType::Double) => {
                Self::Int64(Int64Builder::with_capacity(rows), t)
            }
            Kind::Float64 if matches!(t, ColumnType::Float | ColumnType::Double) => Self::Float64(Float64Builder::with_capacity(rows), t),
            Kind::Bool if t == ColumnType::Bool => Self::Bool(BooleanBuilder::with_capacity(rows)),
            Kind::Utf8 | Kind::Json if text => Self::Text(StringBuilder::with_capacity(rows, 0)),
            Kind::Binary if t == ColumnType::Binary => Self::Binary(BinaryBuilder::with_capacity(rows, 0)),
            Kind::Timestamp { utc } if t == ColumnType::DateTime => Self::Timestamp(TimestampMillisecondBuilder::with_capacity(rows), utc),
            _ => return None,
        })
    }

    /// Appends a value from its bytes in a feature's properties; a null without them.
    fn append(&mut self, value: Option<&[u8]>) {
        match self {
            Self::Int64(b, t) => b.append_option(value.map(|v| integer(v, *t))),
            Self::Float64(b, ColumnType::Float) => b.append_option(value.map(|v| f64::from(f32::from_le_bytes(array(v))))),
            Self::Float64(b, _) => b.append_option(value.map(|v| f64::from_le_bytes(array(v)))),
            Self::Bool(b) => b.append_option(value.map(|v| v != [0])),
            Self::Text(b) => b.append_option(value.map(String::from_utf8_lossy)),
            Self::Binary(b) => b.append_option(value),
            Self::Timestamp(b, _) => b.append_option(value.and_then(|v| datetime::parse_datetime(&String::from_utf8_lossy(v)))),
        }
    }

    fn finish(self) -> ArrayRef {
        match self {
            Self::Int64(mut b, _) => Arc::new(b.finish()),
            Self::Float64(mut b, _) => Arc::new(b.finish()),
            Self::Bool(mut b) => Arc::new(b.finish()),
            Self::Text(mut b) => Arc::new(b.finish()),
            Self::Binary(mut b) => Arc::new(b.finish()),
            Self::Timestamp(mut b, utc) => {
                let a = b.finish();
                Arc::new(if utc { a.with_timezone("UTC") } else { a })
            }
        }
    }
}

/// The first `N` bytes of a value, whose size [`fixed_size`] gave.
fn array<const N: usize>(v: &[u8]) -> [u8; N] {
    v.first_chunk().copied().unwrap_or([0; N])
}

fn integer(v: &[u8], t: ColumnType) -> i64 {
    match t {
        ColumnType::Byte => i64::from(i8::from_le_bytes(array(v))),
        ColumnType::UByte => i64::from(u8::from_le_bytes(array(v))),
        ColumnType::Short => i64::from(i16::from_le_bytes(array(v))),
        ColumnType::UShort => i64::from(u16::from_le_bytes(array(v))),
        ColumnType::Int => i64::from(i32::from_le_bytes(array(v))),
        ColumnType::UInt => i64::from(u32::from_le_bytes(array(v))),
        // Values of `ULong` beyond `i64::MAX` wrap, as `read_properties` reads them.
        _ => i64::from_le_bytes(array(v)),
    }
}

/// The size of a value of a fixed-size column type; `None` for those stored with their length.
fn fixed_size(t: ColumnType) -> Option<usize> {
    Some(match t {
        ColumnType::Byte | ColumnType::UByte | ColumnType::Bool => 1,
        ColumnType::Short | ColumnType::UShort => 2,
        ColumnType::Int | ColumnType::UInt | ColumnType::Float => 4,
        ColumnType::Long | ColumnType::ULong | ColumnType::Double => 8,
        _ => return None,
    })
}

/// Finds the bytes of each column's value in a feature's properties, the last of a column that
/// occurs twice, as [`super::read_properties`] keeps it.
fn find_values<'a>(mut b: &'a [u8], columns: &[ColumnType], out: &mut [Option<&'a [u8]>]) -> std::result::Result<(), String> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> std::result::Result<&'a [u8], String> {
        let (head, tail) = b.split_at_checked(n).ok_or("truncated properties")?;
        *b = tail;
        Ok(head)
    }
    out.fill(None);
    while !b.is_empty() {
        let i = usize::from(u16::from_le_bytes(array(take(&mut b, 2)?)));
        let t = *columns.get(i).ok_or_else(|| format!("column {i} out of range"))?;
        let n = match fixed_size(t) {
            Some(n) => n,
            None => u32::from_le_bytes(array(take(&mut b, 4)?)) as usize,
        };
        out[i] = Some(take(&mut b, n)?);
    }
    Ok(())
}

/// Whether [`record_batch`] can fill the columns of `enc` from a file's features: its fields are the
/// file's columns `keep` and its geometries are WKB.
pub(crate) fn fits(enc: &ArrowEncoder, h: &FgbHeader, keep: Option<&[usize]>) -> bool {
    enc.is_wkb() && new_columns(enc, h, keep, 0).is_some()
}

/// The columns of `enc`, each with the index of the file's column it is read from.
fn new_columns(enc: &ArrowEncoder, h: &FgbHeader, keep: Option<&[usize]>, rows: usize) -> Option<Vec<(usize, Column)>> {
    let sources: Vec<usize> = keep.map_or_else(|| (0..h.columns.len()).collect(), <[usize]>::to_vec);
    if sources.len() != enc.kinds().len() {
        return None;
    }
    sources.into_iter().zip(enc.kinds()).map(|(i, &kind)| Some((i, Column::new(kind, *h.columns.get(i)?, rows)?))).collect()
}

/// The record batch `enc` encodes of the features whose size-prefixed flatbuffers start at `starts`
/// in `data`, the first being feature `first` of the file, with the file's columns `keep` (or all
/// columns when `keep` is `None`).
pub(crate) fn record_batch(
    data: &[u8],
    starts: &[usize],
    h: &FgbHeader,
    keep: Option<&[usize]>,
    first: u64,
    enc: &ArrowEncoder,
) -> std::result::Result<RecordBatch, (usize, Error)> {
    let rows = starts.len();
    let mut columns = new_columns(enc, h, keep, rows).ok_or_else(|| (0, bad("columns differ from the schema")))?;
    let mut values = vec![None; h.columns.len()];
    let mut wkb = Vec::with_capacity(starts.first().map_or(0, |start| data.len() - start));
    let mut offsets = Vec::with_capacity(rows + 1);
    offsets.push(0i32);
    let mut valid = Vec::with_capacity(rows);
    for (k, &start) in starts.iter().enumerate() {
        let fid = first + k as u64;
        let fbuf = &data[start..starts.get(k + 1).copied().unwrap_or(data.len())];
        let f = flatgeobuf::size_prefixed_root_as_feature_with_opts(&verifier(fbuf.len()), fbuf)
            .map_err(|e| (k, bad(&format!("feature {fid}: {e}"))))?;
        valid.push(match f.geometry() {
            Some(g) => {
                validate_geometry(&g, h, &mut fbuf.len().max(1024)).map_err(|e| (k, e))?;
                write_wkb(&mut wkb, &g, h)
            }
            None => false,
        });
        offsets.push(i32::try_from(wkb.len()).map_err(|_| (k, Error::Unsupported("geometries too large for one Arrow batch".into())))?);
        find_values(f.properties().map_or(&[], |p| p.bytes()), &h.columns, &mut values)
            .map_err(|e| (k, bad(&format!("feature {fid}: {e}"))))?;
        for (i, column) in &mut columns {
            column.append(values[*i]);
        }
    }
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(columns.len() + 2);
    if enc.has_fid() {
        arrays.push(Arc::new(Int64Array::from_iter_values((0..rows as u64).map(|k| (first + k) as i64))));
    }
    arrays.extend(columns.into_iter().map(|(_, c)| c.finish()));
    wkb.shrink_to_fit();
    let nulls = valid.contains(&false).then(|| arrow_buffer::NullBuffer::from(valid));
    let geometry = BinaryArray::try_new(arrow_buffer::OffsetBuffer::new(offsets.into()), wkb.into(), nulls);
    arrays.push(Arc::new(geometry.map_err(|e| (0, Error::InvalidData(format!("Arrow: {e}"))))?));
    RecordBatch::try_new(enc.schema(), arrays).map_err(|e| (0, Error::InvalidData(format!("Arrow: {e}"))))
}

/// Appends a checked geometry as ISO WKB, the bytes [`crate::vector::to_wkb`] gives for what
/// [`to_geometry`] makes of it; `false`, with nothing appended, for one that is null.
fn write_wkb(out: &mut Vec<u8>, g: &FgbGeometry, h: &FgbHeader) -> bool {
    let t = if h.geometry_type == FgbType::Unknown { g.type_() } else { h.geometry_type };
    match t {
        // Coordinates interleaved from several vectors, and members of mixed types, go through a
        // `Geometry`.
        _ if h.has_z || h.has_m => return write_decoded(out, g, h),
        FgbType::Point => {
            let Some(c) = xy(g).first() else { return false };
            header(out, 1);
            out.extend_from_slice(c);
        }
        FgbType::LineString => {
            header(out, 2);
            line(out, xy(g));
        }
        FgbType::Polygon => {
            header(out, 3);
            polygon(out, xy(g), g);
        }
        FgbType::MultiPoint => {
            header(out, 4);
            count(out, xy(g).len());
            for c in xy(g) {
                header(out, 1);
                out.extend_from_slice(c);
            }
        }
        FgbType::MultiLineString => {
            header(out, 5);
            count(out, parts(xy(g), g).count());
            for cs in parts(xy(g), g) {
                header(out, 2);
                line(out, cs);
            }
        }
        FgbType::MultiPolygon => {
            header(out, 6);
            match g.parts() {
                Some(members) => {
                    count(out, members.len());
                    for p in members {
                        header(out, 3);
                        polygon(out, xy(&p), &p);
                    }
                }
                // A multipolygon of one polygon may be stored without parts.
                None => {
                    count(out, 1);
                    header(out, 3);
                    polygon(out, xy(g), g);
                }
            }
        }
        _ => return write_decoded(out, g, h),
    }
    true
}

fn write_decoded(out: &mut Vec<u8>, g: &FgbGeometry, h: &FgbHeader) -> bool {
    let geometry = to_geometry(g, h.geometry_type, h.has_z, h.has_m, super::Decode::Display);
    geometry.inspect(|g| write_iso_wkb(out, g)).is_some()
}

fn count(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

/// The byte order and type of a two-dimensional geometry.
fn header(out: &mut Vec<u8>, kind: u8) {
    out.extend_from_slice(&[1, kind, 0, 0, 0]);
}

fn line(out: &mut Vec<u8>, cs: &[[u8; 16]]) {
    count(out, cs.len());
    out.extend_from_slice(cs.as_flattened());
}

/// The bytes of a geometry's XY pairs.
fn xy<'a>(g: &FgbGeometry<'a>) -> &'a [[u8; 16]] {
    g.xy().map_or(&[], |xy| xy.bytes().as_chunks().0)
}

/// The coordinates split at the geometry's `ends`, one part when it has at most one, as
/// [`super::split`] splits them.
fn parts<'a>(cs: &'a [[u8; 16]], g: &FgbGeometry<'a>) -> impl Iterator<Item = &'a [[u8; 16]]> + use<'a> {
    let ends = g.ends().filter(|ends| ends.len() > 1);
    let n = ends.map_or(1, |ends| ends.len());
    let end = move |i: usize| ends.map_or(cs.len(), |ends| (ends.get(i) as usize).min(cs.len()));
    (0..n).map(move |i| &cs[if i == 0 { 0 } else { end(i - 1) }..end(i)])
}

/// The rings of a polygon, none when all of them are empty.
fn polygon<'a>(out: &mut Vec<u8>, cs: &'a [[u8; 16]], g: &FgbGeometry<'a>) {
    if parts(cs, g).all(<[_]>::is_empty) {
        return count(out, 0);
    }
    count(out, parts(cs, g).count());
    for ring in parts(cs, g) {
        let [first, middle @ .., last] = ring else {
            line(out, ring);
            continue;
        };
        if !same_position(first, last) {
            // Closed with its first position.
            count(out, ring.len() + 1);
            out.extend_from_slice(ring.as_flattened());
            out.extend_from_slice(first);
        } else if middle.last().is_some_and(|c| !same_position(first, c)) {
            // `open_ring` drops the closing position and the writer repeats the first: the two may
            // differ in the sign of a zero.
            count(out, ring.len());
            out.extend_from_slice(ring[..ring.len() - 1].as_flattened());
            out.extend_from_slice(first);
        } else {
            line(out, ring);
        }
    }
}

/// Whether two positions are the same, a NaN ordinate being equal to another.
fn same_position(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let ordinate = |c: &[u8; 16], i: usize| f64::from_le_bytes(array(&c[i..]));
    a == b || [0, 8].into_iter().all(|i| crate::vector::ordinate_eq(ordinate(a, i), ordinate(b, i)))
}

#[cfg(test)]
mod tests {
    use super::super::{MAGIC, parse};
    use super::*;
    use crate::arrow::ArrowWriteOptions;
    use crate::drivers::vector::profile::LayerProfile;
    use crate::stream::ArrowStream;
    use flatbuffers::{FlatBufferBuilder, WIPOffset};
    use flatgeobuf::{ColumnArgs, FeatureArgs, GeometryArgs, HeaderArgs};

    /// Numbers with every case the readers treat apart: few different values (so that positions
    /// repeat and rings close), both zeros and NaN.
    struct Random(u32);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (self.0 >> 8) as usize % n
        }

        fn ordinate(&mut self) -> f64 {
            [0.0, -0.0, 1.0, 2.5, 7.0, f64::NAN][self.below(6)]
        }

        fn ordinates(&mut self, n: usize) -> Vec<f64> {
            (0..n).map(|_| self.ordinate()).collect()
        }
    }

    const SIMPLE: [FgbType; 6] =
        [FgbType::Point, FgbType::LineString, FgbType::Polygon, FgbType::MultiPoint, FgbType::MultiLineString, FgbType::MultiPolygon];

    fn geometry<'b>(b: &mut FlatBufferBuilder<'b>, r: &mut Random, t: FgbType, z: bool, m: bool) -> WIPOffset<FgbGeometry<'b>> {
        let args = |b: &mut FlatBufferBuilder<'b>, parts: &[WIPOffset<FgbGeometry<'b>>]| GeometryArgs {
            type_: t,
            parts: Some(b.create_vector(parts)),
            ..Default::default()
        };
        let members = match t {
            // Sometimes the coordinates of its one polygon.
            FgbType::MultiPolygon if r.below(3) > 0 => (0..r.below(4)).map(|_| geometry(b, r, FgbType::Polygon, z, m)).collect(),
            FgbType::GeometryCollection => (0..r.below(4))
                .map(|_| {
                    let t = SIMPLE[r.below(SIMPLE.len())];
                    geometry(b, r, t, z, m)
                })
                .collect(),
            _ => Vec::new(),
        };
        if !members.is_empty() || t == FgbType::GeometryCollection {
            let args = args(b, &members);
            return FgbGeometry::create(b, &args);
        }
        let n = if t == FgbType::Point { usize::from(r.below(5) > 0) } else { r.below(9) };
        let mut xy = r.ordinates(2 * n);
        // Often closed, as rings are.
        if n > 1 && r.below(2) == 0 {
            xy.copy_within(..2, 2 * n - 2);
        }
        let mut ends: Vec<u32> = (0..r.below(4)).map(|_| r.below(n + 1) as u32).chain([n as u32]).collect();
        ends.sort_unstable();
        let ends = (!matches!(t, FgbType::Point | FgbType::LineString | FgbType::MultiPoint) && r.below(4) > 0).then_some(ends);
        let (z, m) = (z.then(|| r.ordinates(n)), m.then(|| r.ordinates(n)));
        let args = GeometryArgs {
            type_: t,
            xy: Some(b.create_vector(&xy)),
            ends: ends.map(|v| b.create_vector(&v)),
            z: z.map(|v| b.create_vector(&v)),
            m: m.map(|v| b.create_vector(&v)),
            ..Default::default()
        };
        FgbGeometry::create(b, &args)
    }

    const TYPES: [ColumnType; 15] = [
        ColumnType::Byte,
        ColumnType::UByte,
        ColumnType::Bool,
        ColumnType::Short,
        ColumnType::UShort,
        ColumnType::Int,
        ColumnType::UInt,
        ColumnType::Long,
        ColumnType::ULong,
        ColumnType::Float,
        ColumnType::Double,
        ColumnType::String,
        ColumnType::Json,
        ColumnType::DateTime,
        ColumnType::Binary,
    ];

    /// The properties of a feature: columns in any order, some without a value and some with two.
    fn properties(r: &mut Random) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..r.below(2 * TYPES.len()) {
            let i = r.below(TYPES.len());
            out.extend((i as u16).to_le_bytes());
            let mut bytes = |n: usize| (0..n).map(|_| r.below(256) as u8).collect::<Vec<_>>();
            let value = match TYPES[i] {
                ColumnType::String => ["", "text", "h\u{e9}t\u{e9}rog\u{e8}ne"][r.below(3)].as_bytes().to_vec(),
                ColumnType::Json => br#"{"a":[1,2]}"#.to_vec(),
                ColumnType::DateTime => {
                    ["2024-01-02T03:04:05Z", "2024-01-02T03:04:05.250", "2024-01-02", "not a date"][r.below(4)].as_bytes().to_vec()
                }
                ColumnType::Binary => bytes(5),
                t => bytes(fixed_size(t).unwrap()),
            };
            if fixed_size(TYPES[i]).is_none() {
                out.extend((value.len() as u32).to_le_bytes());
            }
            out.extend(value);
        }
        out
    }

    fn file(r: &mut Random, t: FgbType, z: bool, m: bool, features: usize) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let columns: Vec<_> = TYPES
            .iter()
            .enumerate()
            .map(|(i, &type_)| {
                let name = Some(b.create_string(&format!("c{i}")));
                flatgeobuf::Column::create(&mut b, &ColumnArgs { name, type_, ..Default::default() })
            })
            .collect();
        let columns = Some(b.create_vector(&columns));
        let args = HeaderArgs {
            features_count: features as u64,
            index_node_size: 0,
            has_z: z,
            has_m: m,
            geometry_type: t,
            columns,
            ..Default::default()
        };
        let header = flatgeobuf::Header::create(&mut b, &args);
        b.finish_size_prefixed(header, None);
        let mut bytes = [&MAGIC, b.finished_data()].concat();
        for _ in 0..features {
            let mut b = FlatBufferBuilder::new();
            let kind = match t {
                FgbType::Unknown if r.below(5) == 0 => FgbType::GeometryCollection,
                FgbType::Unknown => SIMPLE[r.below(SIMPLE.len())],
                t => t,
            };
            let geometry = (r.below(6) > 0).then(|| geometry(&mut b, r, kind, z, m));
            let properties = Some(properties(r)).filter(|p| !p.is_empty()).map(|p| b.create_vector(&p));
            let feature = flatgeobuf::Feature::create(&mut b, &FeatureArgs { geometry, properties, ..Default::default() });
            b.finish_size_prefixed(feature, None);
            bytes.extend_from_slice(b.finished_data());
        }
        bytes
    }

    /// Checks that the record batches of a file, of its fields `keep` when given, are those its
    /// decoded features encode as, and that they were decoded into columns.
    fn check(path: &str, bytes: &[u8], options: &ArrowWriteOptions, keep: Option<&[usize]>) {
        std::fs::write(path, bytes).unwrap();
        let mut layer = parse(bytes).unwrap();
        let mut stream = if let Some(keep) = keep {
            let fields = std::mem::replace(&mut layer.schema, crate::vector::Schema::new());
            keep.iter().for_each(|&i| layer.schema.add_field(fields.fields()[i].clone()));
            for f in &mut layer.features {
                f.attributes = keep.iter().map(|&i| f.attributes[i].clone()).collect();
            }
            let mut reader = crate::stream::open_layers(path, &Default::default(), options.batch_size).unwrap().remove(0);
            assert!(reader.narrow(keep).unwrap());
            ArrowStream::new(reader, Some(&LayerProfile::of(&layer)), options).unwrap()
        } else {
            ArrowStream::open(path, None, &Default::default(), options).unwrap()
        };
        let enc = ArrowEncoder::new(&layer, &LayerProfile::of(&layer), options).unwrap();
        assert_eq!(stream.schema(), enc.schema());
        let (_, h) = super::super::parse_header(bytes).unwrap();
        assert!(fits(&enc, &h, keep));
        let mut at = 0;
        while let Some(batch) = stream.next_batch().unwrap() {
            let n = batch.num_rows();
            assert!(n <= options.batch_size && (n > 0 || layer.features.is_empty()));
            assert_eq!(batch, enc.encode(&layer.features[at..at + n]).unwrap(), "features from {at} on");
            at += n;
        }
        assert_eq!(at, layer.features.len());
    }

    #[test]
    fn record_batches_are_those_of_the_decoded_features() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.fgb").to_string_lossy().into_owned();
        let r = &mut Random(1);
        let types = SIMPLE.into_iter().chain([FgbType::GeometryCollection, FgbType::Unknown]);
        for (k, t) in types.enumerate() {
            for (z, m) in [(false, false), (true, false), (false, true), (true, true)] {
                let bytes = file(r, t, z, m, 200);
                let batch_size = [1, 7, 200, 65_536][k % 4];
                let fid_column = (k % 2 == 0).then(|| "fid".to_string());
                let options = ArrowWriteOptions { batch_size, fid_column, ..Default::default() };
                check(&path, &bytes, &options, None);
                check(&path, &bytes, &options, Some(&[13, 0, 11]));
                check(&path, &bytes, &options, Some(&[]));
            }
        }
        check(&path, &file(r, FgbType::Point, false, false, 0), &Default::default(), None);
    }

    /// A file of many pieces, whose features are cut anywhere by them.
    #[test]
    fn record_batches_of_a_file_read_in_pieces_hold_every_feature_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.fgb").to_string_lossy().into_owned();
        let bytes = file(&mut Random(2), FgbType::Unknown, false, false, 60_000);
        assert!(bytes.len() > 3 * crate::stream::CHUNK_BYTES / 16);
        for batch_size in [7, 999, 65_536] {
            check(&path, &bytes, &ArrowWriteOptions { batch_size, ..Default::default() }, None);
        }
    }

    /// Files cut short, or of another number of features than they declare, fail as they do when
    /// their features are decoded.
    #[test]
    fn a_damaged_file_fails_as_its_decoded_features_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.fgb").to_string_lossy().into_owned();
        let r = &mut Random(3);
        let whole = file(r, FgbType::Polygon, false, false, 40);
        let header = super::super::header_len(&whole).unwrap();
        let more = [&whole[..], &whole[header..]].concat();
        let garbage = [&whole[..], &whole[header - 3..]].concat();
        let cuts = [1, 2, 5, 30, 200].map(|n| whole[..whole.len() - n].to_vec());
        let mut wrong = whole.clone();
        // The last feature's table, after its size.
        let last = file(&mut Random(3), FgbType::Polygon, false, false, 39).len();
        wrong[last + 4..].fill(0xff);
        for bytes in cuts.into_iter().chain([more, garbage, wrong.clone()]) {
            std::fs::write(&path, &bytes).unwrap();
            let expected = parse(&bytes).err().unwrap().to_string();
            let batch_size = 1 + r.below(50);
            let mut reader = crate::stream::open_layers(&path, &Default::default(), batch_size).unwrap().remove(0);
            reader.narrow(&[0]).unwrap();
            let mut stream = ArrowStream::new(reader, None, &ArrowWriteOptions { batch_size, ..Default::default() }).unwrap();
            let error = loop {
                match stream.next_batch() {
                    Ok(batch) => assert!(batch.is_some(), "no error, {expected} expected"),
                    Err(e) => break e.to_string(),
                }
            };
            assert_eq!(error, expected);
            // No features or spurious empty batch follow a failure.
            assert!(stream.next_batch().unwrap().is_none());
        }
        // Complete batches before a malformed feature inside the same piece are delivered first.
        std::fs::write(&path, &wrong).unwrap();
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        reader.narrow(&[0]).unwrap();
        let mut stream = ArrowStream::new(reader, None, &ArrowWriteOptions { batch_size: 7, ..Default::default() }).unwrap();
        let mut delivered = 0;
        let err = loop {
            match stream.next_batch() {
                Ok(Some(batch)) => delivered += batch.num_rows(),
                Ok(None) => panic!("expected error on feature 39"),
                Err(e) => break e.to_string(),
            }
        };
        assert_eq!(delivered, 35);
        assert_eq!(err, parse(&wrong).unwrap_err().to_string());
    }

    #[test]
    fn narrowed_reader_keeps_columns_through_reopen_and_fallback_and_blocks_late_narrow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("narrow.fgb").to_string_lossy().into_owned();
        let bytes = file(&mut Random(4), FgbType::Point, false, false, 30);
        std::fs::write(&path, &bytes).unwrap();
        let keep = &[11, 0, 5];
        let mut expected = parse(&bytes).unwrap();
        let fields = std::mem::replace(&mut expected.schema, crate::vector::Schema::new());
        keep.iter().for_each(|&i| expected.schema.add_field(fields.fields()[i].clone()));
        for f in &mut expected.features {
            f.attributes = keep.iter().map(|&i| f.attributes[i].clone()).collect();
        }
        // Narrowing persists across `reopen()`.
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        assert!(reader.narrow(keep).unwrap());
        let reopened = reader.reopen().expect("FlatGeobuf reopens").unwrap();
        let enc =
            ArrowEncoder::new(&expected, &LayerProfile::of(&expected), &ArrowWriteOptions { batch_size: 7, ..Default::default() }).unwrap();
        let mut stream =
            ArrowStream::new(reopened, Some(&LayerProfile::of(&expected)), &ArrowWriteOptions { batch_size: 7, ..Default::default() })
                .unwrap();
        let mut at = 0;
        while let Some(batch) = stream.next_batch().unwrap() {
            let n = batch.num_rows();
            assert_eq!(batch, enc.encode(&expected.features[at..at + n]).unwrap());
            at += n;
        }
        assert_eq!(at, expected.features.len());
        // Native GeoArrow encoding falls back to decoded features while honoring selected columns.
        let geoarrow =
            ArrowWriteOptions { geometry_encoding: crate::arrow::GeometryEncoding::GeoArrow, batch_size: 7, ..Default::default() };
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        assert!(reader.narrow(keep).unwrap());
        let enc = ArrowEncoder::new(&expected, &LayerProfile::of(&expected), &geoarrow).unwrap();
        let (_, h) = super::super::parse_header(&bytes).unwrap();
        assert!(!fits(&enc, &h, Some(keep)));
        let mut stream = ArrowStream::new(reader, Some(&LayerProfile::of(&expected)), &geoarrow).unwrap();
        let mut at = 0;
        while let Some(batch) = stream.next_batch().unwrap() {
            let n = batch.num_rows();
            assert_eq!(batch, enc.encode(&expected.features[at..at + n]).unwrap());
            at += n;
        }
        assert_eq!(at, expected.features.len());
        // After reading a record batch, `narrow` and `skip_geometry` return false.
        let mut reader = crate::stream::open_layers(&path, &Default::default(), 7).unwrap().remove(0);
        assert!(reader.narrow(keep).unwrap());
        let enc =
            ArrowEncoder::new(&expected, &LayerProfile::of(&expected), &ArrowWriteOptions { batch_size: 7, ..Default::default() }).unwrap();
        assert!(reader.next_record_batch(&enc, 7).unwrap().unwrap().is_some());
        assert!(!reader.narrow(&[0]).unwrap());
        assert!(!reader.skip_geometry().unwrap());
        assert!(reader.select_fields(&["c0".to_string()], 7).is_err());
    }
}
