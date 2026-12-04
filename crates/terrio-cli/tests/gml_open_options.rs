// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! `terrio convert` with GML open options and `--s-srs` (issues #1510 and #1511): servers that
//! write EPSG:2180 northing first under a short name, or declare the wrong CRS, are corrected
//! before reprojection.

use std::path::Path;
use std::process::Command;

fn fixture(name: &str) -> String {
    format!("{}/../terrio/tests/data/gml_options/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn convert(input: &str, output: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_terrio"))
        .env_remove("TERRIO_ALLOWED_DRIVERS")
        .args(["convert", input, output.to_str().unwrap()])
        .args(args)
        .output()
        .unwrap()
}

/// The first vertex of each exterior ring of a GeoJSON output, and its properties.
fn read(path: &Path) -> (Vec<(f64, f64)>, Vec<serde_json::Value>) {
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let features = doc["features"].as_array().unwrap();
    let vertices = features
        .iter()
        .map(|f| {
            let v = &f["geometry"]["coordinates"][0][0];
            (v[0].as_f64().unwrap(), v[1].as_f64().unwrap())
        })
        .collect();
    (vertices, features.iter().map(|f| f["properties"].clone()).collect())
}

#[test]
fn swap_coordinates_and_source_srs_apply_before_reprojection() {
    let dir = tempfile::tempdir().unwrap();
    // The reference: a URN srsName whose northing-first order is swapped automatically.
    let reference = dir.path().join("reference.geojson");
    let out = convert(&fixture("parcels_urn.gml"), &reference, &["--t-srs", "EPSG:4326"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (expected, _) = read(&reference);
    for (lon, lat) in &expected {
        assert!((14.0..25.0).contains(lon) && (49.0..55.0).contains(lat), "{lon} {lat}");
    }

    // A short EPSG:2180 name over northing-first coordinates needs SWAP_COORDINATES=YES.
    let swapped = dir.path().join("swapped.geojson");
    let out = convert(&fixture("parcels_short.gml"), &swapped, &["--oo", "SWAP_COORDINATES=YES", "--t-srs", "EPSG:4326"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(&swapped).0, expected);
    let unswapped = dir.path().join("unswapped.geojson");
    assert!(convert(&fixture("parcels_short.gml"), &unswapped, &["--t-srs", "EPSG:4326"]).status.success());
    assert_ne!(read(&unswapped).0, expected);

    // A server declaring the wrong CRS: --s-srs replaces it before reprojecting.
    let wrong = dir.path().join("wrong_crs.gml");
    std::fs::write(&wrong, std::fs::read_to_string(fixture("parcels_short.gml")).unwrap().replace("EPSG:2180", "EPSG:2177")).unwrap();
    let declared = dir.path().join("declared.geojson");
    assert!(convert(wrong.to_str().unwrap(), &declared, &["--oo", "SWAP_COORDINATES=YES", "--t-srs", "EPSG:4326"]).status.success());
    assert_ne!(read(&declared).0, expected);
    let overridden = dir.path().join("overridden.geojson");
    let out = convert(
        wrong.to_str().unwrap(),
        &overridden,
        &["--oo", "SWAP_COORDINATES=YES", "--s-srs", "EPSG:2180", "--t-srs", "EPSG:4326", "--oo", "GML_FIELDTYPES=ALWAYS_STRING"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (vertices, properties) = read(&overridden);
    assert_eq!(vertices, expected);
    assert_eq!(properties[0]["numer_obrebu"], "0025");
    assert_eq!(properties[0]["powierzchnia"], "0.1500");

    let bad = convert(&fixture("parcels_short.gml"), &dir.path().join("bad.geojson"), &["--oo", "SWAP_COORDINATES=SOMETIMES"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("SWAP_COORDINATES"));
}

#[test]
fn mcp_tool_calls_refuse_the_xsd_option() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture("parcels_urn.gml");
    let xsd = format!("XSD={}", fixture("dzialka_schema.xsd"));
    let out = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let (streamed, whole) = (out("streamed.geojson"), out("whole.gpkg"));
    // GML is read whole; GeoJSON to GeoJSON takes the streaming path, which reads the options too.
    let points = out("points.geojson");
    std::fs::write(
        &points,
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#,
    )
    .unwrap();
    let run = |mcp: bool, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_terrio"));
        command.env_remove("TERRIO_ALLOWED_DRIVERS").env_remove("TERRIO_UI_TOOL").env_remove("TERRIO_MCP_TOOL");
        if mcp {
            command.env("TERRIO_MCP_TOOL", args[0]);
        }
        command.args(args).output().unwrap()
    };
    // `convert` checks the options on its streaming path and on its whole-dataset path (which
    // `--preserve-fid` selects); `info` checks them too.
    let calls: [Vec<&str>; 3] = [
        vec!["convert", &points, &streamed, "--oo", &xsd],
        vec!["convert", &input, &whole, "--preserve-fid", "--oo", &xsd],
        vec!["info", &input, "--oo", &xsd],
    ];
    for args in &calls {
        let refused = run(true, args);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success() && stderr.contains("not accepted in MCP tool calls"), "{args:?}: {stderr}");
        let accepted = run(false, args);
        assert!(accepted.status.success(), "{args:?}: {}", String::from_utf8_lossy(&accepted.stderr));
    }
}
