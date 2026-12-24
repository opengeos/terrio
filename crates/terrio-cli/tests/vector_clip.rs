//! Vector clip CLI parsing, output safety and automatic MCP discovery.
use std::process::Command;

fn run(args: &[&str], path: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(path).output().unwrap()
}
#[test]
fn clip_bbox_and_geometry_preserve_values_and_refuse_accidental_overwrites() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    std::fs::write(path.join("input.geojson"),r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"road"},"geometry":{"type":"LineString","coordinates":[[-1,1],[3,1]]}},{"type":"Feature","properties":{"name":"outside"},"geometry":{"type":"Point","coordinates":[5,5]}}]}"#).unwrap();
    let args = ["vector-clip", "input.geojson", "out.geojson", "--bbox", "0,0,2,2"];
    let out = run(&args, path);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let content = std::fs::read(path.join("out.geojson")).unwrap();
    let result: serde_json::Value = serde_json::from_slice(&content).unwrap();
    assert_eq!(result["features"].as_array().unwrap().len(), 1);
    assert_eq!(result["features"][0]["properties"]["name"], "road");
    assert_eq!(result["features"][0]["geometry"]["coordinates"], serde_json::json!([[0.0, 1.0], [2.0, 1.0]]));
    assert!(!run(&args, path).status.success());
    assert_eq!(std::fs::read(path.join("out.geojson")).unwrap(), content);
    let invalid = ["vector-clip", "input.geojson", "invalid.geojson", "--bbox", "0,0,0,1"];
    assert!(!run(&invalid, path).status.success());
    assert!(!path.join("invalid.geojson").exists());
    let missing = ["vector-clip", "input.geojson", "missing.geojson", "--bbox", "0,0,2,2", "--layer", "absent"];
    assert!(!run(&missing, path).status.success());
    assert!(!path.join("missing.geojson").exists());
    let conflicting =
        ["vector-clip", "input.geojson", "conflict.geojson", "--bbox", "0,0,2,2", "--geometry", "POLYGON ((0 0,2 0,2 2,0 2,0 0))"];
    assert!(!run(&conflicting, path).status.success());
    assert!(!path.join("conflict.geojson").exists());
}

#[test]
fn vector_clip_is_an_mcp_tool() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_terrio")).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
    let line = BufReader::new(child.stdout.take().unwrap()).lines().next().unwrap().unwrap();
    let response: serde_json::Value = serde_json::from_str(&line).unwrap();
    let tool = response["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "vector-clip").unwrap();
    assert!(tool["description"].as_str().unwrap().contains("--geometry-crs"));
    assert_eq!(tool["annotations"]["readOnlyHint"], false);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn vector_clip_accepts_inline_geojson_and_wkt_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let geojson = r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"LineString","coordinates":[[-1,1],[3,1]]}}]}"#;
    let out = run(&["vector-clip", geojson, "clipped_json.geojson", "--bbox", "0,0,2,2"], path);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: serde_json::Value = serde_json::from_slice(&std::fs::read(path.join("clipped_json.geojson")).unwrap()).unwrap();
    assert_eq!(result["features"][0]["geometry"]["coordinates"], serde_json::json!([[0.0, 1.0], [2.0, 1.0]]));

    let out = run(&["vector-clip", "LINESTRING (-1 1, 3 1)", "clipped_wkt.geojson", "--bbox", "0,0,2,2"], path);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: serde_json::Value = serde_json::from_slice(&std::fs::read(path.join("clipped_wkt.geojson")).unwrap()).unwrap();
    assert_eq!(result["features"][0]["geometry"]["coordinates"], serde_json::json!([[0.0, 1.0], [2.0, 1.0]]));
}

#[test]
fn vector_clip_reads_only_the_features_near_the_region() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let square =
        r#"{"type":"Feature","properties":{"id":1},"geometry":{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,4],[0,4],[0,0]]]}}"#;
    // Crosses itself, far from the region.
    let bow = r#"{"type":"Feature","properties":{"id":2},"geometry":{"type":"Polygon","coordinates":[[[50,50],[54,54],[54,50],[50,54],[50,50]]]}}"#;
    std::fs::write(path.join("a.geojson"), format!(r#"{{"type":"FeatureCollection","features":[{square},{bow}]}}"#)).unwrap();
    let mut layers = terrio::open_vector(path.join("a.geojson").to_str().unwrap(), &Default::default()).unwrap().layers;
    layers.push(layers[0].clone());
    layers[0].name = "a".into();
    layers[1].name = "b".into();
    for (name, layers) in [("a.fgb", &layers[..1]), ("a.parquet", &layers[..1]), ("a.gpkg", &layers[..1]), ("two.gpkg", &layers[..])] {
        terrio::write_vector(layers, path.join(name).to_str().unwrap(), &Default::default()).unwrap();
        for region in [&["--bbox", "2,2,9,9"][..], &["--geometry", "POLYGON ((2 2,9 2,9 9,2 9,2 2))"]] {
            let mut args = vec!["vector-clip", name, "out.gpkg", "--overwrite"];
            args.extend(region);
            let _ = std::fs::remove_file(path.join("out.gpkg"));
            let out = run(&args, path);
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            let clipped = terrio::open_vector(path.join("out.gpkg").to_str().unwrap(), &Default::default()).unwrap().layers;
            assert_eq!(clipped.iter().map(|l| &l.name).collect::<Vec<_>>(), layers.iter().map(|l| &l.name).collect::<Vec<_>>());
            for l in &clipped {
                assert_eq!(l.len(), 1, "{args:?}");
                assert_eq!(l.features[0].attributes[0].as_i64(), Some(1));
                let b = l.features[0].geometry.as_ref().unwrap().bbox().unwrap();
                assert_eq!((b.min_x, b.min_y, b.max_x, b.max_y), (2., 2., 4., 4.));
            }
        }
        // Near the region, or with a region in a CRS of its own, it is still refused.
        for region in [&["--bbox", "2,2,52,52"][..], &["--bbox", "2,2,9,9", "--bbox-crs", "EPSG:4326"]] {
            let mut args = vec!["vector-clip", name, "refused.gpkg"];
            args.extend(region);
            let out = run(&args, path);
            assert!(!out.status.success(), "{args:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("run make-valid first"), "{args:?}");
        }
    }
}
