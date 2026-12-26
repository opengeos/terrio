//! The `spatial-join` command: streamed or whole, on new and existing outputs.
use serde_json::{Value, json};
use std::process::{Command, Output};

fn collection(features: &[(Value, Value)]) -> String {
    let features: Vec<_> = features.iter().map(|(p, g)| json!({"type": "Feature", "properties": p, "geometry": g})).collect();
    json!({"type": "FeatureCollection", "features": features}).to_string()
}

#[test]
fn fields_are_joined_by_location_in_every_kind_of_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let run = |args: &[&str]| -> Output { Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(&dir).args(args).output().unwrap() };
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let points = (0..5).map(|i| (json!({"n": i, "name": format!("p{i}")}), json!({"type": "Point", "coordinates": [i, 0]})));
    std::fs::write(path("points.geojson"), collection(&points.collect::<Vec<_>>())).unwrap();
    let square = |x0: f64, x1: f64| json!({"type": "Polygon", "coordinates": [[[x0, -1], [x1, -1], [x1, 1], [x0, 1], [x0, -1]]]});
    std::fs::write(
        path("zones.geojson"),
        collection(&[(json!({"name": "a", "class": 1}), square(0.5, 3.0)), (json!({"name": "b", "class": 2}), square(1.5, 2.5))]),
    )
    .unwrap();
    for ext in ["gpkg", "parquet", "fgb"] {
        ok(&["convert", "points.geojson", &format!("points.{ext}")]);
    }
    let rows = |file: &str| -> Vec<Value> {
        let (file, layer) = file.split_once('#').unwrap_or((file, ""));
        let layer: &[&str] = if layer.is_empty() { &[] } else { &["--layer", layer] };
        ok(&[&["convert", file, "read.geojson", "--overwrite"], layer].concat());
        let data: Value = serde_json::from_slice(&std::fs::read(path("read.geojson")).unwrap()).unwrap();
        let of = |f: &Value| json!([f["geometry"]["coordinates"][0], f["properties"]]);
        let mut rows: Vec<Value> = data["features"].as_array().unwrap().iter().map(of).collect();
        // The spatial index of a FlatGeobuf file puts its features in another order.
        rows.sort_by_key(|r| (r[1]["n"].as_i64(), r[1]["name_right"].to_string()));
        rows
    };
    let row = |i: i64, name: &str, class: i64| json!([i as f64, {"n": i, "name": format!("p{i}"), "name_right": name, "class": class}]);
    let alone = |i: i64| json!([i as f64, {"n": i, "name": format!("p{i}"), "name_right": null, "class": null}]);
    let both = [row(1, "a", 1), row(2, "a", 1), row(2, "b", 2), row(3, "a", 1)];
    let within = [row(1, "a", 1), row(2, "a", 1), row(2, "b", 2)];
    let left = [alone(0), row(1, "a", 1), row(2, "a", 1), row(2, "b", 2), row(3, "a", 1), alone(4)];
    for from in ["gpkg", "parquet", "fgb", "geojson"] {
        for to in ["gpkg", "parquet", "fgb", "geojson"] {
            let (src, dst) = (format!("points.{from}"), format!("out_{from}.{to}"));
            let join = |more: &[&str]| ok(&[&["spatial-join", &src, "zones.geojson", &dst][..], more].concat());
            join(&[]);
            assert_eq!(rows(&dst), both, "{dst}");
            join(&["--predicate", "within", "--overwrite"]);
            assert_eq!(rows(&dst), within, "{dst}");
            join(&["--how", "left", "--overwrite"]);
            assert_eq!(rows(&dst), left, "{dst}");
            let before = std::fs::read(path(&dst)).unwrap();
            assert!(!run(&["spatial-join", &src, "zones.geojson", &dst]).status.success());
            assert_eq!(std::fs::read(path(&dst)).unwrap(), before, "{dst}");
        }
    }
    ok(&["spatial-join", "zones.geojson", "points.gpkg", "contains.geojson", "--predicate", "contains"]);
    assert_eq!(rows("contains.geojson").len(), 3);
    ok(&["spatial-join", "points.gpkg", "zones.geojson", "out_gpkg.gpkg", "--append", "--nln", "again"]);
    assert_eq!(rows("out_gpkg.gpkg#again"), both);
    let error = |args: &[&str], message: &str| {
        let out = run(args);
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && text.contains(message), "{args:?}: {text}");
    };
    // A Shapefile named without its extension, or of which a companion is there.
    ok(&["convert", "points.gpkg", "shape.shp"]);
    let before = std::fs::read(path("shape.dbf")).unwrap();
    for gone in [None, Some("shape.shp")] {
        if let Some(file) = gone {
            std::fs::remove_file(path(file)).unwrap();
        }
        for name in ["shape", "shape.shp"] {
            error(&["spatial-join", "points.gpkg", "zones.geojson", name, "--format", "Shapefile"], "output exists");
            assert_eq!(std::fs::read(path("shape.dbf")).unwrap(), before);
        }
    }
    ok(&["spatial-join", "points.gpkg", "zones.geojson", "shape", "--format", "Shapefile", "--overwrite"]);
    assert_eq!(rows("shape.shp").len(), 4);
    error(&["spatial-join", "points.gpkg", "out_gpkg.gpkg", "x.gpkg"], "choose one with --right-layer");
    error(&["spatial-join", "out_gpkg.gpkg", "zones.geojson", "x.gpkg"], "2 layers: choose one");
    error(&["spatial-join", "out_gpkg.gpkg", "zones.geojson", "x.shp"], "2 layers: choose one");
    ok(&["spatial-join", "out_gpkg.gpkg", "zones.geojson", "again.gpkg", "--layer", "again"]);
    error(
        &["spatial-join", "points.gpkg", "zones.geojson", "x.gpkg", "--predicate", "near"],
        "possible values: intersects, within, contains",
    );
    ok(&["convert", "zones.geojson", "zones3857.gpkg", "--t-srs", "EPSG:3857"]);
    error(&["spatial-join", "points.gpkg", "zones3857.gpkg", "x.gpkg"], "same CRS");
    assert!(!path("x.gpkg").exists());
}
