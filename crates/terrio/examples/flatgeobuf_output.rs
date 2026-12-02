//! Generate the files checked by scripts/conformance.py --only flatgeobuf-output.

use std::path::Path;
use terrio::stream::{FeatureWriter, FlatGeobufIndex, FlatGeobufWriteOptions, open_layers};
use terrio::vector::Coord;
use terrio::vector::schema::{DeclaredCrs, DeclaredField, DeclaredGeometry, DeclaredSchema, Dimension, FieldKind};
use terrio::{Feature, FieldType, FieldValue, Geometry, GeometryType, Result};

fn writer(output: &Path, name: &str, schema: &DeclaredSchema, index: FlatGeobufIndex) -> Result<FeatureWriter> {
    let options = FlatGeobufWriteOptions { index, ..Default::default() };
    FeatureWriter::create_flatgeobuf(&output.join(name).to_string_lossy(), schema, &options)
}

fn synthetic(output: &Path) -> Result<()> {
    let mut rank = DeclaredField::new("rank", FieldKind::Int16);
    rank.nullable = false;
    rank.width = Some(5);
    let schema = DeclaredSchema {
        name: Some("outlets".into()),
        geometry: Some(DeclaredGeometry {
            kind: Some(GeometryType::Polygon),
            z: Dimension::Required,
            m: Dimension::Required,
            ..Default::default()
        }),
        fields: vec![
            rank,
            DeclaredField::new("level", FieldKind::Float32),
            DeclaredField::new("active", FieldKind::Boolean),
            DeclaredField::new("details", FieldKind::Json),
        ],
        crs: Some(DeclaredCrs { authority: Some("EPSG".into()), code: Some(4326), ..Default::default() }),
        ..Default::default()
    };
    writer(output, "empty.fgb", &schema, FlatGeobufIndex::Required)?.finish()?;
    let mut w = writer(output, "outlets.fgb", &schema, FlatGeobufIndex::Disabled)?;
    for i in [2i16, 0, 9, 1] {
        let x = if i == 0 { -0.0 } else { f64::from(i) };
        let zm = |x, y, z, m| Coord { x, y, z: Some(z), m: Some(m) };
        let geometry = Geometry::polygon(
            vec![zm(x, 0.0, 5.0, -0.0), zm(x + 0.5, 0.0, 6.0, 2.0), zm(x + 0.5, 1.0, 7.0, 3.0), zm(x, 0.0, 1.0, 4.0)],
            vec![],
        );
        w.write_features(&[Feature {
            fid: i as u64,
            geometry: Some(geometry),
            attributes: vec![
                FieldValue::Integer(i64::from(i) - 32768),
                FieldValue::Float(if i == 0 { -0.0 } else { f64::from(i) + 0.25 }),
                FieldValue::Boolean(i % 2 == 0),
                if i == 9 { FieldValue::Null } else { FieldValue::Text(format!("{{ \"rank\": {i} }}")) },
            ],
        }])?;
    }
    w.finish()
}

/// Declare the FlatGeobuf kind that reads back as the source field's type.
fn kind(field_type: FieldType) -> Result<FieldKind> {
    Ok(match field_type {
        FieldType::Integer => FieldKind::Int64,
        FieldType::Float => FieldKind::Float64,
        FieldType::Boolean => FieldKind::Boolean,
        FieldType::Text => FieldKind::Text,
        FieldType::Json => FieldKind::Json,
        FieldType::DateTime => FieldKind::DateTime,
        FieldType::Blob => FieldKind::Binary,
        other => return Err(terrio::Error::Unsupported(format!("FlatGeobuf has no {other:?} field type"))),
    })
}

fn counties(source: &str, output: &Path) -> Result<()> {
    let mut layers = open_layers(source, &Default::default(), 256)?;
    let layer = layers.first_mut().ok_or_else(|| terrio::Error::InvalidData("expected a US counties layer".into()))?;
    let schema = DeclaredSchema {
        name: Some(layer.layer().name.clone()),
        fields: layer
            .layer()
            .schema
            .fields()
            .iter()
            .map(|f| Ok(DeclaredField::new(&f.name, kind(f.field_type)?)))
            .collect::<Result<_>>()?,
        geometry: Some(DeclaredGeometry::default()),
        crs: Some(DeclaredCrs {
            authority: Some("EPSG".into()),
            code: layer.layer().crs_epsg().map(i64::from),
            wkt: layer.layer().crs_wkt().map(str::to_owned),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut indexed = writer(output, "counties-indexed.fgb", &schema, FlatGeobufIndex::Required)?;
    let mut ordered = writer(output, "counties-ordered.fgb", &schema, FlatGeobufIndex::Disabled)?;
    while let Some(chunk) = layer.read_chunk(256)? {
        indexed.write(&chunk)?;
        ordered.write(&chunk)?;
    }
    indexed.finish()?;
    ordered.finish()
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, output] = args.as_slice() else {
        return Err(terrio::Error::InvalidArgument("usage: flatgeobuf_output UScounties.fgb OUTPUT_DIRECTORY".into()));
    };
    let output = Path::new(output);
    synthetic(output)?;
    counties(source, output)
}
