//! The declared-schema FlatGeobuf cursor and its strict decoding checks.

use super::{
    Column, ColumnType, FgbGeometry, FgbHeader, FgbType, Header, bad, check_count, from_fgb_type, header_len, index_size, verifier,
};
use crate::Geometry;
use crate::vector::cursor::{CursorLimits, DecodeBudget, Decoded, GeometryRead, Position, Record, check_size};
use crate::vector::schema::{DeclaredCrs, DeclaredField, DeclaredGeometry, DeclaredSchema, Dimension, FieldKind};
use crate::vector::{Coord, Ring};
use crate::{Error, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) struct FlatGeobufCursor {
    reader: BufReader<File>,
    header: FgbHeader,
    offset: u64,
    file_len: u64,
    reader_offset: Option<u64>,
    ordinal: u64,
}

impl FlatGeobufCursor {
    pub(crate) fn open(file: File, path: &Path, layer: Option<&str>, limit: usize) -> Result<(Self, DeclaredSchema)> {
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mut prefix = [0; 12];
        reader.read_exact(&mut prefix)?;
        let header_end = header_len(&prefix)?;
        if header_end as u64 > file_len {
            return Err(bad("truncated header"));
        }
        check_size(header_end, limit, "FlatGeobuf header")?;
        let mut bytes = vec![0u8; header_end - 8];
        bytes[..4].copy_from_slice(&prefix[8..]);
        reader.read_exact(&mut bytes[4..])?;
        let h =
            flatgeobuf::size_prefixed_root_as_header_with_opts(&verifier(bytes.len()), &bytes).map_err(|e| bad(&format!("header: {e}")))?;
        let name = h.name().filter(|name| !name.is_empty()).or_else(|| path.file_stem().and_then(|stem| stem.to_str()));
        if let Some(layer) = layer
            && !name.is_some_and(|name| name.eq_ignore_ascii_case(layer))
        {
            return Err(Error::InvalidArgument(format!("FlatGeobuf has no layer '{layer}'")));
        }
        let (header, schema) = declarations(h)?;
        let offset = (header_end as u64)
            .checked_add(header.index_size)
            .filter(|offset| *offset <= file_len)
            .ok_or_else(|| bad("truncated spatial index"))?;
        Ok((Self { reader, header, offset, file_len, reader_offset: Some(header_end as u64), ordinal: 0 }, schema))
    }

    fn seek(&mut self, offset: u64) -> Result<()> {
        let relative = self.reader_offset.take().and_then(|at| i64::try_from(i128::from(offset) - i128::from(at)).ok());
        if let Some(delta) = relative {
            self.reader.seek_relative(delta)?;
        } else {
            self.reader.seek(SeekFrom::Start(offset))?;
        }
        self.reader_offset = Some(offset);
        Ok(())
    }

    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<()> {
        // A failed read can still consume bytes. Recover with an absolute seek next time.
        let offset = self.reader_offset.take();
        self.reader.read_exact(bytes)?;
        self.reader_offset = offset.and_then(|at| at.checked_add(bytes.len() as u64));
        Ok(())
    }

    fn prefix_at(&mut self, offset: u64) -> Result<[u8; 4]> {
        if self.file_len.saturating_sub(offset) < 4 {
            return Err(bad("truncated feature size"));
        }
        self.seek(offset)?;
        let mut prefix = [0; 4];
        self.read_exact(&mut prefix)?;
        Ok(prefix)
    }

    fn size_at(&mut self, offset: u64) -> Result<usize> {
        let len = 4 + u64::from(u32::from_le_bytes(self.prefix_at(offset)?));
        if len > self.file_len - offset {
            return Err(bad("truncated feature record"));
        }
        usize::try_from(len).map_err(|_| Error::ResourceLimit("FlatGeobuf feature is too large for this platform".into()))
    }

    pub(crate) fn peek(&mut self) -> Result<Option<Record>> {
        if self.offset == self.file_len {
            check_count(self.ordinal, self.header.features_count)?;
            return Ok(None);
        }
        Ok(Some(Record { position: Position::FlatGeobuf(self.offset), size: self.size_at(self.offset)? }))
    }

    pub(crate) fn advance(&mut self, record: &Record) {
        self.offset += record.size as u64;
        self.ordinal += 1;
    }

    pub(crate) fn decode_next(&mut self, record: &Record, geometry: GeometryRead, budget: &mut DecodeBudget) -> Result<Decoded> {
        self.decode(record, geometry, self.ordinal, budget)
    }

    fn decode(&mut self, record: &Record, geometry: GeometryRead, ordinal: u64, budget: &mut DecodeBudget) -> Result<Decoded> {
        let offset = offset(record.position)?;
        self.seek(offset + 4)?;
        let mut bytes = vec![0; record.size];
        bytes[..4].copy_from_slice(&((record.size - 4) as u32).to_le_bytes());
        self.read_exact(&mut bytes[4..])?;
        let feature = super::decode_for_cursor(&bytes, &self.header, ordinal, geometry, budget)?;
        let geometry_dimensions = feature.geometry.as_ref().map(|_| (self.header.has_z, self.header.has_m));
        Ok(Decoded { native_id: None, geometry: feature.geometry, geometry_dimensions, attributes: feature.attributes })
    }

    pub(crate) fn reread(
        &mut self,
        position: Position,
        geometry: GeometryRead,
        limits: CursorLimits,
        ordinal: u64,
    ) -> Result<(usize, Decoded)> {
        let size = self.size_at(offset(position)?)?;
        let mut budget = limits.decode_budget(size)?;
        Ok((size, self.decode(&Record { position, size }, geometry, ordinal, &mut budget)?))
    }
}

fn offset(position: Position) -> Result<u64> {
    match position {
        Position::FlatGeobuf(offset) => Ok(offset),
        #[cfg(feature = "sqlite")]
        _ => Err(Error::InvalidArgument("invalid FlatGeobuf feature locator".into())),
    }
}

fn declarations(h: Header<'_>) -> Result<(FgbHeader, DeclaredSchema)> {
    if h.has_t() || h.has_tm() {
        return Err(Error::Unsupported("FlatGeobuf T/TM ordinates are not representable".into()));
    }
    let kind = from_fgb_type(h.geometry_type());
    if kind.is_none() && h.geometry_type() != FgbType::Unknown {
        return Err(Error::Unsupported(format!("FlatGeobuf geometry type {:?} is not representable", h.geometry_type())));
    }
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    if let Some(declarations) = h.columns() {
        for column in declarations {
            fields.push(field(column)?);
            columns.push(column.type_());
        }
    }
    let text = |value: Option<&str>| value.map(str::to_owned);
    let dimension = |present| if present { Dimension::Required } else { Dimension::Absent };
    let schema = DeclaredSchema {
        name: text(h.name()),
        title: text(h.title()),
        description: text(h.description()),
        metadata: text(h.metadata()),
        fields,
        geometry: Some(DeclaredGeometry { kind, z: dimension(h.has_z()), m: dimension(h.has_m()), ..Default::default() }),
        crs: h.crs().map(|c| DeclaredCrs {
            authority: text(c.org()),
            code: (c.code() != 0).then_some(i64::from(c.code())),
            code_string: text(c.code_string()),
            name: text(c.name()),
            description: text(c.description()),
            wkt: text(c.wkt()),
        }),
        native_id_field: None,
    };
    let count = h.features_count();
    if count > u64::MAX >> 8 {
        return Err(bad("implausible feature count"));
    }
    let header = FgbHeader {
        geometry_type: h.geometry_type(),
        has_z: h.has_z(),
        has_m: h.has_m(),
        columns,
        features_count: count,
        index_node_size: h.index_node_size(),
        extent: None,
        index_size: index_size(count, h.index_node_size()),
    };
    Ok((header, schema))
}

fn field(c: Column<'_>) -> Result<DeclaredField> {
    let kind = match c.type_() {
        ColumnType::Byte => FieldKind::Int8,
        ColumnType::UByte => FieldKind::UInt8,
        ColumnType::Bool => FieldKind::Boolean,
        ColumnType::Short => FieldKind::Int16,
        ColumnType::UShort => FieldKind::UInt16,
        ColumnType::Int => FieldKind::Int32,
        ColumnType::UInt => FieldKind::UInt32,
        ColumnType::Long => FieldKind::Int64,
        ColumnType::ULong => FieldKind::UInt64,
        ColumnType::Float => FieldKind::Float32,
        ColumnType::Double => FieldKind::Float64,
        ColumnType::String => FieldKind::Text,
        ColumnType::Json => FieldKind::Json,
        ColumnType::DateTime => FieldKind::DateTime,
        ColumnType::Binary => FieldKind::Binary,
        kind => return Err(Error::Unsupported(format!("FlatGeobuf column type {kind:?} is not representable"))),
    };
    let opt = |v| (v != -1).then_some(v);
    Ok(DeclaredField {
        name: c.name().into(),
        kind,
        native_type: None,
        width: opt(c.width()),
        precision: opt(c.precision()),
        scale: opt(c.scale()),
        nullable: c.nullable(),
        unique: c.unique(),
        primary_key: c.primary_key(),
        title: c.title().map(str::to_owned),
        description: c.description().map(str::to_owned),
        metadata: c.metadata().map(str::to_owned),
    })
}

/// Check the strict subset on top of the normal bounds and part-end checks. No coordinates,
/// ordinates or parts may be silently ignored by the exact ring decoder.
pub(super) fn check_geometry(g: &FgbGeometry<'_>, header: &FgbHeader, expected: FgbType, budget: &mut DecodeBudget) -> Result<()> {
    let kind = if expected == FgbType::Unknown { g.type_() } else { expected };
    if from_fgb_type(kind).is_none() || g.t().is_some_and(|v| !v.is_empty()) || g.tm().is_some_and(|v| !v.is_empty()) {
        return Err(Error::Unsupported("FlatGeobuf geometry has an unsupported type or ordinate dimension".into()));
    }
    if g.type_() != FgbType::Unknown && g.type_() != kind {
        return Err(bad("feature geometry type differs from its declaration"));
    }
    let count = g.xy().map_or(0, |xy| xy.len() / 2);
    if g.z().map_or(0, |z| z.len()) != if header.has_z { count } else { 0 }
        || g.m().map_or(0, |m| m.len()) != if header.has_m { count } else { 0 }
    {
        return Err(bad("feature has extra or missing Z/M ordinates"));
    }
    if kind == FgbType::Point && count != 1 {
        return Err(Error::Unsupported("FlatGeobuf Point must have exactly one coordinate for lossless decoding".into()));
    }
    let parts = g.parts();
    let ends = g.ends().filter(|e| !e.is_empty());
    if let Some(ends) = ends
        && (!matches!(kind, FgbType::MultiLineString | FgbType::Polygon | FgbType::MultiPolygon)
            || ends.get(ends.len() - 1) as usize != count)
    {
        return Err(bad("geometry part ends do not cover the coordinates"));
    }
    if let Some(parts) = parts.filter(|p| kind == FgbType::MultiPolygon || !p.is_empty()) {
        if count != 0 || ends.is_some() || !matches!(kind, FgbType::GeometryCollection | FgbType::MultiPolygon) {
            return Err(bad("conflicting feature geometry parts and coordinate arrays"));
        }
        let child = if kind == FgbType::MultiPolygon {
            budget.claim_vec::<(Ring, Vec<Ring>)>(parts.len())?;
            FgbType::Polygon
        } else {
            budget.claim_vec::<Geometry>(parts.len())?;
            FgbType::Unknown
        };
        for part in parts {
            // The same FlatBuffer table or vector can be referenced by many parts. Charge
            // every occurrence because the decoded representation owns every occurrence.
            check_geometry(&part, header, child, budget)?;
        }
    } else if kind == FgbType::GeometryCollection && count != 0 {
        return Err(bad("collection has a coordinate array instead of geometry parts"));
    }
    budget.claim_vec::<Coord>(count)?;
    let flat = kind != FgbType::MultiPolygon || parts.is_none();
    if flat && matches!(kind, FgbType::Polygon | FgbType::MultiPolygon | FgbType::MultiLineString) {
        let rings = ends.map_or(1, |ends| ends.len());
        budget.claim_vec::<Vec<Coord>>(rings)?;
        if rings > 1 {
            // `split` copies the coordinate array into its parts.
            budget.claim_vec::<Coord>(count)?;
        }
        if kind != FgbType::MultiLineString {
            budget.claim_vec::<Ring>(rings)?;
        }
        if kind == FgbType::MultiPolygon {
            budget.claim_vec::<(Ring, Vec<Ring>)>(1)?;
        }
    }
    Ok(())
}

#[cfg(all(test, fs))]
mod tests {
    use super::*;
    use flatbuffers::FlatBufferBuilder;
    use flatgeobuf::HeaderArgs;
    use std::io::Write;

    #[test]
    fn recovers_position_after_partial_read() {
        let mut file = tempfile::tempfile().unwrap();
        let mut header = FlatBufferBuilder::new();
        let root = Header::create(&mut header, &HeaderArgs::default());
        header.finish_size_prefixed(root, None);
        file.write_all(b"fgb\x03fgb\0").unwrap();
        file.write_all(header.finished_data()).unwrap();
        file.rewind().unwrap();
        let (mut cursor, _) = FlatGeobufCursor::open(file, Path::new("empty.fgb"), None, 4096).unwrap();
        cursor.seek(cursor.file_len - 2).unwrap();
        assert!(matches!(cursor.read_exact(&mut [0; 4]), Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof));
        cursor.seek(0).unwrap();
        let mut magic = [0; 3];
        cursor.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, b"fgb");
    }
}
