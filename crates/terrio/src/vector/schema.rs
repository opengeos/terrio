//! On-disk vector declarations independent of an inferred, in-memory [`crate::Layer`].
//!
//! A schema describes a layer even when it contains no features. Field declarations are kept
//! in their stored order. Their types describe the file, independently of which values can
//! be represented by [`crate::FieldValue`].

use crate::GeometryType;

/// The declared vector schema and layer metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredSchema {
    /// Layer name, if declared by the source.
    pub name: Option<String>,
    /// Display title, if declared by the source.
    pub title: Option<String>,
    /// Layer description, if declared by the source.
    pub description: Option<String>,
    /// Driver metadata text, when present.
    pub metadata: Option<String>,
    /// Attribute fields in the order of the stored declaration.
    pub fields: Vec<DeclaredField>,
    /// Geometry declaration. `None` denotes an attribute-only layer.
    pub geometry: Option<DeclaredGeometry>,
    /// Declared coordinate reference system, if present.
    pub crs: Option<DeclaredCrs>,
    /// Name of the separate native feature-ID field, if the source declares one.
    pub native_id_field: Option<String>,
}

/// An attribute field's declared storage type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FieldKind {
    /// Signed 8-bit integer.
    Int8,
    /// Unsigned 8-bit integer.
    UInt8,
    /// Signed 16-bit integer.
    Int16,
    /// Unsigned 16-bit integer.
    UInt16,
    /// Signed 32-bit integer.
    Int32,
    /// Unsigned 32-bit integer.
    UInt32,
    /// Signed 64-bit integer.
    Int64,
    /// Unsigned 64-bit integer.
    UInt64,
    /// 32-bit floating-point number.
    Float32,
    /// 64-bit floating-point number.
    Float64,
    /// Boolean value.
    Boolean,
    /// UTF-8 text.
    Text,
    /// JSON text, retained as stored.
    Json,
    /// Calendar date.
    Date,
    /// Date and time.
    DateTime,
    /// Binary data.
    Binary,
}

/// One field in a [`DeclaredSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredField {
    /// Stored name.
    pub name: String,
    /// Declared storage type.
    pub kind: FieldKind,
    /// Driver's textual type declaration, where applicable (for example, a GeoPackage SQL type).
    pub native_type: Option<String>,
    /// Declared width, when specified by the source.
    pub width: Option<i32>,
    /// Declared precision, when specified by the source.
    pub precision: Option<i32>,
    /// Declared scale, when specified by the source.
    pub scale: Option<i32>,
    /// Whether the field permits nulls.
    pub nullable: bool,
    /// Whether the source declares values unique.
    pub unique: bool,
    /// Whether the source declares the field a primary key.
    pub primary_key: bool,
    /// Display title, if present.
    pub title: Option<String>,
    /// Description, if present.
    pub description: Option<String>,
    /// Driver metadata text, when present.
    pub metadata: Option<String>,
}

impl DeclaredField {
    /// Creates a nullable field without optional metadata or constraints.
    pub fn new(name: impl Into<String>, kind: FieldKind) -> Self {
        Self {
            name: name.into(),
            kind,
            native_type: None,
            width: None,
            precision: None,
            scale: None,
            nullable: true,
            unique: false,
            primary_key: false,
            title: None,
            description: None,
            metadata: None,
        }
    }
}

/// Whether a geometry coordinate dimension can occur in a layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Dimension {
    /// The dimension is absent.
    #[default]
    Absent,
    /// The dimension is required.
    Required,
    /// The format permits geometries with and without this dimension in the layer.
    Optional,
}

/// A layer's declared geometry independent of the geometry of any particular feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredGeometry {
    /// Geometry column name, for formats with a named column.
    pub column: Option<String>,
    /// Declared type. `None` admits any supported geometry type.
    pub kind: Option<GeometryType>,
    /// Declaration of elevation ordinates.
    pub z: Dimension,
    /// Declaration of measure ordinates.
    pub m: Dimension,
    /// Whether the column permits null geometries.
    pub nullable: bool,
}

impl Default for DeclaredGeometry {
    fn default() -> Self {
        Self { column: None, kind: None, z: Dimension::Absent, m: Dimension::Absent, nullable: true }
    }
}

/// Stored CRS definition and authority metadata, without interpretation or normalization.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredCrs {
    /// Authority name as stored (for example, `EPSG`).
    pub authority: Option<String>,
    /// Numeric authority identifier, if provided.
    pub code: Option<i64>,
    /// String authority identifier, if provided.
    pub code_string: Option<String>,
    /// CRS display name, if provided.
    pub name: Option<String>,
    /// CRS description, if provided.
    pub description: Option<String>,
    /// CRS WKT, when provided by the format.
    pub wkt: Option<String>,
}
