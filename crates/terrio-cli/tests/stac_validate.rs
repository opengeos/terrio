//! `terrio stac validate`: what it accepts, and where it says a document is wrong.
#![cfg(feature = "stac-validate")]

use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str]) -> Output {
    run_as(dir, args, &[])
}

/// Runs terrio with these variables alone of those that say who called it.
fn run_as(dir: &Path, args: &[&str], caller: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_terrio"));
    command.current_dir(dir).args(args).env_remove("TERRIO_MCP_TOOL").env_remove("TERRIO_UI_TOOL");
    command.envs(caller.iter().map(|name| (name, "1"))).output().unwrap()
}

/// The report of one document, whose exit status has to agree with it.
fn report(dir: &Path, document: &Value, options: &[&str]) -> Value {
    std::fs::write(dir.join("x.json"), document.to_string()).unwrap();
    let out = run(dir, &[&["stac", "validate", "x.json", "--json"], options].concat());
    let mut reports: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!((reports.len(), out.status.success()), (1, reports[0]["valid"] == true), "{reports:?}");
    reports.remove(0)
}

/// `path: message` of each of a report's errors.
fn errors(report: &Value) -> Vec<String> {
    let line = |e: &Value| format!("{}: {}", e["path"].as_str().unwrap(), e["message"].as_str().unwrap());
    report["errors"].as_array().unwrap().iter().map(line).collect()
}

fn assert_error(report: &Value, expected: &str) {
    assert!(errors(report).iter().any(|e| e.contains(expected)), "{expected}: {:?}", errors(report));
}

/// The item that `terrio stac raster` writes of a raster, with every extension.
fn item(dir: &Path) -> Value {
    let cfg = terrio::RasterConfig { cols: 8, rows: 4, data_type: terrio::DataType::U8, ..Default::default() };
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![7.0; 32]).unwrap(), false);
    ds.raster.crs.epsg = Some(32611);
    ds.set_geo_transform([500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0]);
    ds.band_metadata =
        vec![terrio::BandMetadata { scale: Some(0.5), offset: Some(1.0), color_interp: Some("Red".into()), ..Default::default() }];
    terrio::write_raster_dataset(&ds, dir.join("a.tif").to_str().unwrap(), &Default::default()).unwrap();
    let args = ["stac", "raster", "a.tif", "-d", "2024-06-01", "--with-proj", "--with-raster", "--with-eo"];
    let out = run(dir, &args);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

fn edited(item: &Value, edit: impl FnOnce(&mut Value)) -> Value {
    let mut item = item.clone();
    edit(&mut item);
    item
}

#[test]
fn items_that_terrio_writes_are_valid() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let item = item(d);
    let r = report(d, &item, &[]);
    assert_eq!((&r["valid"], &r["type"], &r["count"], errors(&r)), (&json!(true), &json!("Item"), &json!(1), vec![]));
    assert_eq!(r["schemas"].as_array().unwrap().len(), 4, "{r}");
    let unplaced = edited(&item, |v| {
        v["geometry"] = Value::Null;
        v.as_object_mut().unwrap().remove("bbox");
    });
    assert_eq!(errors(&report(d, &unplaced, &[])), Vec::<String>::new());

    use terrio::pointcloud::{Dimension, Values, from_dimensions, write_points};
    let axis = |from: f64| Values::F64((0..10).map(|i| from + f64::from(i)).collect());
    let dims = vec![Dimension::new("x", axis(500_000.0)), Dimension::new("y", axis(4_000_000.0)), Dimension::new("z", axis(100.0))];
    let cloud = from_dimensions(dims, terrio::crs::SpatialRef::from_epsg(32617).unwrap());
    write_points(&cloud, d.join("p.laz").to_str().unwrap(), &Default::default()).unwrap();
    let interval = ["-d", "2024-02-01", "--start-datetime", "2024-01-01", "--end-datetime", "2024-03-01"];
    let out = run(d, &[&["stac", "pointcloud", "p.laz", "--with-pointcloud", "--with-proj"], &interval[..]].concat());
    let points: Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = report(d, &points, &[]);
    assert_eq!((errors(&r), r["schemas"].as_array().unwrap().len()), (vec![], 3));
}

#[test]
fn errors_say_where_and_what() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let item = item(d);
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit); 12] = [
        ("properties: \"datetime\" is required", |v| {
            v["properties"].as_object_mut().unwrap().remove("datetime");
        }),
        ("properties.datetime: ", |v| v["properties"]["datetime"] = json!("June 2024")),
        ("properties: \"start_datetime\" is required", |v| v["properties"]["datetime"] = Value::Null),
        (": \"id\" is required", |v| {
            v.as_object_mut().unwrap().remove("id");
        }),
        ("bbox: ", |v| v["bbox"] = json!([1, 2])),
        ("geometry.coordinates[0]: ", |v| v["geometry"]["coordinates"] = json!([[[0, 0], [1, 1]]])),
        ("links[0]: \"rel\" is required", |v| v["links"] = json!([{ "href": "a.json" }])),
        ("links[0].href: \"a.json\" is not an absolute URL", |v| v["links"] = json!([{ "rel": "self", "href": "a.json" }])),
        ("assets.data: \"href\" is required", |v| {
            v["assets"]["data"].as_object_mut().unwrap().remove("href");
        }),
        // STAC 1.0's name, which projection 2.0 no longer has.
        ("'proj:epsg'", |v| v["properties"]["proj:epsg"] = json!(32611)),
        ("proj:shape", |v| v["properties"]["proj:shape"] = json!([1])),
        ("stac_version: is required", |v| {
            v.as_object_mut().unwrap().remove("stac_version");
        }),
    ];
    for (expected, edit) in cases {
        let r = report(d, &edited(&item, edit), &[]);
        assert_eq!(r["valid"], false, "{expected}");
        assert_error(&r, expected);
        // A message names what is wrong, and does not quote the document.
        assert!(errors(&r).iter().all(|e| e.len() < 400), "{:?}", errors(&r));
    }
    let r = report(d, &edited(&item, |v| v["stac_extensions"] = json!(["file:///etc/passwd"])), &[]);
    assert_error(&r, "stac_extensions[0]: its schema could not be used: 'file:///etc/passwd' is not an HTTP(S) URL");
    // Nor is a schema outside terrio's own read unless asked for: port 9 would refuse the connection.
    let other = edited(&item, |v| v["stac_extensions"] = json!(["http://127.0.0.1:9/x/v1.0.0/schema.json"]));
    let r = report(d, &other, &[]);
    assert_eq!((&r["valid"], &r["errors"][0]["schema"]), (&json!(false), &json!("http://127.0.0.1:9/x/v1.0.0/schema.json")));
    assert_error(&r, "stac_extensions[0]: its schema could not be used: it is not part of terrio, so it was not checked");
    assert_error(&r, "--download-schemas");
    let r = report(d, &other, &["--download-schemas"]);
    assert!(r["valid"] == false && !errors(&r)[0].contains("not part of terrio"), "{r}");
    // What the URLs of a document could hold is not shown.
    let r = report(
        d,
        &edited(&item, |v| {
            v["stac_extensions"] = json!(["s3://bucket/a.json?sig=SECRET"]);
            v["properties"]["datetime"] = json!("https://example.com/?sig=SECRET");
        }),
        &[],
    );
    assert_error(&r, "'s3://bucket/a.json");
    assert_error(&r, "properties.datetime: ");
    assert!(!r.to_string().contains("SECRET"), "{r}");
}

#[test]
fn collections_catalogs_and_lists() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let good = item(d);
    let extent = json!({ "spatial": { "bbox": [[-88, 36, -87, 37]] }, "temporal": { "interval": [["2024-01-01T00:00:00Z", null]] } });
    for version in ["1.0.0", "1.1.0"] {
        let catalog = json!({ "type": "Catalog", "stac_version": version, "id": "c", "description": "d", "links": [] });
        assert_eq!(errors(&report(d, &catalog, &[])), Vec::<String>::new());
        let mut collection = catalog.clone();
        for (key, value) in [("type", json!("Collection")), ("license", json!("CC0-1.0")), ("extent", extent.clone())] {
            collection[key] = value;
        }
        assert_eq!(report(d, &collection, &[])["type"], "Collection");
        assert_eq!(report(d, &json!({ "collections": [collection], "links": [] }), &[])["valid"], true);
        collection.as_object_mut().unwrap().remove("extent");
        assert_error(&report(d, &collection, &[]), "\"extent\" is required");
    }
    let bad = edited(&good, |v| {
        v["id"] = json!("second");
        v["properties"]["datetime"] = json!(5);
    });
    let r = report(d, &json!({ "type": "FeatureCollection", "features": [good, bad] }), &[]);
    assert_eq!((&r["type"], &r["count"]), (&json!("ItemCollection"), &json!(2)));
    assert_error(&r, "features[1].properties.datetime: ");
    assert!(r["errors"].as_array().unwrap().iter().all(|e| e["id"] == "second"), "{r}");
    // A list is of one type.
    let catalog = json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": [] });
    assert_error(&report(d, &json!({ "type": "FeatureCollection", "features": [catalog] }), &[]), "features[0].type: is not \"Feature\"");
    assert_error(&report(d, &json!({ "collections": [good] }), &[]), "collections[0].type: is not \"Collection\"");
    // It has links of its own.
    let empty = json!({ "type": "FeatureCollection", "features": [], "links": [{ "rel": "root", "href": "gone.json" }] });
    assert_error(&report(d, &empty, &["--check-links"]), "links[0].href: 'gone.json' does not exist");
    let r = report(d, &json!({ "type": "FeatureCollection", "features": [] }), &[]);
    assert_eq!((&r["valid"], &r["warnings"][0]["message"]), (&json!(true), &json!("the list is empty")));
}

#[test]
fn links_are_checked_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let item = edited(&item(d), |v| {
        v["assets"]["gone"] = json!({ "href": "./gone.tif" });
        v["links"] = json!([
            { "rel": "derived_from", "href": "x.json" },
            { "rel": "search", "href": "nowhere", "method": "POST" },
            { "rel": "about", "href": "mailto:someone" },
        ]);
    });
    assert_eq!(report(d, &item, &[])["links_checked"], Value::Null);
    let r = report(d, &item, &["--check-links"]);
    assert_eq!((r["links_checked"].as_u64(), errors(&r).len(), r["warnings"].as_array().unwrap().len()), (Some(2), 1, 1), "{r}");
    assert_error(&r, "assets.gone.href: ");
    assert_error(&r, "does not exist");
    assert_eq!(r["warnings"][0]["path"], "links[2].href");
    // Nor from a folder, where it could be taken for a relative link.
    std::fs::create_dir(d.join("items")).unwrap();
    let mailed = edited(&item, |v| {
        v["assets"] = json!({});
        v["stac_extensions"] = json!([]);
        v["links"] = json!([{ "rel": "about", "href": "mailto:someone" }]);
    });
    std::fs::write(d.join("items/x.json"), mailed.to_string()).unwrap();
    let out = run(d, &["stac", "validate", "items/x.json", "--check-links", "--json"]);
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((errors(&r[0]), &r[0]["warnings"][0]["path"]), (vec![], &json!("links[0].href")));
}

#[test]
fn several_inputs_and_wildcards() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let good = item(d);
    std::fs::create_dir(d.join("items")).unwrap();
    std::fs::write(d.join("items/a.json"), good.to_string()).unwrap();
    std::fs::write(d.join("items/b.json"), edited(&good, |v| v["id"] = json!(1)).to_string()).unwrap();
    std::fs::write(d.join("items/c.txt"), "{").unwrap();
    let out = run(d, &["stac", "validate", "items/*.json", "missing.json", "items/c.txt"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1));
    for expected in
        ["a.json is valid STAC (Item)", "b.json is NOT valid STAC", " - id: ", "missing.json could not", "c.txt could not", "1 of 4 valid"]
    {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    let out = run(d, &["stac", "validate", "items/*.geojson"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("*.geojson"));
    std::fs::write(d.join("plain.json"), "{\"type\": \"Topology\"}").unwrap();
    let out = run(d, &["stac", "validate", "plain.json"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains("is not an item, collection or catalog"));
}

#[test]
fn written_lists_of_items_are_valid() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    item(d);
    std::fs::copy(d.join("a.tif"), d.join("b.tif")).unwrap();
    let ok = |args: &[&str]| {
        let out = run(d, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let write = |output: &str, options: &[&str]| ok(&[&["stac", "raster", "*.tif", "-o", output], options].concat());
    for output in ["x.parquet", "x.ndjson", "x.geojson"] {
        write(output, &["-d", "2024-06-01", "--with-proj", "--with-raster", "--with-eo"]);
        assert!(ok(&["stac", "validate", output, "--check-links"]).contains("ItemCollection of 2, 2 links exist"));
    }
    write("items/", &["-d", "2024-06-01"]);
    assert!(ok(&["stac", "validate", "items/*.json", "--check-links"]).contains("2 of 2 valid"));
    // A property that its schema refuses is found in the row or line that has it.
    for output in ["bad.parquet", "bad.ndjson"] {
        write(output, &["-d", "2024-06-01", "-p", "gsd=-1"]);
        let out = run(d, &["stac", "validate", output]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.code() == Some(1) && text.contains("features[1].properties.gsd"), "{text}");
    }
    write("i.parquet", &["--start-datetime", "2024-01-01", "--end-datetime", "2024-02-01"]);
    ok(&["stac", "validate", "i.parquet"]);
}

#[test]
fn mcp_calls_read_only_the_document_and_do_not_quote_it() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // A server that counts its connections.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let good = item(d);
    std::fs::write(d.join("good.json"), good.to_string()).unwrap();
    let bad = edited(&good, |v| {
        v["id"] = json!("SECRET");
        v["properties"]["datetime"] = json!("SECRET");
        v["properties"]["proj:SECRET"] = json!("SECRET");
        v["properties"]["proj:shape"] = json!(["SECRET"]);
        v["links"] = json!([{ "rel": "self", "href": "SECRET.json" }]);
        let more = ["file:///SECRET.json".to_string(), "SECRET".into(), format!("{url}/SECRET.json")];
        let builtin = "https://stac-extensions.github.io/raster/v2.0.0/schema.json#/SECRET".to_string();
        v["stac_extensions"].as_array_mut().unwrap().extend(more.into_iter().chain([builtin]).map(Value::from));
    });
    std::fs::write(d.join("bad.json"), bad.to_string()).unwrap();
    std::fs::write(d.join("list.txt"), "SECRET.json\n").unwrap();
    std::fs::write(d.join("other.json"), "{\"type\": \"SECRET\"}").unwrap();
    std::fs::write(d.join("text.json"), "SECRET").unwrap();

    let mcp = &["TERRIO_MCP_TOOL"][..];
    let shown = |out: &Output| String::from_utf8_lossy(&[&out.stdout[..], &out.stderr].concat()).into_owned();
    let out = run_as(d, &["stac", "validate", "good.json"], mcp);
    assert!(out.status.success() && shown(&out).contains("good.json is valid STAC (Item)"), "{out:?}");
    for option in ["--check-links", "--download-schemas"] {
        let out = run_as(d, &["stac", "validate", "good.json", option], mcp);
        assert!(!out.status.success() && shown(&out).contains(&format!("{option} is not accepted in MCP tool calls")), "{out:?}");
    }
    let out = run_as(d, &["stac", "validate", "@list.txt"], mcp);
    assert!(!out.status.success() && shown(&out).contains("not read in MCP tool calls") && !shown(&out).contains("SECRET"), "{out:?}");
    for form in [&[][..], &["--json"]] {
        let out = run_as(d, &[&["stac", "validate", "bad.json", "other.json", "text.json"], form].concat(), mcp);
        let text = shown(&out);
        assert!(text.contains("exited with status 1") && !text.contains("SECRET"), "{text}");
        // What is wrong, and where, is still said.
        for expected in ["properties.datetime", "proj:shape", "links[0].href", "is not an absolute URL", "was not checked"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
    }
    assert!(server.accept().is_err(), "a schema was requested");

    // Neither the command line nor the browser UI is restricted.
    for caller in [&[][..], &["TERRIO_MCP_TOOL", "TERRIO_UI_TOOL"]] {
        let out = run_as(d, &["stac", "validate", "bad.json"], caller);
        assert!(shown(&out).contains("\"SECRET\"") && shown(&out).contains("'proj:SECRET'"), "{out:?}");
        let out = run_as(d, &["stac", "validate", "good.json", "--check-links", "--download-schemas"], caller);
        assert!(out.status.success() && shown(&out).contains("1 links exist"), "{out:?}");
        std::fs::write(d.join("good.txt"), "good.json\n").unwrap();
        assert!(run_as(d, &["stac", "validate", "@good.txt"], caller).status.success());
    }
}
