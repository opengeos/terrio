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

/// Between GeoParquet files, the features written are those of the clip of the whole layer, for each
/// geometry type (declared or not) and each way to give the region, and the columns keep their types.
#[test]
fn a_clip_between_geoparquet_files_keeps_the_types_of_the_columns() {
    use terrio::ops::vector_clip::{ClipRegion, clip};
    use terrio::{FieldDef, FieldType, FieldValue};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let file = |name: &str| path.join(name).to_str().unwrap().to_string();
    let read = |name: &str| terrio::open_vector(&file(name), &Default::default()).unwrap();
    let points = ["POINT (1 1)", "POINT (2 2)", "POINT (5 5)", "POINT (0.5 1)"];
    let lines = ["LINESTRING Z (-1 1 0,3 1 40)", "LINESTRING Z (5 5 1,6 6 2)", "LINESTRING Z (-1 0.5 1,1 0.5 2,1 -1 3,1.5 -1 4,1.5 1 5)"];
    let polygons = [
        "POLYGON ((0.5 0.5,1.5 0.5,1.5 1.5,0.5 1.5,0.5 0.5))",
        // Two parts inside the region.
        "POLYGON ((0.2 -1,1.8 -1,1.8 1,1.2 1,1.2 -0.5,0.8 -0.5,0.8 1,0.2 1,0.2 -1))",
        "POLYGON ((2 0,4 0,4 2,2 2,2 0))",
        "POLYGON ((5 5,6 5,6 6,5 5))",
    ];
    let multi = ["MULTIPOLYGON (((0 0,1 0,1 1,0 0)),((8 8,9 8,9 9,8 8)))", "MULTIPOLYGON (((5 5,6 5,6 6,5 5)))"];
    let mixed: Vec<&str> = points.iter().chain(&polygons).chain(&multi).copied().collect();
    let square = "POLYGON ((0 0,2 0,2 2,0 2,0 0))";
    let regions: [(&[&str], ClipRegion); 4] = [
        (&["--bbox", "0,0,2,2"], ClipRegion::bbox([0., 0., 2., 2.], None).unwrap()),
        (&["--geometry", square], ClipRegion::parse(square, None).unwrap()),
        (
            &["--bbox", "0,0,222639,222684", "--bbox-crs", "EPSG:3857"],
            ClipRegion::bbox([0., 0., 222639., 222684.], Some(terrio::crs::SpatialRef::from_epsg(3857).unwrap())).unwrap(),
        ),
        (&["--bbox", "50,50,51,51"], ClipRegion::bbox([50., 50., 51., 51.], None).unwrap()),
    ];
    for (kind, wkts) in [("points", &points[..]), ("lines", &lines), ("polygons", &polygons), ("multi", &multi), ("mixed", &mixed)] {
        let mut layer = terrio::Layer::new("in");
        layer = layer.with_epsg(4326);
        for (name, ty) in [("name", FieldType::Text), ("n", FieldType::Integer), ("values", FieldType::Json)] {
            layer.schema.add_field(FieldDef::new(name, ty));
        }
        let geometries = wkts.iter().map(|w| Some(terrio::Geometry::from_wkt(w).unwrap())).chain([None]);
        for (i, geometry) in geometries.enumerate() {
            let values = if i == 1 { FieldValue::Null } else { FieldValue::Text(format!("[{i}.5,{i}.25]")) };
            let attributes = vec![FieldValue::Text(format!("{kind} {i}")), FieldValue::Integer(i as i64), values];
            layer.push(terrio::Feature { fid: i as u64 + 1, geometry, attributes });
        }
        let mut options = terrio::VectorWriteOptions::default();
        options
            .parquet
            .list_types
            .insert("values".into(), terrio::ops::vector_schema::OgrType::new(terrio::ops::vector_schema::OgrFieldType::RealList));
        terrio::write_vector(&[layer], &file("in.parquet"), &options).unwrap();
        let source = read("in.parquet");
        for (args, region) in &regions {
            let what = format!("{kind} {args:?}");
            let out = run(&[&["vector-clip", "in.parquet", "out.parquet", "--overwrite"], *args].concat(), path);
            assert!(out.status.success(), "{what}: {}", String::from_utf8_lossy(&out.stderr));
            terrio::write_vector(&[clip(&source.layers[0], region).unwrap()], &file("whole.parquet"), &options).unwrap();
            let (got, whole) = (read("out.parquet"), read("whole.parquet"));
            assert_eq!(got.list_types.values().next(), source.list_types.values().next(), "{what}");
            let (got, whole) = (&got.layers[0], &whole.layers[0]);
            let header = |l: &terrio::Layer| format!("{:?} {:?} {:?}", l.geom_type, l.crs, l.schema.fields());
            assert_eq!(header(got), header(whole), "{what}");
            let rows = |l: &terrio::Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
            assert_eq!(rows(got), rows(whole), "{what}");
        }
    }
    // An invalid feature near the region: the clip fails, and an output that exists stays as it was.
    let bow = terrio::Geometry::from_wkt("POLYGON ((0 0,2 2,2 0,0 2,0 0))").unwrap();
    let mut layer = read("in.parquet").layers.remove(0);
    layer.features.push(terrio::Feature { fid: 100, geometry: Some(bow), attributes: vec![FieldValue::Null; 3] });
    terrio::write_vector(&[layer], &file("bad.parquet"), &Default::default()).unwrap();
    let before = std::fs::read(file("out.parquet")).unwrap();
    for output in ["out.parquet", "new.parquet"] {
        let out = run(&["vector-clip", "bad.parquet", output, "--overwrite", "--bbox", "0,0,2,2"], path);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("run make-valid first"), "{output}");
    }
    assert_eq!(std::fs::read(file("out.parquet")).unwrap(), before);
    assert!(!std::fs::exists(file("new.parquet")).unwrap());
    // Features added to a file, and an output that is the input.
    let clipped = clip(&read("in.parquet").layers[0], &regions[0].1).unwrap().features.len();
    let out = run(&["vector-clip", "in.parquet", "added.parquet", "--bbox", "0,0,2,2"], path);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for (output, mode, features) in [("added.parquet", "--append", 2 * clipped), ("in.parquet", "--overwrite", clipped)] {
        let out = run(&["vector-clip", "in.parquet", output, mode, "--bbox", "0,0,2,2"], path);
        assert!(out.status.success(), "{output}: {}", String::from_utf8_lossy(&out.stderr));
        let got = read(output);
        assert_eq!((got.list_types.len(), got.layers[0].len()), (1, features), "{output}");
    }
}
