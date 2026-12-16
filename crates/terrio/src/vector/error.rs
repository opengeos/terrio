// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbvector 0.1.6 src/error.rs.

//! Unified error type for vector data-model operations.

use thiserror::Error;

/// Standard result type used by vector data-model APIs.
pub type VectorResult<T> = std::result::Result<T, GeoError>;

/// Error enum for vector data-model, WKB, and schema operations.
#[derive(Debug, Error)]
pub enum GeoError {
    /// Wrapped filesystem or stream I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Unknown format or unsupported extension/content.
    #[error("Unknown or unsupported vector format: {0}")]
    UnknownFormat(String),

    /// File failed Shapefile header/structure validation.
    #[error("Not a valid Shapefile: {0}")]
    NotShapefile(String),

    /// Encountered an unsupported Shapefile shape type code.
    #[error("Unsupported shape type code: {0}")]
    UnsupportedShapeType(i32),

    /// DBF sidecar table failed parsing/validation.
    #[error("Invalid DBF file: {0}")]
    InvalidDbf(String),

    /// GeoJSON parse error with byte offset and parser detail.
    #[error("GeoJSON parse error at offset {offset}: {msg}")]
    GeoJsonParse {
        /// Byte offset near where parsing failed.
        offset: usize,
        /// Human-readable parse failure message.
        msg: String,
    },

    /// Required GeoJSON property or object member is missing.
    #[error("GeoJSON missing required field '{0}'")]
    GeoJsonMissing(String),

    /// Unknown GeoJSON `type` token.
    #[error("Unknown GeoJSON type '{0}'")]
    GeoJsonType(String),

    /// TopoJSON parse error with byte offset and parser detail.
    #[error("TopoJSON parse error at offset {offset}: {msg}")]
    TopoJsonParse {
        /// Byte offset near where parsing failed.
        offset: usize,
        /// Human-readable parse failure message.
        msg: String,
    },

    /// Required TopoJSON property or object member is missing.
    #[error("TopoJSON missing required field '{0}'")]
    TopoJsonMissing(String),

    /// Unknown TopoJSON `type` token.
    #[error("Unknown TopoJSON type '{0}'")]
    TopoJsonType(String),

    /// Topology graph/object resolution error.
    #[error("Invalid TopoJSON topology: {0}")]
    TopoJsonTopology(String),

    /// GML parse error with byte offset and parser detail.
    #[error("GML parse error at offset {offset}: {msg}")]
    GmlParse {
        /// Byte offset near where parsing failed.
        offset: usize,
        /// Human-readable parse failure message.
        msg: String,
    },

    /// GPX parse error with byte offset and parser detail.
    #[error("GPX parse error at offset {offset}: {msg}")]
    GpxParse {
        /// Byte offset near where parsing failed.
        offset: usize,
        /// Human-readable parse failure message.
        msg: String,
    },

    /// KMZ container or KML payload processing error.
    #[error("KMZ error: {0}")]
    Kmz(String),

    /// MapInfo MIF/MID parse error with line number and detail.
    #[error("MIF/MID parse error at line {line}: {msg}")]
    MifParse {
        /// 1-based line number near where parsing failed.
        line: usize,
        /// Human-readable parse failure message.
        msg: String,
    },

    /// OSM PBF decoding/validation error.
    #[error("OSM PBF error: {0}")]
    OsmPbf(String),

    /// GeoParquet read/write or schema conversion error.
    #[error("GeoParquet error: {0}")]
    GeoParquet(String),

    /// File failed FlatGeobuf signature/structure validation.
    #[error("Not a valid FlatGeobuf file: {0}")]
    NotFlatGeobuf(String),

    /// FlatGeobuf feature-level decoding/validation error.
    #[error("Invalid FlatGeobuf feature {index}: {msg}")]
    InvalidFgbFeature {
        /// Zero-based feature index.
        index: usize,
        /// Human-readable decode/validation message.
        msg: String,
    },

    /// File failed GeoPackage container validation.
    #[error("Not a valid GeoPackage: {0}")]
    NotGeoPackage(String),

    /// GeoPackage schema/table/metadata error.
    #[error("GeoPackage schema error: {0}")]
    GpkgSchema(String),

    /// Internal SQLite engine error while reading/writing GeoPackage.
    #[error("SQLite error: {0}")]
    Sqlite(String),

    /// CRS/projection transform error.
    #[error("Projection error: {0}")]
    Projection(String),

    /// Invalid WKB payload with failing offset and message.
    #[error("Invalid WKB at offset {offset}: {msg}")]
    InvalidWkb {
        /// Byte offset where WKB decoding failed.
        offset: usize,
        /// Human-readable WKB parse message.
        msg: String,
    },

    /// Encountered an unsupported WKB geometry type code.
    #[error("{}", format_unsupported_wkb_type(*.0))]
    UnsupportedWkbType(u32),

    /// Requested field name does not exist in schema.
    #[error("Field '{0}' not found")]
    FieldNotFound(String),

    /// Feature/attribute index is outside valid bounds.
    #[error("Feature index {index} out of range (len={len})")]
    OutOfRange {
        /// Requested index.
        index: usize,
        /// Collection length.
        len: usize,
    },

    /// Input/output data length does not match expected size.
    #[error("Data size mismatch: expected {expected}, got {actual}")]
    SizeMismatch {
        /// Expected item/byte count.
        expected: usize,
        /// Actual item/byte count.
        actual: usize,
    },

    /// Feature exists in API surface but is not implemented yet.
    #[error("Not implemented: {0}")]
    NotImplemented(String),

    /// The encoded output would exceed the maximum size supported by the target format.
    #[error("Output file too large for format: {0}")]
    FileTooLarge(String),
}

fn format_unsupported_wkb_type(code: u32) -> String {
    match crate::drivers::vector::wkb::unsupported_wkb_type_name(code) {
        Some(name) => format!("unsupported WKB geometry type {code} ({name})"),
        None => format!("unsupported WKB geometry type {code}"),
    }
}
