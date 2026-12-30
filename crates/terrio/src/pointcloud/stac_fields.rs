// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! What STAC says of any open point cloud: its CRS and its dimensions (`pc:schemas`).

use super::crs::LasCrs;
use super::las::Field;
use super::values::ValueType;
use super::{PointCloudReader, names};
use serde_json::{Value, json};

/// The order PDAL lists the LAS dimensions in.
const PDAL_ORDER: &[&str] = &[
    "X",
    "Y",
    "Z",
    "Intensity",
    "ReturnNumber",
    "NumberOfReturns",
    "ScanDirectionFlag",
    "EdgeOfFlightLine",
    "Classification",
    "Synthetic",
    "KeyPoint",
    "Withheld",
    "Overlap",
    "ScanAngleRank",
    "UserData",
    "PointSourceId",
    "GpsTime",
    "ScanChannel",
    "Red",
    "Green",
    "Blue",
    "Infrared",
];

/// The horizontal and vertical CRS of an open point cloud.
pub(super) fn las_crs(reader: &PointCloudReader) -> LasCrs {
    let (vertical_epsg, vertical_name) = reader.vertical_crs();
    LasCrs { horizontal: reader.crs().clone(), vertical_epsg, vertical_name }
}

/// The STAC `pc:schemas` type name and byte size of a `ValueType`.
fn schema_type(kind: ValueType) -> (&'static str, usize) {
    match kind {
        ValueType::U8 => ("unsigned", 1),
        ValueType::U16 => ("unsigned", 2),
        ValueType::U32 => ("unsigned", 4),
        ValueType::U64 => ("unsigned", 8),
        ValueType::I8 => ("signed", 1),
        ValueType::I16 => ("signed", 2),
        ValueType::I32 => ("signed", 4),
        ValueType::I64 => ("signed", 8),
        ValueType::F32 => ("floating", 4),
        ValueType::F64 => ("floating", 8),
    }
}

/// `pc:schemas`: the dimensions under PDAL's names, types and order.
///
/// Recognized standard dimensions map to PDAL's names while custom extra dimensions keep their
/// original names. Extra dimensions with a non-unit scale or non-zero offset are advertised as
/// 8-byte `floating` (`Double`), matching PDAL 2.10.2 (`LasReader::addDimensions`).
pub(super) fn schemas(reader: &PointCloudReader) -> Vec<Value> {
    let las = matches!(reader.format_name(), "LAS" | "LAZ" | "COPC");
    let mut out: Vec<(String, &str, usize)> = if let Some(layout) = reader.layout() {
        layout
            .fields
            .iter()
            .map(|f| {
                // PDAL reads the scan angle of every point format as a float of degrees.
                if f.name == "scan_angle" || f.name == "scan_angle_rank" {
                    return ("ScanAngleRank".to_string(), "floating", 4);
                }
                if matches!(f.field, Field::Extra(_)) {
                    let pdal = names::pdal_standard_ignore_case(&f.name).map(str::to_string).unwrap_or_else(|| f.name.clone());
                    let nonstandard = f.scale.is_some_and(|s| s != 1.0) || f.offset.is_some_and(|o| o != 0.0);
                    let (kind, size) = if nonstandard { ("floating", 8) } else { schema_type(f.value_type) };
                    return (pdal, kind, size);
                }
                let pdal = names::standard_to_pdal(&f.name).map(str::to_string).unwrap_or_else(|| f.name.clone());
                let (kind, size) = schema_type(f.value_type);
                (pdal, kind, size)
            })
            .collect()
    } else {
        let ept = reader.ept_info();
        reader
            .dimensions()
            .into_iter()
            .map(|(name, kind)| {
                // PDAL reads the scan angle of every point format as a float of degrees.
                if name == "scan_angle" || name == "scan_angle_rank" {
                    return ("ScanAngleRank".to_string(), "floating", 4);
                }
                let ept_dim = ept.and_then(|info| info.schema.iter().find(|d| names::from_pdal(&d.name) == name));
                let pdal = names::standard_to_pdal(&name).map(str::to_string).or_else(|| ept_dim.map(|d| d.name.clone())).unwrap_or(name);
                let nonstandard = ept_dim.is_some_and(|d| d.scale.is_some_and(|s| s != 1.0) || d.offset.is_some_and(|o| o != 0.0));
                let (kind, size) = if nonstandard { ("floating", 8) } else { schema_type(kind) };
                (pdal, kind, size)
            })
            .collect()
    };
    // PDAL lists an overlap flag for every LAS point format, those without one included.
    if las && !out.iter().any(|(name, ..)| name == "Overlap") {
        out.push(("Overlap".to_string(), "unsigned", 1));
    }
    // A stable sort: extra dimensions stay in the file's order, after the standard ones.
    out.sort_by_key(|(name, ..)| PDAL_ORDER.iter().position(|p| p == name).unwrap_or(PDAL_ORDER.len()));
    out.into_iter().map(|(name, kind, size)| json!({ "name": name, "type": kind, "size": size })).collect()
}
