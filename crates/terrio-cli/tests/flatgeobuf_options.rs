// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! `terrio convert --lco` with GDAL 3.13.3's FlatGeobuf layer creation options: `SPATIAL_INDEX=NO`
//! writes no index and keeps the input order, and a value GDAL would only warn about is refused.

use std::path::Path;
use std::process::{Command, Output};

fn convert(input: &Path, output: &Path, lco: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_terrio"));
    command.arg("convert").arg(input).arg(output);
    for option in lco {
        command.args(["--lco", option]);
    }
    command.output().unwrap()
}

fn order(path: &Path, dir: &Path) -> Vec<i64> {
    let back = dir.join("back.geojson");
    assert!(convert(path, &back, &[]).status.success());
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(back).unwrap()).unwrap();
    doc["features"].as_array().unwrap().iter().map(|f| f["properties"]["n"].as_i64().unwrap()).collect()
}

#[test]
fn convert_writes_flatgeobuf_without_an_index_in_input_order() {
    let dir = tempfile::tempdir().unwrap();
    let input_order: Vec<i64> = (0..64).map(|k| (k * 37) % 64).collect();
    let features: Vec<_> = input_order
        .iter()
        .map(|&i| {
            serde_json::json!({"type": "Feature", "properties": {"n": i}, "geometry": {"type": "Point", "coordinates": [(i % 8) * 10, (i / 8) * 10]}})
        })
        .collect();
    let source = dir.path().join("grid.geojson");
    std::fs::write(&source, serde_json::json!({"type": "FeatureCollection", "features": features}).to_string()).unwrap();
    let (indexed, flat) = (dir.path().join("indexed.fgb"), dir.path().join("flat.fgb"));
    assert!(convert(&source, &indexed, &[]).status.success());
    assert!(convert(&source, &flat, &["SPATIAL_INDEX=NO", "TITLE=Grid", "DESCRIPTION=A grid"]).status.success());
    assert_eq!(order(&flat, dir.path()), input_order);
    assert_ne!(order(&indexed, dir.path()), input_order);
    // The 64 nodes and 5 parents of the tree, 40 bytes each; the title and description add to the header.
    let sizes = |p: &Path| std::fs::metadata(p).unwrap().len();
    assert!(sizes(&indexed) > sizes(&flat) + 69 * 40 - 100, "{} vs {}", sizes(&indexed), sizes(&flat));
    let refused = convert(&source, &dir.path().join("bad.fgb"), &["SPATIAL_INDEX=MAYBE"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("SPATIAL_INDEX"));
    assert!(!dir.path().join("bad.fgb").exists());
}
