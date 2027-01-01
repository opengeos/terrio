//! `terrio stac raster` and `terrio stac pointcloud`: the items they write, and what terrio reads back from them.

use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};
use terrio::formats::RasterDriver;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(dir).args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The item that a command prints.
fn printed(dir: &Path, command: &str, args: &[&str]) -> Value {
    serde_json::from_str(&ok(dir, &[&["stac", command], args].concat())).unwrap()
}

fn refused(dir: &Path, command: &str, args: &[&str], message: &str) {
    let out = run(dir, &[&["stac", command], args].concat());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success() && err.contains(message), "{args:?}: {err}");
}

fn item(dir: &Path, args: &[&str]) -> Value {
    printed(dir, "raster", args)
}

fn fails(dir: &Path, args: &[&str], message: &str) {
    refused(dir, "raster", args, message);
}

fn points_item(dir: &Path, args: &[&str]) -> Value {
    printed(dir, "pointcloud", args)
}

/// A `cols` x `rows` Byte raster of 0, 1, 2... in `epsg`, with nodata 0.
fn write(
    dir: &Path,
    name: &str,
    epsg: Option<u32>,
    (cols, rows): (usize, usize),
    gt: [f64; 6],
    edit: impl FnOnce(&mut terrio::RasterDataset),
) {
    let cfg = terrio::RasterConfig { cols, rows, data_type: terrio::DataType::U8, ..Default::default() };
    let values = (0..cols * rows).map(|i| (i % 256) as f64).collect();
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    ds.raster.crs.epsg = epsg;
    ds.set_geo_transform(gt);
    ds.band_nodata = vec![Some(0.0)];
    edit(&mut ds);
    let options = terrio::RasterWriteOptions::default();
    terrio::write_raster_dataset(&ds, dir.join(name).to_str().unwrap(), &options).unwrap();
}

const UTM: [f64; 6] = [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0];
const WHEN: [&str; 2] = ["--datetime", "2024-06-01"];

fn exterior_is_closed_and_counterclockwise(polygon: &Value) {
    let ring: Vec<[f64; 2]> = serde_json::from_value(polygon[0].clone()).unwrap();
    assert_eq!(ring.first(), ring.last());
    let area: f64 = ring.windows(2).map(|s| s[0][0] * s[1][1] - s[1][0] * s[0][1]).sum();
    assert!(area > 0.0, "{ring:?}");
}

#[test]
fn describes_the_grid_and_bands() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.b.tif", Some(32611), (16, 8), UTM, |_| {});
    let v = item(d, &["a.b.tif", "--datetime", "2024-06-01T12:00:00+02:00", "--with-proj"]);
    assert_eq!((&v["type"], &v["stac_version"], &v["id"]), (&json!("Feature"), &json!("1.1.0"), &json!("a.b")));
    let p = &v["properties"];
    assert_eq!(p["datetime"], "2024-06-01T10:00:00Z");
    assert_eq!(p["proj:code"], "EPSG:32611");
    assert_eq!(p["proj:shape"], json!([8, 16]));
    assert_eq!(p["proj:transform"], json!([10.0, 0.0, 500000.0, 0.0, -10.0, 4000000.0]));
    assert_eq!(p["proj:bbox"], json!([500000.0, 3999920.0, 500160.0, 4000000.0]));
    let asset = &v["assets"]["data"];
    assert_eq!(asset["href"], "a.b.tif");
    assert_eq!(asset["roles"], json!(["data"]));
    assert!(asset["type"].as_str().unwrap().starts_with("image/tiff; application=geotiff"));
    let band = &asset["bands"][0];
    assert_eq!((&band["name"], &band["data_type"], &band["nodata"]), (&json!("b1"), &json!("uint8"), &json!(0.0)));
    // 0 to 127, of which 0 is nodata.
    let s = &band["statistics"];
    assert_eq!((&s["minimum"], &s["maximum"], &s["mean"]), (&json!(1.0), &json!(127.0), &json!(64.0)));
    assert_eq!(s["valid_percent"], json!(127.0 / 128.0 * 100.0));
    exterior_is_closed_and_counterclockwise(&v["geometry"]["coordinates"]);
    // EPSG:32611's central meridian is 117 W, which x = 500000 is on.
    let bbox: [f64; 4] = serde_json::from_value(v["bbox"].clone()).unwrap();
    assert!((bbox[0] + 117.0).abs() < 1e-9 && (36.14..36.15).contains(&bbox[3]), "{bbox:?}");
    // The statistics can be left out.
    assert!(item(d, &["a.b.tif", WHEN[0], WHEN[1], "--stats", "none"])["assets"]["data"]["bands"][0].get("statistics").is_none());
}

#[test]
fn declares_only_the_extensions_it_uses() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "plain.tif", Some(32611), (4, 4), UTM, |_| {});
    write(d, "scaled.tif", Some(32611), (4, 4), UTM, |ds| {
        ds.band_metadata = vec![terrio::BandMetadata {
            scale: Some(0.5),
            offset: Some(-3.0),
            unit: Some("m".into()),
            color_interp: Some("Red".into()),
            ..Default::default()
        }];
    });
    let extensions = |v: &Value| v["stac_extensions"].to_string();
    let v = item(d, &["scaled.tif", WHEN[0], WHEN[1], "-e", "https://example.com/x.json", "--with-proj", "--with-raster", "--with-eo"]);
    let band = &v["assets"]["data"]["bands"][0];
    assert_eq!((&band["raster:scale"], &band["raster:offset"], &band["unit"]), (&json!(0.5), &json!(-3.0), &json!("m")));
    assert_eq!(band["eo:common_name"], "red");
    for name in ["/projection/", "/raster/", "/eo/", "example.com/x.json"] {
        assert!(extensions(&v).contains(name), "{name}: {}", extensions(&v));
    }
    let v = item(d, &["plain.tif", WHEN[0], WHEN[1], "--with-proj", "--with-raster", "--with-eo"]);
    assert!(extensions(&v).contains("/projection/") && !extensions(&v).contains("/eo/"), "{}", extensions(&v));
    // Each is added on its own, and none by default.
    for (flag, prefix) in [("--with-proj", "proj:"), ("--with-raster", "raster:"), ("--with-eo", "eo:")] {
        let v = item(d, &["scaled.tif", WHEN[0], WHEN[1], flag]);
        assert_eq!((v["stac_extensions"].as_array().unwrap().len(), prefixes(&v)), (1, vec![prefix.to_string()]), "{flag}");
    }
    let v = item(d, &["scaled.tif", WHEN[0], WHEN[1], "-p", "proj:code=EPSG:1"]);
    assert_eq!((v["stac_extensions"].as_array().unwrap().len(), &v["properties"]["proj:code"]), (1, &json!("EPSG:1")));
    let v = item(d, &["scaled.tif", WHEN[0], WHEN[1]]);
    assert_eq!((&v["stac_extensions"], prefixes(&v)), (&json!([]), vec![]));
    let band = &v["assets"]["data"]["bands"][0];
    assert_eq!((&band["unit"], band["statistics"].is_object()), (&json!("m"), true));
}

/// The prefixes of the extension fields in an item's properties and bands.
fn prefixes(item: &Value) -> Vec<String> {
    let bands = item["assets"]["data"]["bands"].as_array().into_iter().flatten();
    let maps = std::iter::once(&item["properties"]).chain(bands).filter_map(Value::as_object);
    let found: std::collections::BTreeSet<String> =
        maps.flat_map(|m| m.keys()).filter_map(|k| k.split_once(':')).map(|(p, _)| format!("{p}:")).collect();
    found.into_iter().collect()
}

#[test]
fn times_come_from_the_option_or_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(32611), (4, 4), UTM, |_| {});
    write(d, "t.tif", Some(32611), (4, 4), UTM, |ds| ds.raster.metadata.push(("TIFFTAG_DATETIME".into(), "2020:02:29 01:02:03".into())));
    assert_eq!(item(d, &["t.tif"])["properties"]["datetime"], "2020-02-29T01:02:03Z");
    let p = item(d, &["t.tif", "--datetime", "2024-01-01/2024-02-01T00:00:00Z"])["properties"].clone();
    assert_eq!(p["datetime"], Value::Null);
    assert_eq!((&p["start_datetime"], &p["end_datetime"]), (&json!("2024-01-01T00:00:00Z"), &json!("2024-02-01T00:00:00Z")));
    // An interval in options of its own, which a datetime can stand for.
    let interval = ["--start-datetime", "2024-01-01", "--end-datetime", "2024-02-01T00:00:00Z"];
    assert_eq!(item(d, &[&["t.tif"], &interval[..]].concat())["properties"], p);
    let mut all = p.clone();
    all["datetime"] = json!("2024-01-15T00:00:00Z");
    assert_eq!(item(d, &[&["t.tif", "-d", "2024-01-15"], &interval[..]].concat())["properties"], all);
    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    assert_eq!(points_item(d, &[&["a.laz", "-d", "2024-01-15"], &interval[..]].concat())["properties"], all);
    fails(d, &[&["a.tif", "-d", "2024-01-01/2024-02-01"], &interval[..]].concat(), "give the interval once");
    fails(d, &["a.tif", "--start-datetime", "2024-01-01"], "--end-datetime");
    fails(d, &["a.tif", "--start-datetime", "2024-02-01", "--end-datetime", "2024-01-01"], "ends before it starts");
    fails(d, &["a.tif", "--start-datetime", "2024-01-01", "--end-datetime", "soon"], "'soon' is not a date-time");
    fails(d, &["a.tif"], "give a datetime");
    for bad in ["yesterday", "2023-02-29", "2024-01-01T25:00:00Z", "2024-01-01T10", "2024-02-01/2024-01-01"] {
        fails(d, &["a.tif", "--datetime", bad], bad);
    }
    fails(d, &["a.tif", WHEN[0], WHEN[1], "--property", "datetime=2024-01-01"], "not as the property");
}

#[test]
fn collections_and_properties() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(32611), (4, 4), UTM, |_| {});
    let options = ["--collection", "c1", "--collection-url", "../c.json", "-p", "gsd=10", "-p", "platform=s2a", "--id", "x"];
    let v = item(d, &[&["a.tif", WHEN[0], WHEN[1]], &options[..]].concat());
    assert_eq!((&v["id"], &v["collection"]), (&json!("x"), &json!("c1")));
    assert_eq!(v["links"], json!([{ "rel": "collection", "href": "../c.json", "type": "application/json" }]));
    assert_eq!((&v["properties"]["gsd"], &v["properties"]["platform"]), (&json!(10), &json!("s2a")));
    // A property of an extension declares it, whether or not its other fields are asked for.
    let v = item(d, &["a.tif", WHEN[0], WHEN[1], "-p", "eo:cloud_cover=12"]);
    assert_eq!(v["properties"]["eo:cloud_cover"], 12);
    assert_eq!(v["stac_extensions"], json!(["https://stac-extensions.github.io/eo/v2.0.0/schema.json"]));
}

#[test]
fn footprints_follow_geojson_at_the_antimeridian_and_poles() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let of = |name: &str, epsg, size, gt| {
        write(d, name, Some(epsg), size, gt, |_| {});
        let v = item(d, &[name, WHEN[0], WHEN[1], "--geom-precision", "6"]);
        let polygons = match v["geometry"]["type"].as_str().unwrap() {
            "Polygon" => vec![v["geometry"]["coordinates"].clone()],
            _ => v["geometry"]["coordinates"].as_array().unwrap().clone(),
        };
        polygons.iter().for_each(exterior_is_closed_and_counterclockwise);
        (polygons.len(), serde_json::from_value::<[f64; 4]>(v["bbox"].clone()).unwrap())
    };
    // UTM zone 1, whose west edge is at 180.
    let (n, bbox) = of("utm1.tif", 32601, (10, 10), [100000.0, 20000.0, 0.0, 200000.0, 0.0, -20000.0]);
    assert!(n == 2 && bbox[0] > 179.0 && bbox[2] < -177.0, "{bbox:?}");
    // The whole world, in degrees from 180 W, in degrees from Greenwich, from pixel centers, and in Web Mercator.
    assert_eq!(of("world.tif", 4326, (360, 180), [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0]), (1, [-180.0, -90.0, 180.0, 90.0]));
    assert_eq!(of("east.tif", 4326, (360, 180), [0.0, 1.0, 0.0, 90.0, 0.0, -1.0]), (2, [-180.0, -90.0, 180.0, 90.0]));
    assert_eq!(of("centers.tif", 4326, (361, 181), [-180.5, 1.0, 0.0, 90.5, 0.0, -1.0]), (1, [-180.0, -90.0, 180.0, 90.0]));
    let half = 20037508.342789244;
    let (n, bbox) = of("mercator.tif", 3857, (64, 64), [-half, half / 32.0, 0.0, half, 0.0, -half / 32.0]);
    assert_eq!((n, bbox), (1, [-180.0, -85.051129, 180.0, 85.051129]));
    // Past 180 in degrees.
    assert_eq!(of("fiji.tif", 4326, (10, 5), [175.0, 1.0, 0.0, -15.0, 0.0, -1.0]), (2, [175.0, -20.0, -175.0, -15.0]));
    // Around the south pole.
    let (_, bbox) = of("pole.tif", 3031, (10, 10), [-1e6, 2e5, 0.0, 1e6, 0.0, -2e5]);
    assert_eq!([bbox[0], bbox[1], bbox[2]], [-180.0, -90.0, 180.0]);
    assert!((-78.0..-76.0).contains(&bbox[3]), "{bbox:?}");
    // With an edge that passes a meter from the pole, on either side of it.
    let (_, bbox) = of("inside.tif", 3031, (10, 10), [-1e6, 2e5, 0.0, 1.0, 0.0, -1e5]);
    assert_eq!([bbox[0], bbox[1], bbox[2]], [-180.0, -90.0, 180.0]);
    let (n, bbox) = of("outside.tif", 3031, (10, 10), [-1e6, 2e5, 0.0, -1.0, 0.0, -1e5]);
    assert!(n == 2 && (bbox[0] - 90.0).abs() < 1e-3 && (bbox[2] + 90.0).abs() < 1e-3, "{bbox:?}");
}

#[test]
fn densified_footprints_keep_their_corners() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(32611), (100, 100), [300000.0, 1000.0, 0.0, 4000000.0, 0.0, -1000.0], |_| {});
    let ring = |n: &str| -> Vec<[f64; 2]> {
        serde_json::from_value(item(d, &["a.tif", WHEN[0], WHEN[1], "--densify-geom", n])["geometry"]["coordinates"][0].clone()).unwrap()
    };
    let (plain, dense) = (ring("0"), ring("4"));
    assert_eq!((plain.len(), dense.len()), (5, 21));
    assert_eq!(dense.iter().step_by(5).copied().collect::<Vec<_>>(), plain);
}

#[test]
fn rounded_footprints_stay_counterclockwise() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(4326), (1, 1), [5.99, 0.55, -1.16, 4.12, 0.47, -1.94], |_| {});
    let v = item(d, &["a.tif", WHEN[0], WHEN[1], "--geom-precision", "0"]);
    exterior_is_closed_and_counterclockwise(&v["geometry"]["coordinates"]);
}

#[test]
fn unreferenced_rasters_have_no_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", None, (4, 4), UTM, |_| {});
    let v = item(d, &["a.tif", WHEN[0], WHEN[1]]);
    assert_eq!((&v["geometry"], v.get("bbox"), &v["properties"]["proj:code"]), (&Value::Null, None, &Value::Null));
}

#[test]
fn an_assigned_crs_replaces_that_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "right.tif", Some(32617), (4, 4), UTM, |_| {});
    write(d, "none.tif", None, (4, 4), UTM, |_| {});
    write(d, "wrong.tif", Some(32633), (4, 4), UTM, |_| {});
    let right = item(d, &["right.tif", WHEN[0], WHEN[1], "--with-proj"]);
    for name in ["none.tif", "wrong.tif"] {
        let v = item(d, &[name, WHEN[0], WHEN[1], "--with-proj", "--a-srs", "EPSG:32617"]);
        for key in ["geometry", "bbox", "properties"] {
            assert_eq!(v[key], right[key], "{name}");
        }
    }
    let v = item(d, &["none.tif", WHEN[0], WHEN[1], "--with-proj", "--a-srs", "EPSG:3089+6360"]);
    assert_eq!(v["properties"]["proj:projjson"]["type"], "CompoundCRS");
    refused(d, "raster", &["none.tif", "--a-srs", "nonsense"], "nonsense");

    write_points(d, "right.las", utm17(), NEW_YEAR_2017, 1.0);
    write_points(d, "wrong.las", terrio::crs::SpatialRef::compound(26917, 5703).unwrap(), NEW_YEAR_2017, 1.0);
    let right = points_item(d, &["right.las", "--with-proj"]);
    let v = points_item(d, &["wrong.las", "--with-proj", "--a-srs", "EPSG:32617"]);
    for key in ["geometry", "bbox", "properties"] {
        assert_eq!(v[key], right[key]);
    }
}

#[test]
fn written_items_link_and_open_their_raster() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir_all(d.join("data")).unwrap();
    std::fs::create_dir_all(d.join("items")).unwrap();
    write(d, "data/a.tif", Some(32611), (16, 8), UTM, |_| {});
    let args = ["stac", "raster", "data/a.tif", WHEN[0], WHEN[1], "--with-proj", "-o", "items/a.json"];
    ok(d, &args);
    let v: Value = serde_json::from_slice(&std::fs::read(d.join("items/a.json")).unwrap()).unwrap();
    assert_eq!(v["assets"]["data"]["href"], "./../data/a.tif");
    let info: Value = serde_json::from_str(&ok(d, &["info", "--json", "STAC:\"items/a.json\":data"])).unwrap();
    assert_eq!((&info["size"], &info["crs"]["epsg"]), (&json!([16, 8]), &json!(32611)));
    // An item collection of such items is a mosaic, placed by their projection fields.
    std::fs::write(d.join("items/all.json"), json!({ "type": "FeatureCollection", "features": [v] }).to_string()).unwrap();
    let info: Value = serde_json::from_str(&ok(d, &["info", "--json", "STACIT:\"items/all.json\":asset=data"])).unwrap();
    assert_eq!((&info["size"], &info["extent"]), (&json!([16, 8]), &json!([500000.0, 3999920.0, 500160.0, 4000000.0])));

    let again = run(d, &args);
    assert!(!again.status.success() && String::from_utf8_lossy(&again.stderr).contains("--overwrite"));
    ok(d, &[&args[..], &["--overwrite"]].concat());
    fails(d, &["data/a.tif", WHEN[0], WHEN[1], "-o", "data/a.tif", "--overwrite"], "overwrite the input");
    // Nor under the name of a part of it.
    let before = std::fs::read(d.join("data/a.tif")).unwrap();
    let part = "/vsisubfile/0,data/a.tif";
    fails(d, &[part, WHEN[0], WHEN[1], "-o", "data/a.tif", "--overwrite"], "overwrite the input");
    assert_eq!(std::fs::read(d.join("data/a.tif")).unwrap(), before);
    #[cfg(unix)]
    {
        let v: Value = serde_json::from_str(&ok(d, &["stac", "raster", "data/a.tif", WHEN[0], WHEN[1], "-o", "/dev/stdout"])).unwrap();
        assert_eq!(v, item(d, &["data/a.tif", WHEN[0], WHEN[1]]));
    }
}

#[test]
fn cogs_have_their_media_type() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(32611), (600, 600), UTM, |_| {});
    let ds = terrio::LazyRaster::open(d.join("a.tif").to_str().unwrap()).unwrap().read().unwrap();
    let options = terrio::RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() };
    terrio::write_raster_dataset(&ds, d.join("cog.tif").to_str().unwrap(), &options).unwrap();
    let media = |name: &str| item(d, &[name, WHEN[0], WHEN[1]])["assets"]["data"]["type"].clone();
    assert_eq!(media("cog.tif"), "image/tiff; application=geotiff; profile=cloud-optimized");
    assert_eq!(media("a.tif"), "image/tiff; application=geotiff");
    // Small enough to be valid without tiles, which does not make it a COG.
    write(d, "small.tif", Some(32611), (16, 8), UTM, |_| {});
    assert_eq!(media("small.tif"), "image/tiff; application=geotiff");
    let small = terrio::LazyRaster::open(d.join("small.tif").to_str().unwrap()).unwrap().read().unwrap();
    terrio::write_raster_dataset(&small, d.join("small-cog.tif").to_str().unwrap(), &options).unwrap();
    assert_eq!(media("small-cog.tif"), "image/tiff; application=geotiff; profile=cloud-optimized");
    // One tile as large as the image is a tile, not a strip.
    std::fs::write(d.join("tile.tif"), one_tile_tiff()).unwrap();
    assert_eq!(media("tile.tif"), "image/tiff; application=geotiff; profile=cloud-optimized");
}

/// A 16 x 16 Byte TIFF of one tile, after its IFD as in a COG.
fn one_tile_tiff() -> Vec<u8> {
    const LONG: u16 = 4;
    let data = 8 + 2 + 10 * 12 + 4;
    let tags: [(u16, u32); 10] =
        [(256, 16), (257, 16), (258, 8), (259, 1), (262, 1), (277, 1), (322, 16), (323, 16), (324, data), (325, 256)];
    let mut out = b"II*\0\x08\0\0\0\x0a\0".to_vec();
    for (tag, value) in tags {
        out.extend([tag.to_le_bytes(), LONG.to_le_bytes()].concat());
        out.extend([1u32.to_le_bytes(), value.to_le_bytes()].concat());
    }
    out.extend([0; 4]);
    out.extend([7; 256]);
    out
}

/// Ten points from (500000, 4000000, 100), a meter and `step` seconds apart from GPS time `start`.
fn write_points(dir: &Path, name: &str, crs: terrio::crs::SpatialRef, start: f64, step: f64) {
    use terrio::pointcloud::{Dimension, Values, from_dimensions, write_points};
    let along = |from: f64, step: f64| Values::F64((0..10).map(|i| from + step * f64::from(i)).collect());
    let dims = vec![
        Dimension::new("x", along(500_000.0, 1.0)),
        Dimension::new("y", along(4_000_000.0, 1.0)),
        Dimension::new("z", along(100.0, 1.0)),
        Dimension::new("classification", Values::U8(vec![2; 10])),
        Dimension::new("gps_time", along(start, step)),
    ];
    let mut cloud = from_dimensions(dims, crs);
    cloud.header.global_encoding |= 1;
    cloud.header.creation_year = 2020;
    cloud.header.creation_day = 60;
    write_points(&cloud, dir.join(name).to_str().unwrap(), &Default::default()).unwrap();
}

fn utm17() -> terrio::crs::SpatialRef {
    terrio::crs::SpatialRef::from_epsg(32617).unwrap()
}

/// 2017-01-01T00:00:00Z in adjusted standard GPS time: week 1930, 18 leap seconds on.
const NEW_YEAR_2017: f64 = 1930.0 * 604_800.0 - 1e9 + 18.0;

#[test]
fn sampled_statistics_read_an_overview_or_some_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // 3000 x 3000 pixels of 1 with one of 9, which the samples miss.
    let spike = |ds: &mut terrio::RasterDataset| {
        let mut values = vec![1.0; 9_000_000];
        values[1501 * 3000 + 1501] = 9.0;
        let cfg = terrio::RasterConfig { cols: 3000, rows: 3000, data_type: terrio::DataType::U8, ..Default::default() };
        ds.raster = terrio::Raster::from_data(cfg, values).unwrap();
        ds.raster.crs.epsg = Some(32611);
        ds.set_geo_transform(UTM);
    };
    write(d, "plain.tif", Some(32611), (4, 4), UTM, spike);
    ok(d, &["convert", "plain.tif", "cog.tif", "-f", "COG", "--co", "OVERVIEW_RESAMPLING=NEAREST"]);
    let statistics =
        |name: &str, stats: &str| item(d, &[name, WHEN[0], WHEN[1], "--stats", stats])["assets"]["data"]["bands"][0]["statistics"].clone();
    for name in ["plain.tif", "cog.tif"] {
        assert_eq!(statistics(name, "exact")["maximum"], 9.0, "{name}");
        let s = statistics(name, "sample");
        assert_eq!((&s["minimum"], &s["mean"], &s["valid_percent"]), (&json!(1.0), &json!(1.0), &json!(100.0)), "{name}");
        assert_eq!(statistics(name, "none"), Value::Null);
    }
    // A small raster is read whole.
    write(d, "small.tif", Some(32611), (16, 8), UTM, |_| {});
    assert_eq!(statistics("small.tif", "sample"), statistics("small.tif", "exact"));
    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    refused(d, "pointcloud", &["a.laz", "--stats", "sample"], "possible values: exact, none");
}

#[test]
fn describes_point_clouds() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    let v = points_item(d, &["a.laz", "--with-pointcloud", "--with-proj"]);
    let p = &v["properties"];
    assert_eq!((&v["id"], &p["pc:count"], &p["pc:type"]), (&json!("a"), &json!(10), &json!("lidar")));
    assert_eq!(p["proj:code"], "EPSG:32617");
    assert_eq!(p["proj:bbox"], json!([500000.0, 4000000.0, 100.0, 500009.0, 4000009.0, 109.0]));
    assert_eq!((&p["start_datetime"], &p["end_datetime"]), (&json!("2017-01-01T00:00:00Z"), &json!("2017-01-01T00:00:09Z")));
    let schemas = p["pc:schemas"].as_array().unwrap();
    assert_eq!(schemas[0], json!({ "name": "X", "type": "floating", "size": 8 }));
    let statistics = p["pc:statistics"].as_array().unwrap();
    let z = &statistics[2];
    assert_eq!((&z["name"], &z["position"], &z["count"]), (&json!("Z"), &json!(2), &json!(10)));
    assert_eq!((&z["minimum"], &z["maximum"], &z["average"]), (&json!(100.0), &json!(109.0), &json!(104.5)));
    // The sample variance of ten consecutive integers, as PDAL has it.
    let variance = z["variance"].as_f64().unwrap();
    assert!((variance - 82.5 / 9.0).abs() < 1e-9 && (z["stddev"].as_f64().unwrap() - variance.sqrt()).abs() < 1e-12, "{z}");
    assert_eq!(statistics.len(), schemas.len());
    for s in statistics {
        assert_eq!(schemas[s["position"].as_u64().unwrap() as usize]["name"], s["name"]);
    }
    assert!(statistics.iter().any(|s| s["name"] == "GpsTime") && statistics.iter().any(|s| s["name"] == "Classification"));
    let asset = &v["assets"]["data"];
    assert_eq!((&asset["href"], &asset["type"]), (&json!("a.laz"), &json!("application/vnd.laszip")));
    assert!(asset.get("bands").is_none());
    exterior_is_closed_and_counterclockwise(&v["geometry"]["coordinates"]);
    let bbox: [f64; 4] = serde_json::from_value(v["bbox"].clone()).unwrap();
    assert!((bbox[0] + 81.0).abs() < 1e-9 && (36.14..36.15).contains(&bbox[1]), "{bbox:?}");
    let extensions = v["stac_extensions"].to_string();
    assert!(extensions.contains("/pointcloud/v2.0.0/") && !extensions.contains("/raster/"), "{extensions}");
    // Without statistics, the points are not read for their times: the header's date is.
    let p = points_item(d, &["a.laz", "--with-pointcloud", "--stats", "none", "-p", "pc:type=eopc"])["properties"].clone();
    assert_eq!((&p["datetime"], &p["pc:type"]), (&json!("2020-02-29T00:00:00Z"), &json!("eopc")));
    assert!(p["pc:count"] == 10 && p.get("pc:statistics").is_none());
    // Extensions are added on request.
    let v = points_item(d, &["a.laz"]);
    assert_eq!((&v["stac_extensions"], &v["properties"]), (&json!([]), &json!({ "datetime": "2020-02-29T00:00:00Z" })));
    let v = points_item(d, &["a.laz", "--with-proj"]);
    assert_eq!((v["stac_extensions"].as_array().unwrap().len(), prefixes(&v)), (1, vec!["proj:".to_string()]));
    points_item(d, &["a.laz", "--stats", "none"]);
    refused(d, "pointcloud", &["a.laz", "--stats", "exact"], "--with-pointcloud");
    refused(d, "pointcloud", &["a.laz", "--with-classification", "--stats", "none"], "counted from every point");
    let classified = points_item(d, &["a.laz", WHEN[0], WHEN[1], "--with-classification"]);
    let classes = classified["properties"]["classification:classes"].as_array().unwrap();
    let total: u64 = classes.iter().map(|c| c["count"].as_u64().unwrap()).sum();
    let share: f64 = classes.iter().map(|c| c["percentage"].as_f64().unwrap()).sum();
    assert!(total > 0 && (share - 100.0).abs() < 1e-9, "{classes:?}");
    assert_eq!(classified["stac_extensions"], json!(["https://stac-extensions.github.io/classification/v2.0.0/schema.json"]));
    let exact = points_item(d, &["a.laz", WHEN[0], WHEN[1], "--with-classification", "--stats", "exact"]);
    assert_eq!(exact, classified);
    refused(d, "pointcloud", &["a.laz", "--with-eo"], "unexpected argument");
}

#[test]
fn point_dimensions_are_those_of_the_format_in_its_units() {
    use terrio::pointcloud::{Dimension, Values, from_dimensions, write_points};
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let xyz = || ["x", "y", "z"].map(|n| Dimension::new(n, Values::F64(vec![1.0, 2.0]))).to_vec();
    let statistics = |name: &str| {
        let v = points_item(d, &[name, WHEN[0], WHEN[1], "--with-pointcloud"]);
        v["properties"]["pc:statistics"].as_array().unwrap().clone()
    };
    // The overlap flag is of LAS files.
    write_points(&from_dimensions(xyz(), utm17()), d.join("a.ply").to_str().unwrap(), &Default::default()).unwrap();
    assert!(statistics("a.ply").iter().all(|s| s["name"] != "Overlap"));
    // LAS 1.4 stores angles in steps of 0.006 degrees.
    let mut dims = xyz();
    dims.push(Dimension::new("scan_angle", Values::I16(vec![1000, 2000])));
    write_points(&from_dimensions(dims, utm17()), d.join("a.las").to_str().unwrap(), &Default::default()).unwrap();
    let all = statistics("a.las");
    assert!(all.iter().any(|s| s["name"] == "Overlap"));
    let angle = all.iter().find(|s| s["name"] == "ScanAngleRank").unwrap();
    for (key, degrees) in [("minimum", 6.0), ("maximum", 12.0), ("average", 9.0), ("variance", 18.0), ("stddev", 18f64.sqrt())] {
        assert!((angle[key].as_f64().unwrap() - degrees).abs() < 1e-9, "{key}: {angle}");
    }
}

#[test]
fn copc_headers_give_the_times_of_the_points() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write_points(d, "a.copc.laz", utm17(), NEW_YEAR_2017, 1.0);
    let v = points_item(d, &["a.copc.laz", "--stats", "none"]);
    assert_eq!(v["properties"]["start_datetime"], "2017-01-01T00:00:00Z");
    assert_eq!(v["assets"]["data"]["type"], "application/vnd.laszip+copc");
    assert_eq!(points_item(d, &["a.copc.laz", WHEN[0], WHEN[1]])["properties"]["datetime"], "2024-06-01T00:00:00Z");
    // Seconds of a GPS week are not dates, whatever the header says.
    write_points(d, "week.copc.laz", utm17(), 1000.0, 1.0);
    assert_eq!(points_item(d, &["week.copc.laz", "--with-pointcloud"])["properties"]["datetime"], "2020-02-29T00:00:00Z");
}

#[test]
fn point_cloud_items_keep_vertical_crss_and_link_ept_datasets() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write_points(d, "h.las", terrio::crs::SpatialRef::compound(26917, 5703).unwrap(), NEW_YEAR_2017, 1.0);
    let v = points_item(d, &["h.las", "--with-proj"]);
    let p = &v["properties"];
    assert!(p["proj:code"].is_string() || p["proj:projjson"]["type"] == "CompoundCRS", "{p}");
    assert_eq!(v["geometry"]["type"], "Polygon");

    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    ok(d, &["convert", "a.laz", "ept://tiles"]);
    std::fs::create_dir(d.join("items")).unwrap();
    ok(d, &["stac", "pointcloud", "ept://tiles", WHEN[0], WHEN[1], "-o", "items/tiles.json"]);
    let v: Value = serde_json::from_slice(&std::fs::read(d.join("items/tiles.json")).unwrap()).unwrap();
    assert_eq!((&v["id"], &v["assets"]["data"]["href"]), (&json!("tiles"), &json!("./../tiles/ept.json")));

    ok(d, &["vpc", "build", "a.laz", "-o", "a.vpc"]);
    refused(d, "pointcloud", &["a.vpc"], "is itself a collection of STAC items");
}

#[test]
fn each_command_names_the_other_for_its_kind_of_data() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "a.tif", Some(32611), (4, 4), UTM, |_| {});
    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    refused(d, "raster", &["a.laz"], "use 'stac pointcloud'");
    refused(d, "pointcloud", &["a.tif"], "use 'stac raster'");
}

/// The tests of the feature are in `stac_validate.rs`.
#[cfg(not(feature = "stac-validate"))]
#[test]
fn validation_needs_its_feature() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.json"), "{}").unwrap();
    for args in [&["a.json"][..], &["a.json", "--json"]] {
        refused(dir.path(), "validate", args, "built without the `stac-validate` feature");
    }
}

/// Two rasters whose items differ in their CRS, nodata and bands, in `tiles`.
fn tiles(d: &Path) {
    std::fs::create_dir(d.join("tiles")).unwrap();
    write(d, "tiles/a.tif", Some(32611), (16, 8), UTM, |_| {});
    write(d, "tiles/b.tif", Some(32612), (8, 8), UTM, |ds| ds.band_nodata = vec![None]);
}

fn read(path: std::path::PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn several_items_are_written_by_the_name_of_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    let make = |output: &str| ok(d, &["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "--with-proj", "-o", output]);
    assert_eq!(make("all.geojson"), "wrote 2 items to all.geojson\n");
    let all: Value = serde_json::from_str(&read(d.join("all.geojson"))).unwrap();
    assert_eq!(all["type"], "FeatureCollection");
    let items = all["features"].as_array().unwrap();
    assert_eq!((&items[0]["id"], &items[1]["id"]), (&json!("a"), &json!("b")));
    assert_eq!(items[0]["assets"]["data"]["href"], "./tiles/a.tif");
    assert_eq!(items[1]["properties"]["proj:code"], "EPSG:32612");

    make("all.ndjson");
    let lines: Vec<Value> = read(d.join("all.ndjson")).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(&lines, items);

    make("items/");
    let one: Value = serde_json::from_str(&read(d.join("items/b.json"))).unwrap();
    assert_eq!(one["assets"]["data"]["href"], "./../tiles/b.tif");
    refused(d, "raster", &["tiles/a.tif", WHEN[0], WHEN[1], "-o", "items"], "already exists");

    let printed = printed(d, "raster", &["tiles/a.tif", "tiles/b.tif", WHEN[0], WHEN[1]]);
    assert_eq!(printed["features"].as_array().unwrap().len(), 2);
    let printed = ok(d, &["stac", "raster", "tiles/a.tif", "tiles/b.tif", WHEN[0], WHEN[1], "-f", "ndjson"]);
    assert_eq!(printed.lines().count(), 2);
    // Items of local copies link to where the files are published.
    let base = ["--asset-base-url", "https://a.com/dems"];
    ok(d, &[&["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "-o", "web/"], &base[..]].concat());
    let web: Value = serde_json::from_str(&read(d.join("web/b.json"))).unwrap();
    assert_eq!(web["assets"]["data"]["href"], "https://a.com/dems/b.tif");
    assert_eq!(item(d, &[&["tiles/a.tif"], &WHEN[..], &base[..]].concat())["assets"]["data"]["href"], "https://a.com/dems/a.tif");
    refused(d, "raster", &["tiles/a.tif", "--asset-base-url", "https://a.com", "--asset-href", "x"], "cannot be used with");
    refused(d, "raster", &["tiles/a.tif", "--asset-base-url", "https://a.com/?sig=1"], "without a query");
    // The number read at once changes neither the items nor their order.
    for jobs in ["1", "7"] {
        let args = ["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "--with-proj", "--overwrite", "-j", jobs, "-o", "jobs.ndjson"];
        ok(d, &args);
        assert_eq!(read(d.join("jobs.ndjson")), read(d.join("all.ndjson")));
    }
    refused(d, "raster", &["tiles/*.tif", "--jobs", "0"], "--jobs");
    // A pattern makes a collection of the one dataset it matches, and a name its item.
    ok(d, &["stac", "raster", "tiles/a*.tif", WHEN[0], WHEN[1], "-o", "a.json"]);
    assert_eq!(serde_json::from_str::<Value>(&read(d.join("a.json"))).unwrap()["type"], "FeatureCollection");
    ok(d, &["stac", "raster", "tiles/a.tif", WHEN[0], WHEN[1], "-o", "a.json", "--overwrite"]);
    assert_eq!(serde_json::from_str::<Value>(&read(d.join("a.json"))).unwrap()["type"], "Feature");
}

#[test]
fn a_dataset_that_fails_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    std::fs::write(d.join("list.txt"), "tiles/a.tif\nmissing.tif\ntiles/b.tif\n").unwrap();
    let out = run(d, &["stac", "raster", "@list.txt", WHEN[0], WHEN[1], "-o", "x.ndjson"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(err.contains("1 of 3 datasets have no item") && err.contains("missing.tif"), "{err}");
    assert_eq!(read(d.join("x.ndjson")).lines().count(), 2);
    // A folder keeps the earlier item of one that fails.
    std::fs::create_dir(d.join("again")).unwrap();
    std::fs::write(d.join("again/missing.json"), "old").unwrap();
    let out = run(d, &["stac", "raster", "@list.txt", WHEN[0], WHEN[1], "--overwrite", "-o", "again/"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(read(d.join("again/missing.json")) == "old" && d.join("again/b.json").exists());
    // Without a date, none has an item: nothing is written.
    let out = run(d, &["stac", "raster", "tiles/*.tif", "-o", "y.ndjson"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!d.join("y.ndjson").exists());
    // Nor are the folders created for them left.
    std::fs::create_dir(d.join("kept")).unwrap();
    for output in ["new/items/", "kept/"] {
        let out = run(d, &["stac", "raster", "tiles/*.tif", "-o", output]);
        assert_eq!(out.status.code(), Some(1), "{output}");
    }
    assert!(!d.join("new").exists() && d.join("kept").exists());
}

#[test]
fn several_point_clouds_are_described_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write_points(d, "a.laz", utm17(), NEW_YEAR_2017, 1.0);
    write_points(d, "b.las", utm17(), NEW_YEAR_2017, 1.0);
    ok(d, &["stac", "pointcloud", "a.laz", "b.las", "-o", "x.ndjson", "--with-pointcloud"]);
    let items: Vec<Value> = read(d.join("x.ndjson")).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(items.len(), 2);
    for (item, name) in items.iter().zip(["a.laz", "b.las"]) {
        let alone = points_item(d, &[name, "--with-pointcloud"]);
        assert_eq!((&item["id"], &item["properties"]), (&alone["id"], &alone["properties"]));
        assert_eq!(item["assets"]["data"]["href"], format!("./{name}"));
    }
}

#[test]
fn files_created_while_the_datasets_are_read_are_not_replaced() {
    use terrio::stac_items::{StacBatch, StacDataset, write_stac_items};
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    std::fs::create_dir(d.join("items")).unwrap();
    let path = |name: &str| d.join(name).to_str().unwrap().to_string();
    let inputs = [path("tiles/a.tif"), path("tiles/b.tif")];
    let options = terrio::stac_item::StacItemOptions { datetime: Some("2024-06-01".into()), ..Default::default() };
    let write = |output: &str, others: &str, overwrite: bool| {
        // Another program writes its file once the first dataset is read.
        let meanwhile = |done: usize, _: usize| {
            if done == 1 {
                std::fs::write(d.join(others), "theirs").unwrap();
            }
        };
        let batch = StacBatch { jobs: std::num::NonZeroUsize::new(1), progress: Some(&meanwhile), ..Default::default() };
        write_stac_items(&inputs, &path(output), StacDataset::Raster, None, overwrite, &batch, &options)
    };
    let error = write("x.ndjson", "x.ndjson", false).unwrap_err().to_string();
    assert!(error.contains("was created while the datasets were read"), "{error}");
    assert_eq!(read(d.join("x.ndjson")), "theirs");
    let made = write("items", "items/b.json", false).unwrap();
    assert_eq!((made.items.len(), made.failures.len()), (1, 1));
    assert!(made.failures[0].error.to_string().contains("was created while"), "{:?}", made.failures);
    assert!(read(d.join("items/b.json")) == "theirs" && read(d.join("items/a.json")).contains("Feature"));
    write("x.ndjson", "x.ndjson", true).unwrap();
    assert_eq!(read(d.join("x.ndjson")).lines().count(), 2);
}

#[cfg(unix)]
#[test]
fn outputs_are_written_through_symbolic_links() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    std::fs::create_dir(d.join("real")).unwrap();
    std::os::unix::fs::symlink("real/x.ndjson", d.join("x.ndjson")).unwrap();
    for more in [&[][..], &["--overwrite"]] {
        ok(d, &[&["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "-o", "x.ndjson"], more].concat());
        assert!(d.join("x.ndjson").is_symlink());
        assert_eq!(read(d.join("real/x.ndjson")).lines().count(), 2);
    }
    // The links of items in a folder start from where it is.
    std::fs::create_dir(d.join("real/deep")).unwrap();
    std::os::unix::fs::symlink("real/deep", d.join("lnk")).unwrap();
    ok(d, &["stac", "raster", "tiles/a.tif", WHEN[0], WHEN[1], "-o", "lnk/"]);
    let item: Value = serde_json::from_str(&read(d.join("real/deep/a.json"))).unwrap();
    assert_eq!(item["assets"]["data"]["href"], "./../../tiles/a.tif");
    // But not two items to one file.
    std::fs::create_dir(d.join("items")).unwrap();
    std::os::unix::fs::symlink("b.json", d.join("items/a.json")).unwrap();
    for overwrite in [&[][..], &["--overwrite"]] {
        refused(d, "raster", &[&["tiles/*.tif", "-o", "items/"], overwrite].concat(), "the same file as that of another item");
        assert!(!d.join("items/b.json").exists());
    }
}

/// With a limit on the size of files, as a full disk has.
#[cfg(unix)]
#[test]
fn outputs_that_cannot_be_written_leave_the_files_they_replace() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    std::fs::create_dir(d.join("items")).unwrap();
    let old = "old".repeat(3000);
    for name in ["x.ndjson", "x.parquet", "items/a.json", "items/b.json"] {
        std::fs::write(d.join(name), &old).unwrap();
    }
    for output in ["x.ndjson", "x.parquet", "items/"] {
        let args = ["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "--with-proj", "--overwrite", "-o", output];
        let out = Command::new("sh")
            .args(["-c", "trap '' XFSZ; ulimit -f 1; exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_terrio")])
            .args(args)
            .current_dir(d)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{output}: {err}");
        assert!(output != "items/" || err.contains("its item could not be written to"), "{err}");
    }
    for name in ["x.ndjson", "x.parquet", "items/a.json", "items/b.json"] {
        assert_eq!(read(d.join(name)), old, "{name}");
    }
    for folder in [d.to_path_buf(), d.join("items")] {
        let partial = |e: std::io::Result<std::fs::DirEntry>| e.unwrap().file_name().to_string_lossy().contains("partial");
        assert!(!std::fs::read_dir(folder).unwrap().any(partial));
    }
}

#[test]
fn filters_by_area_find_items_across_the_antimeridian() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    write(d, "fiji.tif", Some(4326), (10, 5), [175.0, 1.0, 0.0, -15.0, 0.0, -1.0], |_| {});
    write(d, "rome.tif", Some(4326), (5, 5), [10.0, 1.0, 0.0, 45.0, 0.0, -1.0], |_| {});
    ok(d, &["stac", "raster", "fiji.tif", "rome.tif", WHEN[0], WHEN[1], "-o", "x.parquet"]);
    let found = |bbox: (f64, f64, f64, f64)| {
        let options = terrio::VectorOpenOptions { spatial_filter: Some(bbox), ..Default::default() };
        terrio::open_vector(d.join("x.parquet").to_str().unwrap(), &options).unwrap().layers[0].features.len()
    };
    assert_eq!(found((176.0, -19.0, 177.0, -18.0)), 1);
    assert_eq!(found((-178.0, -19.0, -177.0, -18.0)), 1);
    assert_eq!(found((11.0, 41.0, 12.0, 42.0)), 1);
}

#[test]
fn outputs_that_cannot_hold_the_items_are_refused_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    std::fs::create_dir(d.join("more")).unwrap();
    std::fs::copy(d.join("tiles/a.tif"), d.join("more/A.tif")).unwrap();
    for (args, message) in [
        (&["tiles/*.tif", "-o", "x.txt"][..], "does not name a format"),
        (&["tiles/*.tif", "-o", "x.json", "-f", "item"], "for one dataset"),
        (&["tiles/*.tif", "-f", "parquet"], "as --output"),
        (&["tiles/*.tif", "--id", "x"], "the id is that of one dataset"),
        (&["tiles/*.tif", "--asset-href", "x"], "the asset href is that of one dataset"),
        (&["tiles/*.tif", "-o", "none/x.ndjson"], "does not exist"),
        (&["tiles/a.tif", "more/A.tif", "-o", "out/"], "would be written to one file"),
        (&["tiles/a.tif", "tiles/b.tif", "-o", "tiles/a.tif", "-f", "ndjson", "--overwrite"], "overwrite the input"),
    ] {
        refused(d, "raster", args, message);
    }
    assert!(!d.join("out").exists());
    // Nor is an input replaced under the name of a part of it.
    let before = std::fs::read(d.join("tiles/a.tif")).unwrap();
    let args = ["/vsisubfile/0,tiles/a.tif", "tiles/b.tif", WHEN[0], WHEN[1], "-o", "tiles/a.tif", "-f", "ndjson", "--overwrite"];
    refused(d, "raster", &args, "overwrite the input");
    assert_eq!(std::fs::read(d.join("tiles/a.tif")).unwrap(), before);
    // Nor is a file in an input that is a folder, such as the metadata of a Zarr store.
    std::fs::create_dir(d.join("zarr.zarr")).unwrap();
    std::fs::write(d.join("zarr.zarr/zarr.json"), "metadata").unwrap();
    for args in [
        &["zarr.zarr", "-o", "zarr.zarr/"][..],
        &["ZARR:\"zarr.zarr\":/a", "-o", "zarr.zarr/zarr.json"],
        &["tiles/a.tif", "zarr.zarr", "-o", "zarr.zarr/new.ndjson"],
    ] {
        refused(d, "raster", &[args, &["--overwrite", WHEN[0], WHEN[1]]].concat(), "overwrite the input");
    }
    let (store, file) = (d.join("zarr.zarr"), d.join("zarr.zarr/zarr.json"));
    let error = terrio::stac_item::write_stac_raster(store.to_str().unwrap(), file.to_str().unwrap(), &Default::default());
    assert!(error.unwrap_err().to_string().contains("overwrite the input"));
    assert_eq!(read(file), "metadata");
    assert!(!d.join("zarr.zarr/new.ndjson").exists());
    #[cfg(unix)]
    {
        let printed = ok(d, &["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "-f", "ndjson", "-o", "/dev/stdout"]);
        assert_eq!(printed, ok(d, &["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "-f", "ndjson"]));
    }
}

#[test]
fn stac_geoparquet_has_a_row_per_item() {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    tiles(d);
    let args = ["stac", "raster", "tiles/*.tif", WHEN[0], WHEN[1], "--with-proj", "--with-raster", "-o", "x.parquet"];
    ok(d, &args);
    let reader = SerializedFileReader::new(std::fs::File::open(d.join("x.parquet")).unwrap()).unwrap();
    let metadata = reader.metadata().file_metadata();
    let value = |key: &str| -> Value {
        let found = metadata.key_value_metadata().unwrap().iter().find(|kv| kv.key == key).unwrap();
        serde_json::from_str(found.value.as_ref().unwrap()).unwrap()
    };
    assert_eq!(value("stac-geoparquet"), json!({ "version": "1.1.0" }));
    let geo = value("geo");
    assert_eq!((&geo["version"], &geo["primary_column"]), (&json!("1.1.0"), &json!("geometry")));
    assert_eq!(geo["columns"]["geometry"]["geometry_types"], json!(["Polygon"]));
    let columns: Vec<String> = metadata.schema_descr().columns().iter().map(|c| c.path().string()).collect();
    for name in
        ["type", "id", "links.list.element.href", "bbox.xmin", "assets.data.href", "assets.data.bands.list.element.nodata", "proj:code"]
    {
        assert!(columns.iter().any(|c| c == name), "{name}: {columns:?}");
    }
    let rows: Vec<String> = reader.get_row_iter(None).unwrap().map(|r| r.unwrap().to_string()).collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("id: \"a\"") && rows[0].contains("nodata: 0"), "{}", rows[0]);
    assert!(rows[1].contains("./tiles/b.tif") && rows[1].contains("EPSG:32612") && rows[1].contains("nodata: null"), "{}", rows[1]);
    let info: Value = serde_json::from_str(&ok(d, &["info", "x.parquet", "--json"])).unwrap();
    assert!(info.to_string().contains("Polygon"), "{info}");
    // A property cannot take the column of a member, which is said before any dataset is read.
    refused(d, "raster", &["no.tif", "none.tif", "-p", "links=1", "-o", "y.parquet"], "the property 'links'");
}
