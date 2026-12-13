//! Fixed-schema FlatGeobuf encoding.

use super::{
    Column, ColumnArgs, ColumnType, Coord, Crs, CrsArgs, Feature, FeatureArgs, FgbFeature, FgbType, FieldDef, FieldValue,
    FlatBufferBuilder, Geometry, Header, HeaderArgs, MAGIC, NODE_SIZE, NodeItem, Ring, build_geometry, field_type, geometry_type,
    needs_closing,
};
use crate::vector::schema::{DeclaredCrs, DeclaredField, DeclaredSchema, Dimension, FieldKind};
use crate::{Error, Result};
use std::collections::HashSet;

const MAX_HEADER_BYTES: usize = 8 << 20;
// FlatBuffers uses signed 32-bit offsets. Leave headroom for alignment and builder bookkeeping.
const MAX_FEATURE_BYTES: usize = 1 << 30;

pub(crate) struct DeclaredEncoder {
    schema: DeclaredSchema,
    columns: Vec<ColumnType>,
    geometry_type: FgbType,
    dims: (bool, bool),
    code: i32,
    header_size: usize,
}

impl DeclaredEncoder {
    pub(crate) fn new(schema: &DeclaredSchema) -> Result<Self> {
        if schema.native_id_field.is_some() {
            return Err(unsupported("a separate native feature-ID field"));
        }
        if schema.fields.len() > usize::from(u16::MAX) + 1 {
            return Err(unsupported("more than 65,536 attribute fields"));
        }
        let dims = if let Some(g) = &schema.geometry {
            if g.column.is_some() {
                return Err(unsupported("a named geometry column"));
            }
            if g.z == Dimension::Optional || g.m == Dimension::Optional {
                return Err(unsupported("optional Z or M dimensions"));
            }
            (g.z == Dimension::Required, g.m == Dimension::Required)
        } else {
            (false, false)
        };
        let code = match schema.crs.as_ref().and_then(|c| c.code) {
            None => 0,
            Some(code) => i32::try_from(code).ok().filter(|c| *c != 0).ok_or_else(|| unsupported("this numeric CRS code"))?,
        };
        let header_size = header_size(schema)?;
        let mut names = HashSet::new();
        let columns = schema
            .fields
            .iter()
            .map(|f| {
                if !names.insert(f.name.as_str()) {
                    return Err(Error::InvalidArgument(format!("FlatGeobuf: duplicate field name {:?}", f.name)));
                }
                if f.native_type.is_some() {
                    return Err(unsupported("a separate native field type name"));
                }
                if [f.width, f.precision, f.scale].contains(&Some(-1)) {
                    return Err(unsupported("a declared width, precision or scale of -1 (the absent-value sentinel)"));
                }
                column_type(f.kind)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            schema: schema.clone(),
            columns,
            geometry_type: geometry_type(schema.geometry.as_ref().and_then(|g| g.kind)),
            dims,
            code,
            header_size,
        })
    }

    pub(crate) fn accepts_fields(&self, fields: &[FieldDef]) -> bool {
        fields.len() == self.columns.len()
            && fields
                .iter()
                .zip(self.schema.fields.iter().zip(&self.columns))
                .all(|(field, (declared, column))| field.name == declared.name && field.field_type == field_type(*column))
    }

    /// Validate before allocating feature buffers; return an upper bound on the serialized
    /// feature and the exact XY extent.
    pub(crate) fn measure(&self, feature: &Feature, row: u64, max_bytes: usize) -> Result<(usize, NodeItem)> {
        if feature.attributes.len() != self.columns.len() {
            return Err(row_error(row, format_args!("expected {} attributes, found {}", self.columns.len(), feature.attributes.len())));
        }
        let mut measure = Measure { size: 128, max_bytes: max_bytes.min(MAX_FEATURE_BYTES), row, node: NodeItem::create(row) };
        match (&self.schema.geometry, &feature.geometry) {
            (None, Some(_)) => return Err(row_error(row, "the schema declares no geometry")),
            (Some(g), None) if !g.nullable => return Err(row_error(row, "null geometry is prohibited")),
            (Some(g), Some(geometry)) => {
                if g.kind.is_some_and(|kind| geometry.geom_type() != kind) {
                    return Err(row_error(row, "geometry type does not match the declaration"));
                }
                measure.geometry(geometry, self.dims, 0)?;
            }
            _ => {}
        }
        for ((field, &column), value) in self.schema.fields.iter().zip(&self.columns).zip(&feature.attributes) {
            if let Some(bytes) = property(field, column, value, row)? {
                measure.add(bytes.size().saturating_add(2))?;
            }
        }
        measure.add(0)?;
        Ok((measure.size, measure.node))
    }

    /// The caller has validated the feature and admitted its encoding buffers.
    pub(crate) fn encode<'a>(&self, feature: &Feature, row: u64, size: usize, fbb: &'a mut FlatBufferBuilder) -> Result<&'a [u8]> {
        fbb.reset();
        // Allocate property payload incrementally after measuring it, so a geometric feature
        // with many vertices does not reserve its whole working set to store a short attribute.
        let mut properties = Vec::new();
        for (i, ((field, &column), value)) in self.schema.fields.iter().zip(&self.columns).zip(&feature.attributes).enumerate() {
            if let Some(bytes) = property(field, column, value, row)? {
                properties.extend_from_slice(&(i as u16).to_le_bytes());
                bytes.write(&mut properties);
            }
        }
        let geometry = feature.geometry.as_ref().map(|g| build_geometry(fbb, g, self.geometry_type == FgbType::Unknown, self.dims));
        let properties = (!properties.is_empty()).then(|| fbb.create_vector(&properties));
        let feature = FgbFeature::create(fbb, &FeatureArgs { geometry, properties, columns: None });
        fbb.finish_size_prefixed(feature, None);
        let bytes = fbb.finished_data();
        if bytes.len() > size {
            return Err(Error::ResourceLimit("FlatGeobuf feature exceeded its admitted size".into()));
        }
        Ok(bytes)
    }

    pub(crate) fn header(&self, count: u64, extent: &NodeItem, index: bool) -> Vec<u8> {
        let mut fbb = FlatBufferBuilder::with_capacity(self.header_size);
        let s = &self.schema;
        let name = s.name.as_deref().map(|s| fbb.create_string(s));
        let title = s.title.as_deref().map(|s| fbb.create_string(s));
        let description = s.description.as_deref().map(|s| fbb.create_string(s));
        let metadata = s.metadata.as_deref().map(|s| fbb.create_string(s));
        let columns: Vec<_> = s
            .fields
            .iter()
            .zip(&self.columns)
            .map(|(f, &type_)| {
                let name = Some(fbb.create_string(&f.name));
                let title = f.title.as_deref().map(|s| fbb.create_string(s));
                let description = f.description.as_deref().map(|s| fbb.create_string(s));
                let metadata = f.metadata.as_deref().map(|s| fbb.create_string(s));
                Column::create(
                    &mut fbb,
                    &ColumnArgs {
                        name,
                        title,
                        description,
                        metadata,
                        type_,
                        width: f.width.unwrap_or(-1),
                        precision: f.precision.unwrap_or(-1),
                        scale: f.scale.unwrap_or(-1),
                        nullable: f.nullable,
                        unique: f.unique,
                        primary_key: f.primary_key,
                    },
                )
            })
            .collect();
        let columns = (!columns.is_empty()).then(|| fbb.create_vector(&columns));
        let crs = s.crs.as_ref().map(|c| {
            let org = c.authority.as_deref().map(|s| fbb.create_string(s));
            let name = c.name.as_deref().map(|s| fbb.create_string(s));
            let description = c.description.as_deref().map(|s| fbb.create_string(s));
            let wkt = c.wkt.as_deref().map(|s| fbb.create_string(s));
            let code_string = c.code_string.as_deref().map(|s| fbb.create_string(s));
            Crs::create(&mut fbb, &CrsArgs { org, name, description, wkt, code_string, code: self.code })
        });
        let envelope = extent.min_x.is_finite().then(|| fbb.create_vector(&[extent.min_x, extent.min_y, extent.max_x, extent.max_y]));
        let header = Header::create(
            &mut fbb,
            &HeaderArgs {
                name,
                title,
                description,
                metadata,
                envelope,
                columns,
                crs,
                geometry_type: self.geometry_type,
                has_z: self.dims.0,
                has_m: self.dims.1,
                features_count: count,
                index_node_size: if index { NODE_SIZE } else { 0 },
                ..Default::default()
            },
        );
        fbb.finish_size_prefixed(header, None);
        let mut out = Vec::with_capacity(MAGIC.len() + fbb.finished_data().len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(fbb.finished_data());
        out
    }
}

fn header_size(schema: &DeclaredSchema) -> Result<usize> {
    fn strings<'a>(total: usize, values: impl IntoIterator<Item = Option<&'a String>>) -> usize {
        values.into_iter().flatten().fold(total, |size, s| size.saturating_add(s.len().saturating_add(8)))
    }
    let size = strings(512, [&schema.name, &schema.title, &schema.description, &schema.metadata].map(Option::as_ref));
    let size = schema.fields.iter().fold(size, |size, f| {
        strings(size.saturating_add(128), [Some(&f.name), f.title.as_ref(), f.description.as_ref(), f.metadata.as_ref()])
    });
    let size = if let Some(DeclaredCrs { authority, code_string, name, description, wkt, .. }) = &schema.crs {
        strings(size, [authority, code_string, name, description, wkt].map(Option::as_ref))
    } else {
        size
    };
    if size > MAX_HEADER_BYTES {
        return Err(Error::ResourceLimit(format!("FlatGeobuf header exceeds {MAX_HEADER_BYTES} byte admission limit")));
    }
    Ok(size)
}

fn unsupported(what: &str) -> Error {
    Error::Unsupported(format!("FlatGeobuf cannot represent {what}"))
}

fn row_error(row: u64, message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("FlatGeobuf feature {row}: {message}"))
}

fn column_type(kind: FieldKind) -> Result<ColumnType> {
    Ok(match kind {
        FieldKind::Int8 => ColumnType::Byte,
        FieldKind::UInt8 => ColumnType::UByte,
        FieldKind::Int16 => ColumnType::Short,
        FieldKind::UInt16 => ColumnType::UShort,
        FieldKind::Int32 => ColumnType::Int,
        FieldKind::UInt32 => ColumnType::UInt,
        FieldKind::Int64 => ColumnType::Long,
        FieldKind::UInt64 => ColumnType::ULong,
        FieldKind::Float32 => ColumnType::Float,
        FieldKind::Float64 => ColumnType::Double,
        FieldKind::Boolean => ColumnType::Bool,
        FieldKind::Text => ColumnType::String,
        FieldKind::Json => ColumnType::Json,
        FieldKind::Date => return Err(unsupported("a Date field distinct from DateTime")),
        FieldKind::DateTime => ColumnType::DateTime,
        FieldKind::Binary => ColumnType::Binary,
    })
}

enum Property<'a> {
    Fixed([u8; 8], usize),
    Variable(&'a [u8]),
}

impl Property<'_> {
    fn fixed<const N: usize>(value: [u8; N]) -> Self {
        let mut out = [0; 8];
        out[..N].copy_from_slice(&value);
        Self::Fixed(out, N)
    }

    fn size(&self) -> usize {
        match self {
            Self::Fixed(_, len) => *len,
            Self::Variable(b) => b.len().saturating_add(4),
        }
    }

    fn write(self, out: &mut Vec<u8>) {
        match self {
            Self::Fixed(b, len) => out.extend_from_slice(&b[..len]),
            Self::Variable(b) => {
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(b);
            }
        }
    }
}

fn property<'a>(field: &DeclaredField, t: ColumnType, value: &'a FieldValue, row: u64) -> Result<Option<Property<'a>>> {
    let mismatch = || row_error(row, format_args!("field {:?} cannot retain the supplied value as {:?}", field.name, field.kind));
    let bytes = match (t, value) {
        (_, FieldValue::Null) if field.nullable => return Ok(None),
        (_, FieldValue::Null) => return Err(row_error(row, format_args!("field {:?} is not nullable", field.name))),
        (ColumnType::Byte, FieldValue::Integer(i)) => Property::fixed(i8::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::UByte, FieldValue::Integer(i)) => Property::fixed(u8::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::Short, FieldValue::Integer(i)) => Property::fixed(i16::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::UShort, FieldValue::Integer(i)) => Property::fixed(u16::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::Int, FieldValue::Integer(i)) => Property::fixed(i32::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::UInt, FieldValue::Integer(i)) => Property::fixed(u32::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::Long, FieldValue::Integer(i)) => Property::fixed(i.to_le_bytes()),
        (ColumnType::ULong, FieldValue::Integer(i)) => Property::fixed(u64::try_from(*i).map_err(|_| mismatch())?.to_le_bytes()),
        (ColumnType::Float, FieldValue::Float(x)) if f64::from(*x as f32).to_bits() == x.to_bits() => {
            Property::fixed((*x as f32).to_le_bytes())
        }
        (ColumnType::Double, FieldValue::Float(x)) => Property::fixed(x.to_le_bytes()),
        (ColumnType::Bool, FieldValue::Boolean(b)) => Property::fixed([u8::from(*b)]),
        (ColumnType::String | ColumnType::Json, FieldValue::Text(s)) | (ColumnType::DateTime, FieldValue::DateTime(s)) => {
            Property::Variable(s.as_bytes())
        }
        (ColumnType::Binary, FieldValue::Blob(b)) => Property::Variable(b),
        _ => return Err(mismatch()),
    };
    Ok(Some(bytes))
}

struct Measure {
    size: usize,
    max_bytes: usize,
    row: u64,
    node: NodeItem,
}

impl Measure {
    fn add(&mut self, n: usize) -> Result<()> {
        self.size = self.size.saturating_add(n);
        if self.size > self.max_bytes {
            return Err(Error::ResourceLimit(format!("FlatGeobuf feature {} exceeds {} byte admission limit", self.row, self.max_bytes)));
        }
        Ok(())
    }

    fn coords(&mut self, coords: &[Coord], close: bool, dims: (bool, bool)) -> Result<()> {
        let n = coords.len().saturating_add(usize::from(close && needs_closing(coords)));
        let stride = 16 + 8 * (usize::from(dims.0) + usize::from(dims.1));
        self.add(n.saturating_mul(stride))?;
        for c in coords {
            if (c.z.is_some(), c.m.is_some()) != dims {
                return Err(row_error(self.row, "coordinate Z/M presence does not match the declaration"));
            }
            if !c.x.is_finite() || !c.y.is_finite() {
                return Err(row_error(self.row, "XY coordinates must be finite"));
            }
            self.node.expand_xy(c.x, c.y);
        }
        Ok(())
    }

    fn polygon(&mut self, exterior: &Ring, interiors: &[Ring], dims: (bool, bool)) -> Result<()> {
        self.add(4usize.saturating_mul(interiors.len().saturating_add(1)))?;
        self.coords(&exterior.0, true, dims)?;
        for ring in interiors {
            self.coords(&ring.0, true, dims)?;
        }
        Ok(())
    }

    fn geometry(&mut self, g: &Geometry, dims: (bool, bool), depth: usize) -> Result<()> {
        if g.is_curved() {
            return self.geometry(&g.to_linear(), dims, depth);
        }
        if depth == 32 {
            return Err(row_error(self.row, "geometry collections exceed the supported nesting depth"));
        }
        self.add(128)?;
        match g {
            Geometry::Point(c) => self.coords(std::slice::from_ref(c), false, dims),
            Geometry::LineString(cs) | Geometry::MultiPoint(cs) => self.coords(cs, false, dims),
            Geometry::Polygon { exterior, interiors } => self.polygon(exterior, interiors, dims),
            Geometry::MultiLineString(lines) => {
                if lines.is_empty() {
                    return Err(row_error(self.row, "an empty MultiLineString cannot be encoded losslessly"));
                }
                self.add(4usize.saturating_mul(lines.len()))?;
                for line in lines {
                    self.coords(line, false, dims)?;
                }
                Ok(())
            }
            Geometry::MultiPolygon(polygons) => {
                if polygons.is_empty() {
                    return Err(row_error(self.row, "an empty MultiPolygon cannot be encoded losslessly"));
                }
                self.add(132usize.saturating_mul(polygons.len()))?;
                for (exterior, interiors) in polygons {
                    self.polygon(exterior, interiors, dims)?;
                }
                Ok(())
            }
            Geometry::GeometryCollection(parts) => {
                self.add(4usize.saturating_mul(parts.len()))?;
                for geometry in parts {
                    self.geometry(geometry, dims, depth + 1)?;
                }
                Ok(())
            }
            Geometry::CircularString(_)
            | Geometry::CompoundCurve(_)
            | Geometry::CurvePolygon { .. }
            | Geometry::MultiCurve(_)
            | Geometry::MultiSurface(_) => unreachable!("linearized above"),
        }
    }
}
