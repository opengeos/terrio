//! A bounded feature scan over GeoPackage's declared tables and signed row keys.
//! GeoPackage types and geometry dimensions follow the OGC GeoPackage 1.4 standard.

use super::{bad, geometry_type};
use crate::drivers::sqlite::{self, Table, Value};
use crate::drivers::sqlite_repack::RecordMode;
use crate::drivers::vector::wkb::from_wkb_exact;
use crate::gpkg_validation::schema::{Column, Schema};
use crate::stream::sqlite::{FileDb, RecordCursor};
use crate::vector::cursor::{CursorLimits, DecodeBudget, Decoded, GeometryRead, Position, Record};
use crate::vector::schema::{DeclaredCrs, DeclaredField, DeclaredGeometry, DeclaredSchema, Dimension, FieldKind};
use crate::{Error, FieldValue, Geometry, GeometryType, Result};
use std::fs::File;

pub(crate) struct GeoPackageCursor {
    db: FileDb,
    root: u32,
    scan: RecordCursor,
    layout: Layout,
}

struct Layout {
    columns: usize,
    native_id: bool,
    geometry: Option<GeometryColumn>,
    fields: Vec<AttributeColumn>,
}

struct GeometryColumn {
    index: usize,
    srs_id: i64,
    declaration: DeclaredGeometry,
}

struct AttributeColumn {
    index: usize,
    kind: FieldKind,
    name: String,
    default: Option<Value>,
    unknown_default: bool,
}

impl GeoPackageCursor {
    pub(crate) fn open(file: File, layer: Option<&str>, mut metadata_bytes: usize) -> Result<(Self, DeclaredSchema)> {
        let db = FileDb::open_bounded(file, &mut metadata_bytes)?;
        let contents = db.table_bounded("gpkg_contents", &mut metadata_bytes)?.ok_or_else(|| bad("missing gpkg_contents"))?;
        let mut entries = contents.rows.iter().filter(|row| {
            matches!(text(&contents, row, "data_type"), Some("features" | "attributes"))
                && layer.is_none_or(|name| text(&contents, row, "table_name").is_some_and(|actual| actual.eq_ignore_ascii_case(name)))
        });
        let entry = entries.next().ok_or_else(|| match layer {
            Some(name) => Error::InvalidArgument(format!("GeoPackage has no layer '{name}'")),
            None => Error::InvalidArgument("GeoPackage has no vector layers".into()),
        })?;
        if entries.next().is_some() {
            return Err(Error::InvalidArgument("name a single GeoPackage vector layer to open a feature cursor".into()));
        }
        let table_name = text(&contents, entry, "table_name").ok_or_else(|| bad("missing layer table name"))?;
        let (root, sql) = db.table_root(table_name)?;
        let table = Schema::parse(&sql)?;
        if table.without_rowid || table.virtual_module.is_some() || table.columns.iter().any(|column| column.generated.is_some()) {
            return Err(Error::Unsupported(format!("GeoPackage table '{table_name}' must be an ordinary rowid table with stored columns")));
        }
        let geometry = if text(&contents, entry, "data_type") == Some("features") {
            let declarations = db.table_bounded("gpkg_geometry_columns", &mut metadata_bytes)?;
            Some(geometry_column(declarations.as_ref(), table_name, &table.columns)?)
        } else {
            None
        };
        let crs = if let Some(column) = &geometry {
            if Some(column.index) == table.rowid_alias {
                return Err(bad("geometry column cannot be a rowid alias"));
            }
            let spatial_refs = db.table_bounded("gpkg_spatial_ref_sys", &mut metadata_bytes)?;
            Some(declared_crs(spatial_refs.as_ref(), column.srs_id)?)
        } else {
            None
        };
        let descriptions = db.table_bounded("gpkg_data_columns", &mut metadata_bytes)?;
        let defaults = sqlite::column_defaults(&sql);
        let mut fields = Vec::new();
        let mut decoders = Vec::new();
        for (index, column) in table.columns.iter().enumerate() {
            if Some(index) == table.rowid_alias || geometry.as_ref().is_some_and(|g| index == g.index) {
                continue;
            }
            let mut field = declared_field(column, table_name, descriptions.as_ref())?;
            field.unique = table.unique.iter().any(|key| key.columns.len() == 1 && key.columns[0].eq_ignore_ascii_case(&column.name));
            let default = defaults.get(index).cloned().flatten();
            decoders.push(AttributeColumn {
                index,
                kind: field.kind,
                name: field.name.clone(),
                unknown_default: column.default.is_some() && default.is_none(),
                default,
            });
            fields.push(field);
        }
        let schema = DeclaredSchema {
            name: Some(table_name.into()),
            title: text(&contents, entry, "identifier").map(str::to_owned),
            description: text(&contents, entry, "description").map(str::to_owned),
            metadata: None,
            fields,
            geometry: geometry.as_ref().map(|g| g.declaration.clone()),
            crs,
            native_id_field: table.rowid_alias.map(|index| table.columns[index].name.clone()),
        };
        let layout = Layout { columns: table.columns.len(), native_id: table.rowid_alias.is_some(), geometry, fields: decoders };
        let scan = db.record_cursor(root);
        Ok((Self { db, root, scan, layout }, schema))
    }

    pub(crate) fn peek(&mut self) -> Result<Option<Record>> {
        Ok(self.scan.peek(&self.db)?.map(|(id, size)| Record { position: Position::GeoPackage(id), size }))
    }

    pub(crate) fn advance(&mut self) {
        self.scan.advance();
    }

    pub(crate) fn decode(&self, record: &Record, geometry: GeometryRead, budget: &mut DecodeBudget) -> Result<Decoded> {
        self.decode_payload(&self.scan.read(&self.db)?, rowid(record.position)?, geometry, budget)
    }

    pub(crate) fn reread(&self, position: Position, geometry: GeometryRead, limits: CursorLimits) -> Result<(usize, Decoded)> {
        let id = rowid(position)?;
        let (size, payload) =
            self.db.lookup_bounded(self.root, id, Some(limits.record_limit()))?.ok_or_else(|| bad("located feature is missing"))?;
        Ok((size, self.decode_payload(&payload, id, geometry, &mut limits.decode_budget(size)?)?))
    }

    fn decode_payload(&self, payload: &[u8], rowid: i64, geometry: GeometryRead, budget: &mut DecodeBudget) -> Result<Decoded> {
        let geom_col = self.layout.geometry.as_ref();
        let omit = geom_col.filter(|_| geometry == GeometryRead::Omit).map(|g| g.index);
        budget.claim_vec::<FieldValue>(self.layout.fields.len())?;
        let mut row = self.db.decode_projected(payload, RecordMode::Preserving, self.layout.columns, omit, Some(budget))?;
        let mut attributes = Vec::with_capacity(self.layout.fields.len());
        for field in &self.layout.fields {
            let value = match row.get_mut(field.index) {
                Some(value) => std::mem::replace(value, Value::Null),
                None if field.unknown_default => {
                    return Err(Error::Unsupported(format!("GeoPackage column '{}' uses an unsupported default value", field.name)));
                }
                None => {
                    if let Some(Value::Text(text)) = &field.default {
                        budget.claim(text.len())?;
                    }
                    field.default.clone().unwrap_or(Value::Null)
                }
            };
            attributes.push(attribute(value, field.kind).ok_or_else(|| {
                Error::Unsupported(format!("GeoPackage column '{}' has a value that cannot be read as {:?}", field.name, field.kind))
            })?);
        }
        let (geometry, geometry_dimensions) = match geom_col.and_then(|c| row.get(c.index).map(|v| (c, v))) {
            None | Some((_, Value::Null)) => (None, None),
            Some((column, Value::Blob(bytes))) => {
                let (geometry, dimensions) = geometry_value(bytes, column, budget)?;
                (Some(geometry), Some(dimensions))
            }
            Some(_) => return Err(bad("geometry is not binary")),
        };
        Ok(Decoded { native_id: self.layout.native_id.then_some(rowid), geometry, geometry_dimensions, attributes })
    }
}

fn rowid(position: Position) -> Result<i64> {
    match position {
        Position::GeoPackage(id) => Ok(id),
        #[cfg(feature = "flatgeobuf")]
        _ => Err(Error::InvalidArgument("invalid GeoPackage feature locator".into())),
    }
}

fn text<'a>(table: &Table, row: &'a [Value], field: &str) -> Option<&'a str> {
    table.get(row, field).and_then(Value::as_str)
}

fn geometry_column(declarations: Option<&Table>, name: &str, columns: &[Column]) -> Result<GeometryColumn> {
    let table = declarations.ok_or_else(|| bad("missing gpkg_geometry_columns"))?;
    let mut rows = table.rows.iter().filter(|row| text(table, row, "table_name").is_some_and(|table| table.eq_ignore_ascii_case(name)));
    let row = rows.next().ok_or_else(|| bad(format!("no geometry declaration for '{name}'")))?;
    if rows.next().is_some() {
        return Err(Error::Unsupported(format!("GeoPackage layer '{name}' declares multiple geometry columns")));
    }
    let geometry_name = text(table, row, "column_name").ok_or_else(|| bad("missing geometry column name"))?;
    let type_name = text(table, row, "geometry_type_name").ok_or_else(|| bad("missing geometry type name"))?;
    let kind = geometry_type(type_name);
    if kind.is_none() && !type_name.eq_ignore_ascii_case("GEOMETRY") {
        return Err(Error::Unsupported(format!("GeoPackage geometry type '{type_name}' is not representable")));
    }
    let (index, column) = columns
        .iter()
        .enumerate()
        .find(|(_, column)| column.name.eq_ignore_ascii_case(geometry_name))
        .ok_or_else(|| bad(format!("geometry column '{geometry_name}' is not present in '{name}'")))?;
    let number = |field| table.get(row, field).and_then(Value::as_i64).ok_or_else(|| bad(format!("invalid geometry declaration {field}")));
    let dimension = |field| match number(field)? {
        0 => Ok(Dimension::Absent),
        1 => Ok(Dimension::Required),
        2 => Ok(Dimension::Optional),
        _ => Err(bad(format!("invalid geometry dimension {field}"))),
    };
    Ok(GeometryColumn {
        index,
        srs_id: number("srs_id")?,
        declaration: DeclaredGeometry {
            column: Some(geometry_name.into()),
            kind,
            z: dimension("z")?,
            m: dimension("m")?,
            nullable: !column.not_null,
        },
    })
}

fn declared_crs(table: Option<&Table>, srs_id: i64) -> Result<DeclaredCrs> {
    let table = table.ok_or_else(|| bad("missing gpkg_spatial_ref_sys"))?;
    let row = table
        .rows
        .iter()
        .find(|row| table.get(row, "srs_id").and_then(Value::as_i64) == Some(srs_id))
        .ok_or_else(|| bad(format!("no spatial reference declaration for SRS {srs_id}")))?;
    let wkt = text(table, row, "definition_12_063")
        .filter(|wkt| !wkt.eq_ignore_ascii_case("undefined") && !wkt.is_empty())
        .or_else(|| text(table, row, "definition"));
    Ok(DeclaredCrs {
        authority: text(table, row, "organization").map(str::to_owned),
        code: table.get(row, "organization_coordsys_id").and_then(Value::as_i64),
        code_string: None,
        name: text(table, row, "srs_name").map(str::to_owned),
        description: text(table, row, "description").map(str::to_owned),
        wkt: wkt.map(str::to_owned),
    })
}

fn declared_field(column: &Column, table_name: &str, descriptions: Option<&Table>) -> Result<DeclaredField> {
    let declaration = &column.data_type;
    let (base, arguments) = declaration.split_once('(').map_or((declaration.as_str(), None), |(base, args)| (base, Some(args)));
    let mut kind = match base {
        "TINYINT" => FieldKind::Int8,
        "SMALLINT" | "INT2" => FieldKind::Int16,
        "MEDIUMINT" => FieldKind::Int32,
        "INTEGER" | "INT" | "BIGINT" | "INT8" => FieldKind::Int64,
        "FLOAT" => FieldKind::Float32,
        "REAL" | "DOUBLE" | "NUMERIC" | "DECIMAL" => FieldKind::Float64,
        "BOOLEAN" => FieldKind::Boolean,
        "TEXT" => FieldKind::Text,
        "DATE" => FieldKind::Date,
        "DATETIME" | "TIMESTAMP" => FieldKind::DateTime,
        "BLOB" => FieldKind::Binary,
        _ => return Err(Error::Unsupported(format!("GeoPackage declared type '{declaration}' of '{}' is not supported", column.name))),
    };
    let mut title = None;
    let mut description = None;
    if let Some(metadata) = descriptions
        && let Some(row) = metadata.rows.iter().find(|row| {
            text(metadata, row, "table_name") == Some(table_name)
                && text(metadata, row, "column_name").is_some_and(|name| name.eq_ignore_ascii_case(&column.name))
        })
    {
        if kind == FieldKind::Text && text(metadata, row, "mime_type").is_some_and(|mime| mime.eq_ignore_ascii_case(super::JSON_MIME_TYPE))
        {
            kind = FieldKind::Json;
        }
        title = text(metadata, row, "title").map(str::to_owned);
        description = text(metadata, row, "description").map(str::to_owned);
    }
    let mut field = DeclaredField::new(&column.name, kind);
    field.native_type = Some(declaration.clone());
    field.nullable = !column.not_null;
    field.primary_key = column.primary_key != 0;
    field.title = title;
    field.description = description;
    if let Some(arguments) = arguments {
        let parse = |value: &str| value.trim().parse::<i32>().map_err(|_| bad(format!("invalid field declaration '{declaration}'")));
        let arguments = arguments.strip_suffix(')').ok_or_else(|| bad(format!("invalid field declaration '{declaration}'")))?;
        if let Some((precision, scale)) = arguments.split_once(',') {
            field.precision = Some(parse(precision)?);
            field.scale = Some(parse(scale)?);
        } else if matches!(base, "NUMERIC" | "DECIMAL") {
            field.precision = Some(parse(arguments)?);
        } else {
            field.width = Some(parse(arguments)?);
        }
    }
    Ok(field)
}

fn attribute(value: Value, kind: FieldKind) -> Option<FieldValue> {
    use FieldKind as T;
    Some(match (kind, value) {
        (_, Value::Null) => FieldValue::Null,
        (T::Int8 | T::Int16 | T::Int32 | T::Int64, Value::Int(n)) => FieldValue::Integer(n),
        (T::Boolean, Value::Int(n @ (0 | 1))) => FieldValue::Boolean(n == 1),
        (T::Float32 | T::Float64, Value::Real(n)) => FieldValue::Float(n),
        // SQLite can store real-affinity integral values in an integer record slot.
        (T::Float32 | T::Float64, Value::Int(n)) if (n as f64) as i128 == i128::from(n) => FieldValue::Float(n as f64),
        (T::Text | T::Json, Value::Text(s)) => FieldValue::Text(s),
        (T::Date, Value::Text(s)) => FieldValue::Date(s),
        (T::DateTime, Value::Text(s)) => FieldValue::DateTime(s),
        (T::Binary, Value::Blob(b)) => FieldValue::Blob(b),
        _ => return None,
    })
}

fn geometry_value(bytes: &[u8], column: &GeometryColumn, budget: &mut DecodeBudget) -> Result<(Geometry, (bool, bool))> {
    let (Some(b"GP"), Some(&0), Some(&flags)) = (bytes.get(..2), bytes.get(2), bytes.get(3)) else {
        return Err(bad("geometry is missing a supported GeoPackage binary header"));
    };
    if flags & 0xe0 != 0 {
        return Err(Error::Unsupported("extended GeoPackage geometry encoding is not supported".into()));
    }
    let envelope = match (flags >> 1) & 7 {
        0 => 0,
        1 => 32,
        2 | 3 => 48,
        4 => 64,
        _ => return Err(bad("unknown geometry envelope type")),
    };
    let srs = bytes.get(4..8).and_then(|b| b.try_into().ok()).ok_or_else(|| bad("truncated geometry header"))?;
    let srs = if flags & 1 != 0 { i32::from_le_bytes(srs) } else { i32::from_be_bytes(srs) };
    if i64::from(srs) != column.srs_id {
        return Err(bad("geometry SRS differs from its column declaration"));
    }
    let wkb = bytes.get(8 + envelope..).ok_or_else(|| bad("truncated geometry envelope"))?;
    let (geometry, dimensions) = from_wkb_exact(wkb, budget)?.ok_or_else(|| bad("unsupported or invalid WKB geometry"))?;
    let accepts = |dimension, present: bool| match dimension {
        Dimension::Absent => !present,
        Dimension::Required => present,
        Dimension::Optional => true,
    };
    if column.declaration.kind.is_some_and(|kind| !assignable(geometry.geom_type(), kind))
        || !accepts(column.declaration.z, dimensions.0)
        || !accepts(column.declaration.m, dimensions.1)
    {
        return Err(bad("geometry type or dimensions differ from its column declaration"));
    }
    let empty_point = matches!(&geometry, Geometry::Point(point) if point.x.is_nan() && point.y.is_nan());
    if flags & 0x10 != 0 && !empty_point && crate::vector::coord_count(&geometry) != 0 {
        return Err(bad("empty geometry flag on nonempty WKB"));
    }
    Ok((geometry, dimensions))
}

/// A concrete GeoPackage geometry declaration admits its own type and its subtypes. Among the
/// representable types, only GeometryCollection has subtypes: the three multipart types.
fn assignable(actual: GeometryType, declared: GeometryType) -> bool {
    actual == declared
        || match declared {
            GeometryType::GeometryCollection => matches!(
                actual,
                GeometryType::MultiPoint
                    | GeometryType::MultiLineString
                    | GeometryType::MultiPolygon
                    | GeometryType::MultiCurve
                    | GeometryType::MultiSurface
            ),
            GeometryType::CurvePolygon => actual == GeometryType::Polygon,
            GeometryType::MultiCurve => actual == GeometryType::MultiLineString,
            GeometryType::MultiSurface => actual == GeometryType::MultiPolygon,
            _ => false,
        }
}
