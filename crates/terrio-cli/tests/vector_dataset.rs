//! The dataset-level vector commands (`concat`, `partition`, `set-field-type`, `make-point`,
//! `create`, `export-schema`) run as the command line runs them.

use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(dir).output().unwrap()
}

fn ok(args: &[&str], dir: &Path) -> String {
    let result = run(args, dir);
    assert!(result.status.success(), "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
    String::from_utf8_lossy(&result.stdout).into_owned()
}

fn fails(args: &[&str], dir: &Path) -> String {
    let result = run(args, dir);
    assert!(!result.status.success(), "{args:?} should fail");
    String::from_utf8_lossy(&result.stderr).into_owned()
}

fn layers(path: &Path) -> Vec<terrio::Layer> {
    terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap().layers
}

const PLACES: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"state":"TN","n":1,"lon":"-86.5","lat":36.1},"geometry":{"type":"Point","coordinates":[0,0]}},
{"type":"Feature","properties":{"state":"NY","n":2,"lon":"-74.0","lat":40.7},"geometry":{"type":"Point","coordinates":[1,1]}},
{"type":"Feature","properties":{"state":"TN","n":3,"lon":"-84.0","lat":35.9},"geometry":{"type":"Point","coordinates":[2,2]}}]}"#;

#[test]
fn concat_partition_and_points() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("a.geojson"), PLACES).unwrap();
    std::fs::write(d.join("b.geojson"), PLACES).unwrap();

    ok(&["concat", "a.geojson", "b.geojson", "single.gpkg", "--mode", "single", "--source-layer-field-name", "src"], d);
    let merged = layers(&d.join("single.gpkg"));
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].name, "merged");
    assert_eq!(merged[0].len(), 6);
    assert_eq!(merged[0].features[3].attributes[0], terrio::FieldValue::Text("b".into()));
    ok(&["concat", "a.geojson", "b.geojson", "stack.gpkg", "--mode", "stack", "--output-layer", "{DS_INDEX}_{LAYER_NAME}"], d);
    assert_eq!(layers(&d.join("stack.gpkg")).iter().map(|l| l.name.clone()).collect::<Vec<_>>(), ["0_a", "1_b"]);
    assert!(fails(&["concat", "a.geojson", "x.gpkg", "--output-layer", "x"], d).contains("merge-per-layer-name"));

    ok(&["partition", "a.geojson", "parts", "--field", "state", "-f", "GPKG"], d);
    assert_eq!(layers(&d.join("parts/a/state=TN/part_0000000001.gpkg"))[0].len(), 2);
    assert!(fails(&["partition", "a.geojson", "parts", "--field", "state", "-f", "GPKG"], d).contains("already exists"));
    ok(&["partition", "a.geojson", "parts", "--field", "state", "-f", "GPKG", "--overwrite"], d);
    // A directory that is not a partitioned dataset is not removed.
    std::fs::create_dir_all(d.join("keep/sub")).unwrap();
    std::fs::write(d.join("keep/sub/precious.txt"), "x").unwrap();
    assert!(fails(&["partition", "a.geojson", "keep", "--field", "state", "-f", "GPKG", "--overwrite"], d).contains("refusing"));
    assert!(d.join("keep/sub/precious.txt").exists());
    ok(&["partition", "a.geojson", "flat", "--field", "n", "--scheme", "flat", "-f", "GeoJSON", "--omit-partitioned-field"], d);
    assert_eq!(layers(&d.join("flat/a_2_0000000001.json"))[0].schema.field_index("n"), None);
    // The format of the input by default.
    ok(&["partition", "a.geojson", "same", "--field", "state"], d);
    assert_eq!(layers(&d.join("same/a/state=TN/part_0000000001.json"))[0].len(), 2);
    // A CityJSON document with a `.geojson` extension still writes CityJSON by default.
    let city = r#"{"type":"CityJSON","version":"2.0","transform":{"scale":[1,1,1],"translate":[0,0,0]},"vertices":[[0,0,0],[1,0,0],[1,1,0]],"CityObjects":{"b1":{"type":"Building","geometry":[{"type":"MultiSurface","lod":"1","boundaries":[[[0,1,2]]]}]}}}"#;
    std::fs::write(d.join("model.geojson"), city).unwrap();
    ok(&["partition", "model.geojson", "city_parts", "--feature-limit", "1"], d);
    assert_eq!(layers(&d.join("city_parts/CityJSON/part_0000000001.city.json"))[0].len(), 1);

    ok(&["make-point", "a.geojson", "pts.gpkg", "--x", "lon", "--y", "lat", "--dst-crs", "EPSG:4326"], d);
    let pts = layers(&d.join("pts.gpkg"));
    assert_eq!(pts[0].crs_epsg(), Some(4326));
    let Some(terrio::Geometry::Point(c)) = &pts[0].features[1].geometry else { panic!("not a point") };
    assert_eq!((c.x, c.y), (-74.0, 40.7));
    assert!(fails(&["make-point", "a.geojson", "bad.gpkg", "--x", "state", "--y", "lat"], d).contains("invalid value"));
}

/// A file, or standard output, gets the same merged layer, including when a later input widens an
/// integer field past 32 bits.
#[cfg(unix)]
#[test]
fn concat_writes_to_standard_output() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("a.geojson"), PLACES).unwrap();
    ok(&["concat", "a.geojson", "a.geojson", "merged.geojson"], d);
    let out = run(&["concat", "a.geojson", "a.geojson", "/dev/stdout", "-f", "GeoJSON"], d);
    assert!(out.status.success());
    assert!(!out.stdout.is_empty() && out.stdout == std::fs::read(d.join("merged.geojson")).unwrap());

    let wide = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"state":"CA","n":1,"lon":"-122.4","lat":37.7},"geometry":{"type":"Point","coordinates":[3,3]}},
{"type":"Feature","properties":{"state":"WA","n":5000000000,"lon":"-122.3","lat":47.6},"geometry":{"type":"Point","coordinates":[4,4]}}]}"#;
    std::fs::write(d.join("wide.geojson"), wide).unwrap();
    ok(&["concat", "--mode", "single", "a.geojson", "wide.geojson", "merged_wide.geojson"], d);
    let out = run(&["concat", "--mode", "single", "a.geojson", "wide.geojson", "/dev/stdout", "-f", "GeoJSON"], d);
    assert!(out.status.success());
    assert!(!out.stdout.is_empty() && out.stdout == std::fs::read(d.join("merged_wide.geojson")).unwrap());
}

/// The commands that work feature by feature write to standard output what they write to a file.
#[cfg(unix)]
#[test]
fn geometry_commands_write_to_standard_output() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("a.geojson"), PLACES).unwrap();
    let commands: [&[&str]; 5] = [&["centroid"], &["buffer", "-d", "1"], &["simplify", "--tolerance", "1"], &["swap-xy"], &["vertices"]];
    for command in commands {
        let to = |output: &'static str| [&command[..1], &["a.geojson", output, "-f", "GeoJSON"], &command[1..]].concat();
        ok(&to("out.geojson"), d);
        let out = run(&to("/dev/stdout"), d);
        assert!(out.status.success() && !out.stdout.is_empty(), "{command:?}");
        assert!(out.stdout == std::fs::read(d.join("out.geojson")).unwrap(), "{command:?}");
    }
}

/// A pipe takes one collection, whichever feature tells that a field is a 64-bit one.
#[cfg(unix)]
#[test]
fn set_field_type_writes_a_late_wide_integer_to_a_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let feature = |id: i64| format!(r#"{{"type":"Feature","properties":{{"id":{id}}},"geometry":null}}"#);
    let mut features = vec![feature(1); 140_000];
    features.push(feature(5_000_000_000));
    let text = format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(","));
    std::fs::write(d.join("a.geojson"), text).unwrap();
    let to = |output| ["set-field-type", "a.geojson", output, "-f", "GeoJSON", "--field-name", "id", "--dst-field-type", "String"];
    ok(&to("text.geojson"), d);
    let out = run(&to("/dev/stdout"), d);
    assert!(out.status.success());
    assert!(out.stdout == std::fs::read(d.join("text.geojson")).unwrap(), "{} bytes", out.stdout.len());
}

#[test]
fn set_field_type_create_and_export_schema() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("a.geojson"), PLACES).unwrap();
    ok(&["set-field-type", "a.geojson", "typed.gpkg", "--field-name", "lon", "--dst-field-type", "Real"], d);
    assert_eq!(layers(&d.join("typed.gpkg"))[0].features[0].attributes[2], terrio::FieldValue::Float(-86.5));
    ok(&["set-field-type", "a.geojson", "strings.gpkg", "--src-field-type", "Integer", "--field-type", "String"], d);
    assert_eq!(layers(&d.join("strings.gpkg"))[0].features[2].attributes[1], terrio::FieldValue::Text("3".into()));
    assert!(
        fails(&["set-field-type", "a.geojson", "x.gpkg", "--field-name", "nope", "--dst-field-type", "Real"], d)
            .contains("cannot find field")
    );

    ok(
        &[
            "create",
            "new.gpkg",
            "--output-layer",
            "sites",
            "--geometry-type",
            "POINT",
            "--crs",
            "EPSG:32633",
            "--fid",
            "id",
            "--field",
            "name:STRING(20)",
            "--field",
            "total:INTEGER64",
        ],
        d,
    );
    let schema: serde_json::Value = serde_json::from_str(&ok(&["export-schema", "new.gpkg"], d)).unwrap();
    let layer = &schema["layers"][0];
    assert_eq!(layer["name"], "sites");
    assert_eq!(layer["fidColumnName"], "id");
    assert_eq!(layer["geometryFields"][0]["type"], "Point");
    assert_eq!(layer["geometryFields"][0]["coordinateSystem"]["authid"], "EPSG:32633");
    assert_eq!(layer["fields"][0]["width"], 20);
    assert_eq!(layer["fields"][1]["type"], "Integer64");
    assert!(fails(&["create", "new.gpkg", "--output-layer", "x"], d).contains("already exists"));

    // A schema file and a template make the same layers; --update adds layers.
    ok(&["export-schema", "new.gpkg", "-o", "schema.json"], d);
    ok(&["create", "copy.gpkg", "--schema", "schema.json"], d);
    let copy: serde_json::Value = serde_json::from_str(&ok(&["export-schema", "copy.gpkg"], d)).unwrap();
    assert_eq!(copy, schema);
    ok(&["create", "copy.gpkg", "--like", "a.geojson", "--output-layer", "places", "--update"], d);
    assert_eq!(terrio::list_layers(d.join("copy.gpkg").to_str().unwrap()).unwrap(), ["sites", "places"]);
    assert!(fails(&["create", "copy.gpkg", "--like", "a.geojson", "--output-layer", "places", "--update"], d).contains("already has"));
}

#[test]
fn partition_accepts_inline_geojson_input() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    ok(&["partition", PLACES, "inline_parts", "--field", "state"], d);
    assert_eq!(layers(&d.join("inline_parts/geometries/state=TN/part_0000000001.json"))[0].len(), 2);
    assert_eq!(layers(&d.join("inline_parts/geometries/state=NY/part_0000000001.json"))[0].len(), 1);
}

/// `--nlt NONE` drops the geometry as `ogr2ogr -nlt NONE` does, in `convert` (streamed from
/// GeoParquet, and read whole) and `sql`: no WKT column in a CSV, an attribute table in a
/// GeoPackage. Without it, `sql` keeps the geometry the query does not name, as OGR SQL does.
#[test]
fn nlt_none_drops_the_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("places.geojson"), PLACES).unwrap();
    ok(&["convert", "places.geojson", "places.parquet"], d);

    ok(&["convert", "places.parquet", "convert.csv", "--where", "state = 'TN'", "--select", "state,n", "--nlt", "NONE"], d);
    assert_eq!(std::fs::read_to_string(d.join("convert.csv")).unwrap(), "state,n\nTN,1\nTN,3\n");
    ok(&["sql", "places.parquet", "sql.csv", "--nlt", "NONE", "--query", "SELECT state, n FROM places WHERE state = 'TN'"], d);
    assert_eq!(std::fs::read_to_string(d.join("sql.csv")).unwrap(), "state,n\nTN,1\nTN,3\n");
    // A standalone --where cannot test the geometry, with or without --nlt NONE (the WHERE of a
    // SQL query can): skipping its column changes no filter's result.
    for nlt in [&[][..], &["--nlt", "NONE"][..]] {
        let args = [&["convert", "places.parquet", "present.csv", "--where", "geometry IS NOT NULL"][..], nlt].concat();
        assert!(fails(&args, d).contains("no field named 'geometry'"));
    }
    // A GeoParquet output of a layer without geometry reads back without one.
    ok(&["convert", "places.parquet", "table.parquet", "--nlt", "NONE"], d);
    let table = layers(&d.join("table.parquet")).remove(0);
    assert_eq!(table.features.len(), 3);
    assert!(table.features.iter().all(|f| f.geometry.is_none()));
    ok(&["sql", "places.parquet", "kept.csv", "--query", "SELECT state FROM places WHERE state = 'TN'"], d);
    assert_eq!(std::fs::read_to_string(d.join("kept.csv")).unwrap().lines().next(), Some("WKT,state"));

    ok(&["convert", "places.geojson", "table.gpkg", "--nlt", "NONE"], d);
    let table = layers(&d.join("table.gpkg")).remove(0);
    assert_eq!(table.features.len(), 3);
    assert!(table.features.iter().all(|f| f.geometry.is_none()));
    assert!(table.geom_type.is_none() && table.crs.is_none());

    assert!(fails(&["convert", "places.geojson", "bad.csv", "--nlt", "NOTHING"], d).contains("unknown geometry type"));
}

/// `terrio update` of a file reached through a link updates the link's target, leaves the link and
/// keeps the file's permissions.
#[test]
#[cfg(unix)]
fn update_keeps_links_and_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("changes.geojson"), PLACES.replace("\"n\":2", "\"n\":20")).unwrap();
    std::fs::write(d.join("data.geojson"), PLACES).unwrap();
    std::fs::set_permissions(d.join("data.geojson"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink("data.geojson", d.join("link.geojson")).unwrap();
    ok(&["update", "changes.geojson", "link.geojson", "--key", "n"], d);
    assert!(std::fs::symlink_metadata(d.join("link.geojson")).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::metadata(d.join("data.geojson")).unwrap().permissions().mode() & 0o777, 0o600);
    // n = 20 matches nothing and is appended.
    assert_eq!(layers(&d.join("data.geojson"))[0].features.len(), 4);
    assert!(std::fs::read_to_string(d.join("data.geojson")).unwrap().contains("20"));
    // The format comes from the name given, not from the target's: a link `.geojson` to a `.dat` file.
    std::fs::write(d.join("target.dat"), PLACES).unwrap();
    std::os::unix::fs::symlink("target.dat", d.join("odd.geojson")).unwrap();
    ok(&["update", "changes.geojson", "odd.geojson", "--key", "n"], d);
    assert!(std::fs::symlink_metadata(d.join("odd.geojson")).unwrap().file_type().is_symlink());
    assert_eq!(layers(&d.join("odd.geojson"))[0].features.len(), 4);
    assert!(std::fs::read_to_string(d.join("target.dat")).unwrap().contains("20"));
}
