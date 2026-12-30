//! Run the real commands through vector/raster I/O, including aliases and error handling.

use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(dir).output().unwrap()
}

fn ok(args: &[&str], dir: &Path) {
    let result = run(args, dir);
    assert!(result.status.success(), "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
}

fn first(path: &Path) -> terrio::Layer {
    terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap().layers.remove(0)
}

#[test]
fn topology_commands_preserve_attributes_and_use_output_modes() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("a.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"group":"east"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]}},{"type":"Feature","properties":{"group":"east"},"geometry":{"type":"Polygon","coordinates":[[[1,0],[2,0],[2,1],[1,1],[1,0]]]}},{"type":"Feature","properties":{"group":"west"},"geometry":null}]}"#).unwrap();
    std::fs::write(d.join("b.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"zone":7},"geometry":{"type":"Polygon","coordinates":[[[0.5,0],[1.5,0],[1.5,1],[0.5,1],[0.5,0]]]}}]}"#).unwrap();
    std::fs::write(d.join("invalid.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"bowtie"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,2],[0,2],[2,0],[0,0]]]}}]}"#).unwrap();
    ok(&["buffer", "a.geojson", "buffer.gpkg", "--distance", "0.1", "--quad-segs", "16", "--nln", "buffered"], d);
    assert_eq!(first(&d.join("buffer.gpkg")).len(), 3);
    let before = first(&d.join("buffer.gpkg")).features[0].geometry.clone();
    // Default output replaces the dataset; append adds features to the named layer.
    ok(&["buffer", "a.geojson", "buffer.gpkg", "--distance", "1", "--nln", "buffered"], d);
    assert_ne!(first(&d.join("buffer.gpkg")).features[0].geometry, before);
    ok(&["buffer", "a.geojson", "buffer.gpkg", "--distance", "1", "--nln", "buffered", "--append"], d);
    assert_eq!(first(&d.join("buffer.gpkg")).len(), 6);
    ok(&["buffer", "a.geojson", "buffer.gpkg", "--distance", "-0.1", "--nln", "buffered", "--overwrite"], d);
    assert_eq!(first(&d.join("buffer.gpkg")).len(), 3);
    ok(&["dissolve", "a.geojson", "dissolved.gpkg", "--field", "group"], d);
    let dissolved = first(&d.join("dissolved.gpkg"));
    assert_eq!(dissolved.len(), 2);
    assert_eq!(dissolved.schema.len(), 2);
    assert_eq!(dissolved.features[0].attributes[1], terrio::FieldValue::Integer(2));
    ok(&["is-valid", "invalid.geojson", "validity.gpkg"], d);
    assert_eq!(first(&d.join("validity.gpkg")).features[0].attributes[1], terrio::FieldValue::Boolean(false));
    ok(&["make-valid", "invalid.geojson", "fixed.gpkg"], d);
    let fixed = first(&d.join("fixed.gpkg"));
    assert_eq!(fixed.len(), 1);
    assert_eq!(terrio::ops::topology::validity(&fixed).features[0].attributes[1], terrio::FieldValue::Boolean(true));
    ok(&["clean", "a.geojson", "cleaned.gpkg", "--snap-grid", "0.1"], d);
    assert_eq!(first(&d.join("cleaned.gpkg")).len(), 3);
    for op in ["intersection", "union", "difference", "symmetric-difference"] {
        let name = format!("{op}.gpkg");
        ok(&["overlay", "a.geojson", "b.geojson", &name, "--operation", op], d);
        let out = first(&d.join(&name));
        assert!(!out.is_empty());
        assert!(out.schema.fields().iter().any(|f| f.name == "a_group"));
        assert!(out.schema.fields().iter().any(|f| f.name == "b_zone"));
    }
    for args in [
        vec!["buffer", "a.geojson", "bad.gpkg", "--distance", "NaN"],
        vec!["buffer", "a.geojson", "bad.gpkg", "--distance", "1", "--quad-segs", "0"],
        vec!["buffer", "invalid.geojson", "bad.gpkg", "--distance", "1"],
        vec!["dissolve", "a.geojson", "bad.gpkg", "--field", "missing"],
        vec!["clean", "a.geojson", "bad.gpkg", "--snap-grid", "-1"],
        vec!["overlay", "a.geojson", "b.geojson", "bad.gpkg", "--operation", "invalid"],
    ] {
        assert!(!run(&args, d).status.success(), "{args:?}");
        assert!(!d.join("bad.gpkg").exists());
    }
}

#[test]
fn geometry_commands_sample_multiple_rasters_and_create_a_footprint() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("input.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","id":9,"properties":{"label":"square"},"geometry":{"type":"MultiPolygon","coordinates":[[[[0,0],[1,0],[1,1],[0,1],[0,0]]],[[[1,1],[2,1],[2,2],[1,2],[1,1]]]]}}]}"#).unwrap();
    ok(&["multipart-to-singlepart", "input.geojson", "parts.gpkg", "--nln", "parts"], d);
    assert_eq!(first(&d.join("parts.gpkg")).len(), 2);
    ok(&["centroids", "parts.gpkg", "points.gpkg", "--layer", "parts"], d);
    let points = first(&d.join("points.gpkg"));
    assert_eq!(points.len(), 2);
    let Some(terrio::Geometry::Point(c)) = &points.features[0].geometry else { panic!() };
    assert_eq!((c.x, c.y), (0.5, 0.5));
    ok(&["extract-vertices", "input.geojson", "vertices.gpkg"], d);
    assert_eq!(first(&d.join("vertices.gpkg")).len(), 10);

    let cfg =
        terrio::RasterConfig { cols: 2, rows: 2, cell_size: 1.0, data_type: terrio::DataType::F64, nodata: -99.0, ..Default::default() };
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![10.0, 20.0, -99.0, 40.0]).unwrap(), true);
    ds.raster.crs.epsg = Some(4326);
    for name in ["a.tif", "b.tif"] {
        terrio::write_raster_dataset(&ds, d.join(name).to_str().unwrap(), &Default::default()).unwrap();
    }
    ok(&["sample", "points.gpkg", "samples.gpkg", "--raster", "a.tif", "--raster", "b.tif", "--prefix", "a", "--prefix", "b"], d);
    let samples = first(&d.join("samples.gpkg"));
    assert_eq!(samples.features[0].attributes[1..], [terrio::FieldValue::Null, terrio::FieldValue::Null]);
    assert_eq!(samples.features[1].attributes[1..], [terrio::FieldValue::Float(20.0), terrio::FieldValue::Float(20.0)]);
    assert_eq!(samples.schema.fields()[1].name, "a_b1");
    assert_eq!(samples.schema.fields()[2].name, "b_b1");
    ok(&["footprint", "a.tif", "footprint.gpkg"], d);
    assert_eq!(first(&d.join("footprint.gpkg")).len(), 1);

    for (args, message) in [
        (vec!["sample", "points.gpkg", "bad.gpkg", "--raster", "a.tif", "--band", "0"], "band 0"),
        (vec!["sample", "input.geojson", "bad.gpkg", "--raster", "a.tif"], "not a point"),
        (vec!["sample", "points.gpkg", "bad.gpkg", "--raster", "a.tif", "--prefix", "x", "--prefix", "y"], "one --prefix"),
        (vec!["footprint", "a.tif", "bad.gpkg", "--band", "0"], "band 0"),
    ] {
        let result = run(&args, d);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(message), "{}", String::from_utf8_lossy(&result.stderr));
        assert!(!d.join("bad.gpkg").exists());
    }
}

#[test]
fn sample_keeps_valid_points_after_a_projection_failure() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("sites.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"site":0},"geometry":{"type":"Point","coordinates":[0,0]}},{"type":"Feature","properties":{"site":1},"geometry":{"type":"Point","coordinates":[180,0]}},{"type":"Feature","properties":{"site":2},"geometry":{"type":"Point","coordinates":[0,0]}}]}"#).unwrap();
    let cfg = terrio::RasterConfig {
        cols: 1,
        rows: 1,
        x_min: -1.0,
        y_min: -1.0,
        cell_size: 2.0,
        data_type: terrio::DataType::F64,
        ..Default::default()
    };
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![42.0]).unwrap(), false);
    ds.raster.crs = terrio::crs::SpatialRef::parse("+proj=ortho +lat_0=0 +lon_0=0 +datum=WGS84 +units=m").unwrap().to_crs_info();
    terrio::write_raster_dataset(&ds, d.join("ortho.tif").to_str().unwrap(), &Default::default()).unwrap();
    let result = run(&["sample", "sites.geojson", "samples.gpkg", "--raster", "ortho.tif"], d);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(stderr.lines().filter(|l| l.contains("could not transform")).count(), 1);
    assert!(stderr.contains("warning") && stderr.contains("ortho_b1") && stderr.contains("1 point into"));
    let samples = first(&d.join("samples.gpkg"));
    assert_eq!(samples.len(), 3);
    for (i, value) in [terrio::FieldValue::Float(42.0), terrio::FieldValue::Null, terrio::FieldValue::Float(42.0)].into_iter().enumerate() {
        assert_eq!(samples.features[i].attributes[0], terrio::FieldValue::Integer(i as i64));
        assert_eq!(samples.features[i].attributes[1], value);
    }
}

#[test]
fn vector_conversion_refuses_ballparks_and_reports_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("point.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[110,35]}}]}"#).unwrap();
    let args = ["convert", "point.geojson", "out.geojson", "--s-srs", "EPSG:4610", "--t-srs", "EPSG:4326"];
    let output = run(&args, dir.path());
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ballpark"));
    let mut strict = args.to_vec();
    strict[2] = "strict.geojson";
    strict.extend(["--ct-opt", "ALLOW_BALLPARK=NO"]);
    let output = run(&strict, dir.path());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ALLOW_BALLPARK"));
    assert!(!dir.path().join("strict.geojson").exists());
}

#[test]
fn crs_prints_projjson() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&["crs", "EPSG:32632", "--projjson"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let out = String::from_utf8(output.stdout).unwrap();
    // Only the PROJJSON, so that the output is a PROJJSON file.
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((v["type"].as_str(), v["conversion"]["name"].as_str()), (Some("ProjectedCRS"), Some("UTM zone 32N")));
    // Not with a transformation, which it would not apply to.
    let output = run(&["crs", "EPSG:32632", "--projjson", "--to", "EPSG:4326"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    // Nor with points, which it would drop.
    let output = run(&["crs", "EPSG:4326", "--projjson", "10", "20"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    // Refused rather than written wrongly.
    let output = run(&["crs", "+proj=longlat +lon_0=10 +datum=WGS84", "--projjson"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("+lon_0=10"));
}

#[test]
fn crs_prints_axis_order_body_and_conversion_parameters() {
    // As PROJ 9.9.0 reads EPSG:2056 (see terrio-crs's tests/crs_accessors.rs).
    let dir = tempfile::tempdir().unwrap();
    let output = run(&["crs", "EPSG:2056"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Axis order: east, north\nBody: Earth\nMethod: somerc (lon_0=7.43958333333333 "), "{text}");
    assert!(text.contains(" x_0=2600000 y_0=1200000 prime meridian=0 a=6377397.155 "), "{text}");
    let output = run(&["crs", "EPSG:4326"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let wgs84_text = String::from_utf8(output.stdout).unwrap();
    assert!(wgs84_text.contains("Axis order: north, east\n"), "{wgs84_text}");
    assert!(!wgs84_text.contains("Vertical axis:"), "{wgs84_text}");
}

#[test]
fn crs_prints_vertical_axis_for_vertical_and_compound_crss() {
    let dir = tempfile::tempdir().unwrap();

    // Compound geographic + NAVD88 height (US survey foot, up).
    let output = run(&["crs", "EPSG:4326+6360"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(
            "Vertical axis: Gravity-related height (EPSG:6360, direction=up, unit=US survey foot, metres per unit=0.30480060960121924)\n"
        ),
        "{text}"
    );

    // Compound projected + ODN height (EPSG:7405 -> vertical CRS EPSG:5701, metre, up).
    let output = run(&["crs", "EPSG:7405"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Vertical axis: Gravity-related height (EPSG:5701, direction=up, unit=metre, metres per unit=1)\n"), "{text}");

    // Standalone vertical depth CRS (EPSG:5715, MSL depth, metre, down).
    let output = run(&["crs", "EPSG:5715"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Axis order: other\n"), "{text}");
    assert!(!text.contains("Body:"), "{text}");
    assert!(text.contains("Vertical axis: Depth (EPSG:5715, direction=down, unit=metre, metres per unit=1)\n"), "{text}");

    // Standalone vertical height in international feet (EPSG:8228).
    let output = run(&["crs", "EPSG:8228"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("Vertical axis: Gravity-related height (EPSG:8228, direction=up, unit=foot, metres per unit=0.3048)\n"),
        "{text}"
    );

    // Compound projected + NAVD88 depth in US survey feet (EPSG:2263+6358).
    let output = run(&["crs", "EPSG:2263+6358"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("Vertical axis: Depth (EPSG:6358, direction=down, unit=US survey foot, metres per unit=0.30480060960121924)\n"),
        "{text}"
    );

    // PROJ string with +geoidgrids and +vunits: no vertical EPSG code.
    let output = run(&["crs", "+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=ft +type=crs"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Vertical axis: Gravity-related height (direction=up, unit=foot, metres per unit=0.3048)\n"), "{text}");

    // Ellipsoidal 3D, geocentric and 2D CRSs have no vertical CRS axis line.
    for crs in ["EPSG:4979", "EPSG:4978", "EPSG:32631"] {
        let output = run(&["crs", crs], dir.path());
        assert!(output.status.success(), "{crs}: {}", String::from_utf8_lossy(&output.stderr));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("Vertical axis:"), "{crs}: {text}");
    }
}

#[test]
fn crs_json_reports_vertical_axis_axes_and_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let parse_json = |args: &[&str]| -> serde_json::Value {
        let output = run(args, dir.path());
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };

    // Compound geographic + NAVD88 height (ftUS).
    let v = parse_json(&["crs", "EPSG:4326+6360", "--json"]);
    assert_eq!(v["geographic"], true);
    assert_eq!(v["geocentric"], false);
    assert_eq!(v["has_height"], true);
    assert_eq!(v["axis_order"], "north, east");
    assert_eq!(v["body"], "Earth");
    assert!(v.get("wkt").is_none(), "WKT is omitted unless --wkt is passed: {v}");
    assert_eq!(v["vertical_axis"]["epsg"], 6360);
    assert_eq!(v["vertical_axis"]["name"], "Gravity-related height");
    assert_eq!(v["vertical_axis"]["abbrev"], "H");
    assert_eq!(v["vertical_axis"]["unit_name"], "US survey foot");
    assert!((v["vertical_axis"]["to_meter"].as_f64().unwrap() - 0.30480060960121924).abs() < 1e-12);
    assert_eq!(v["vertical_axis"]["direction"], "up");
    assert_eq!(v["vertical_axis"]["down"], false);
    assert_eq!(v["axes"].as_array().unwrap().len(), 3);

    // `--json --wkt` includes the WKT string alongside the structured description.
    let with_wkt = parse_json(&["crs", "EPSG:4326+6360", "--json", "--wkt"]);
    assert!(with_wkt["wkt"].as_str().is_some_and(|w| w.contains("6360")), "{with_wkt}");

    // Standalone vertical depth CRS (EPSG:5715).
    let depth = parse_json(&["crs", "EPSG:5715", "--json"]);
    assert_eq!(depth["authority"], "EPSG");
    assert_eq!(depth["code"], 5715);
    assert_eq!(depth["geographic"], false);
    assert_eq!(depth["axis_order"], "other");
    assert!(depth.get("body").is_none());
    assert!(depth.get("method").is_none());
    assert_eq!(depth["vertical_axis"]["epsg"], 5715);
    assert_eq!(depth["vertical_axis"]["name"], "Depth");
    assert_eq!(depth["vertical_axis"]["abbrev"], "D");
    assert_eq!(depth["vertical_axis"]["unit_name"], "metre");
    assert_eq!(depth["vertical_axis"]["to_meter"], 1.0);
    assert_eq!(depth["vertical_axis"]["direction"], "down");
    assert_eq!(depth["vertical_axis"]["down"], true);
    assert_eq!(depth["axes"].as_array().unwrap().len(), 1);

    // Compound projected + NAVD88 depth (ftUS).
    let comp_depth = parse_json(&["crs", "EPSG:2263+6358", "--json"]);
    assert_eq!(comp_depth["method"]["method"], "lcc");
    assert_eq!(comp_depth["vertical_axis"]["epsg"], 6358);
    assert_eq!(comp_depth["vertical_axis"]["direction"], "down");
    assert_eq!(comp_depth["vertical_axis"]["down"], true);
    assert_eq!(comp_depth["vertical_axis"]["unit_name"], "US survey foot");
    assert!((comp_depth["vertical_axis"]["to_meter"].as_f64().unwrap() - 0.30480060960121924).abs() < 1e-12);

    // PROJ string with +geoidgrids: vertical_axis present without epsg.
    let geoid = parse_json(&["crs", "+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=ft +type=crs", "--json"]);
    assert!(geoid["vertical_axis"].get("epsg").is_none());
    assert_eq!(geoid["vertical_axis"]["direction"], "up");
    assert_eq!(geoid["vertical_axis"]["down"], false);
    assert_eq!(geoid["vertical_axis"]["unit_name"], "foot");
    assert_eq!(geoid["vertical_axis"]["to_meter"], 0.3048);

    // Geographic 3D (ellipsoidal height), geocentric and 2D CRSs omit `vertical_axis`.
    let geog3d = parse_json(&["crs", "EPSG:4979", "--json"]);
    assert_eq!(geog3d["has_height"], true);
    assert!(geog3d.get("vertical_axis").is_none());
    assert_eq!(geog3d["axes"].as_array().unwrap().len(), 3);
    assert_eq!(geog3d["axes"][2]["name"], "Ellipsoidal height");

    let geocent = parse_json(&["crs", "EPSG:4978", "--json"]);
    assert_eq!(geocent["geocentric"], true);
    assert_eq!(geocent["has_height"], true);
    assert!(geocent.get("vertical_axis").is_none());

    // Both formats retain CRS84's longitude-first order for literal and file inputs.
    let crs84_file = dir.path().join("crs84.txt");
    std::fs::write(&crs84_file, "OGC:CRS84\n").unwrap();
    for crs in ["OGC:CRS84", crs84_file.to_str().unwrap()] {
        let output = run(&["crs", crs], dir.path());
        assert!(output.status.success(), "{crs}: {}", String::from_utf8_lossy(&output.stderr));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.lines().any(|line| line == "Axis order: east, north"), "{crs}: {text}");

        let crs84 = parse_json(&["crs", crs, "--json"]);
        assert_eq!(crs84["geographic"], true);
        assert_eq!(crs84["has_height"], false);
        assert_eq!(crs84["axis_order"], "east, north", "{crs}");
        assert!(crs84.get("vertical_axis").is_none());
        assert_eq!(crs84["axes"][0]["abbrev"], "Lon");
        assert_eq!(crs84["axes"][1]["abbrev"], "Lat");
    }

    // `--json` conflicts with single-format exports and coordinate transformations.
    for bad in [
        &["crs", "EPSG:4326", "--json", "--to", "EPSG:3857"][..],
        &["crs", "EPSG:4326", "--json", "--projjson"][..],
        &["crs", "EPSG:4326", "--json", "--proj4"][..],
        &["crs", "EPSG:4326", "--json", "--proj4-gdal"][..],
        &["crs", "EPSG:4326", "--json", "--wkt1-strict"][..],
        &["crs", "EPSG:4326", "--json", "10", "20"][..],
    ] {
        let output = run(bad, dir.path());
        assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"), "{bad:?}");
    }
}

#[test]
fn crs_prints_proj_string() {
    let dir = tempfile::tempdir().unwrap();
    // PROJ 9.9.0's `projinfo -o PROJ EPSG:2056`: without its datum shift, as PROJ writes it.
    let output = run(&["crs", "EPSG:2056", "--proj4"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        "+proj=somerc +lat_0=46.9524055555556 +lon_0=7.43958333333333 +k_0=1 +x_0=2600000 +y_0=1200000 +ellps=bessel +units=m +no_defs +type=crs"
    );
    // An engineering CRS has none.
    let local = r#"LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],AXIS["X",EAST],AXIS["Y",NORTH]]"#;
    let output = run(&["crs", local, "--proj4"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("no PROJ string"));
    // Not with a transformation, which it would not apply to.
    let output = run(&["crs", "EPSG:2056", "--proj4", "--to", "EPSG:4326"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn crs_prints_gdal_proj_string() {
    let dir = tempfile::tempdir().unwrap();
    // GDAL 3.13.3's `ExportToProj4` of EPSG:2056 (PROJ 9.9.0, network off): GDAL adds its datum
    // shift, which PROJ's string leaves out.
    let output = run(&["crs", "EPSG:2056", "--proj4-gdal"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        "+proj=somerc +lat_0=46.9524055555556 +lon_0=7.43958333333333 +k_0=1 +x_0=2600000 +y_0=1200000 +ellps=bessel +towgs84=674.374,15.056,405.346,0,0,0,0 +units=m +no_defs"
    );
    let local = r#"LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],AXIS["X",EAST],AXIS["Y",NORTH]]"#;
    let output = run(&["crs", local, "--proj4-gdal"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("no PROJ string"));
    let output = run(&["crs", "EPSG:2056", "--proj4-gdal", "--proj4"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn crs_prints_strict_wkt1() {
    let dir = tempfile::tempdir().unwrap();
    // PROJ 9.9.0's WKT1_GDAL of EPSG:4326, with GDAL's axes (pyproj 3.8.0,
    // `to_wkt("WKT1_GDAL", output_axis_rule=True)`).
    let output = run(&["crs", "EPSG:4326", "--wkt1-strict"], dir.path());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]"#
    );
    // A datum grid needs the PROJ4 extension; PROJ writes no WKT 1 of a geographic 3D CRS.
    for crs in ["+proj=longlat +ellps=clrk66 +nadgrids=conus +no_defs", "EPSG:4979"] {
        let output = run(&["crs", crs, "--wkt1-strict"], dir.path());
        assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("no WKT 1 without"), "{crs}");
    }
    let output = run(&["crs", "EPSG:4326", "--wkt1-strict", "--wkt"], dir.path());
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
}

#[test]
fn crs_promotes_2d_crss_to_3d_on_request() {
    // RD New to WGS 84 3D: the height is kept (h = 0) unless the 2D CRS is promoted, when it goes
    // through the datum transformation (43.6 m, as GDAL after `PromoteTo3D`).
    let dir = tempfile::tempdir().unwrap();
    let height = |extra: &[&str]| {
        let args = [&["crs", "EPSG:28992", "--to", "EPSG:4979", "--dim", "3", "85000", "447000", "0"], extra].concat();
        let output = run(&args, dir.path());
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let out = String::from_utf8(output.stdout).unwrap();
        out.split_whitespace().nth(2).unwrap().parse::<f64>().unwrap()
    };
    assert_eq!(height(&[]), 0.0);
    assert!((height(&["--ct-opt", "PROMOTE_TO_3D=YES"]) - 43.6).abs() < 0.1);
}

#[test]
fn point_cloud_reprojection_rejects_coordinate_options_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&["convert", "missing.las", "out.las", "--t-srs", "EPSG:4326", "--ct-opt", "ONLY_BEST=YES"], dir.path());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--ct-opt is not supported for point-cloud reprojection"));
    assert!(!dir.path().join("out.las").exists());
}

#[test]
fn footprint_writes_source_and_custom_attributes_to_singlepart_shapefiles() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cfg = terrio::RasterConfig { cols: 2, rows: 2, data_type: terrio::DataType::F64, nodata: 0., ..Default::default() };
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![1., 0., 0., 1.]).unwrap(), true);
    ds.raster.crs.epsg = Some(4326);
    terrio::write_raster_dataset(&ds, d.join("scene.tif").to_str().unwrap(), &Default::default()).unwrap();
    ok(&["footprint", "scene.tif", "parts.shp", "--singlepart", "--attribute", "label=a=b", "--attribute", "empty="], d);
    let parts = first(&d.join("parts.shp"));
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.crs_epsg(), Some(4326));
    assert_eq!(parts.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["location", "label", "empty"]);
    for feature in &parts.features {
        assert_eq!(&feature.attributes[..2], &[terrio::FieldValue::Text("scene.tif".into()), terrio::FieldValue::Text("a=b".into())]);
        assert!(matches!(feature.geometry, Some(terrio::Geometry::Polygon { .. })));
    }
    ok(&["footprint", "scene.tif", "multi.gpkg", "--location-field", "source"], d);
    let multi = first(&d.join("multi.gpkg"));
    assert_eq!(multi.len(), 1);
    assert_eq!(multi.schema.fields()[0].name, "source");
    assert_eq!(multi.features[0].attributes, [terrio::FieldValue::Text("scene.tif".into())]);
    ok(&["footprint", "scene.tif", "bare.gpkg", "--no-location", "--attribute", "kind=test"], d);
    assert_eq!(first(&d.join("bare.gpkg")).schema.len(), 1);
    for extra in [
        vec!["--attribute", "missing"],
        vec!["--attribute", "=value"],
        vec!["--attribute", "LOCATION=duplicate"],
        vec!["--location-field", ""],
    ] {
        let mut args = vec!["footprint", "scene.tif", "bad.shp"];
        args.extend(extra);
        assert!(!run(&args, d).status.success());
        assert!(!d.join("bad.shp").exists());
        assert!(!d.join("bad.dbf").exists());
    }
}

#[test]
fn footprint_long_source_paths_follow_dbf_limits_and_survive_in_geopackage() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let source = format!("{}/{}/scene.tif", "a".repeat(130), "b".repeat(130));
    let path = d.join(&source);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let cfg = terrio::RasterConfig { cols: 1, rows: 1, data_type: terrio::DataType::F64, ..Default::default() };
    let ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![1.]).unwrap(), false);
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
    ok(&["footprint", &source, "long.shp"], d);
    assert_eq!(first(&d.join("long.shp")).features[0].attributes[0], terrio::FieldValue::Text(source[..254].into()));
    ok(&["footprint", &source, "long.gpkg"], d);
    assert_eq!(first(&d.join("long.gpkg")).features[0].attributes[0], terrio::FieldValue::Text(source));
}

#[test]
fn vector_geometry_commands_stream_and_write_whole_layers() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("lines.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"k":"a","v":1},"geometry":{"type":"LineString","coordinates":[[0,0],[5,0.1],[10,0]]}},{"type":"Feature","properties":{"k":"b","v":2},"geometry":{"type":"LineString","coordinates":[[20,0],[30,0]]}},{"type":"Feature","properties":{"k":"a","v":3},"geometry":null}]}"#).unwrap();
    let coords = |path: &str, i: usize| -> Vec<(f64, f64)> {
        let l = first(&d.join(path));
        l.features[i].geometry.as_ref().unwrap().all_coords().iter().map(|c| (c.x, c.y)).collect()
    };
    // GeoJSON to GeoJSON streams; GeoPackage is written whole.
    for out in ["simple.geojson", "simple.gpkg"] {
        ok(&["simplify", "lines.geojson", out, "--tolerance", "1"], d);
        assert_eq!(coords(out, 0), [(0.0, 0.0), (10.0, 0.0)]);
        assert!(first(&d.join(out)).features[2].geometry.is_none(), "null geometries stay null");
    }
    ok(&["simplify", "lines.geojson", "dp.geojson", "--tolerance", "1", "--method", "douglas-peucker"], d);
    assert_eq!(coords("dp.geojson", 0), [(0.0, 0.0), (10.0, 0.0)]);
    assert!(first(&d.join("dp.geojson")).features[2].geometry.is_none());
    ok(&["segmentize", "lines.geojson", "dense.geojson", "--max-length", "3"], d);
    assert_eq!(coords("dense.geojson", 1).len(), 5);
    ok(&["swap-xy", "lines.geojson", "swapped.geojson"], d);
    assert_eq!(coords("swapped.geojson", 1), [(0.0, 20.0), (0.0, 30.0)]);
    ok(&["convex-hull", "lines.geojson", "hull.geojson"], d);
    assert_eq!(first(&d.join("hull.geojson")).features[0].geometry.as_ref().unwrap().geom_type(), terrio::GeometryType::Polygon);
    ok(&["concave-hull", "lines.geojson", "concave.geojson", "--ratio", "0.5"], d);
    ok(&["set-geom-type", "lines.geojson", "multi.gpkg", "--multi"], d);
    let multi = first(&d.join("multi.gpkg"));
    assert_eq!(multi.geom_type, Some(terrio::GeometryType::MultiLineString));
    ok(&["set-geom-type", "lines.geojson", "points.geojson", "--geometry-type", "POINT", "--skip"], d);
    assert_eq!(first(&d.join("points.geojson")).len(), 1, "only the null geometry is kept");
    ok(&["combine", "lines.geojson", "combined.gpkg", "--group-by", "k", "--add-extra-fields", "sometimes-identical"], d);
    let combined = first(&d.join("combined.gpkg"));
    assert_eq!(combined.len(), 2);
    assert_eq!(combined.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["k", "v"]);
    ok(&["sort", "lines.geojson", "sorted.geojson", "--method", "strtree"], d);
    assert!(first(&d.join("sorted.geojson")).features[2].geometry.is_none());
    ok(&["convert", "lines.geojson", "converted.geojson", "--simplify", "1"], d);
    assert_eq!(coords("converted.geojson", 0), [(0.0, 0.0), (10.0, 0.0)]);
    // Append goes through the whole-layer path.
    ok(&["simplify", "lines.geojson", "simple.gpkg", "--tolerance", "1", "--append"], d);
    assert_eq!(first(&d.join("simple.gpkg")).len(), 6);
    for bad in [
        &["simplify", "lines.geojson", "x.geojson", "--tolerance", "-1"][..],
        &["simplify", "lines.geojson", "x.geojson", "--tolerance", "1", "--method", "visvalingam"],
        &["simplify", "lines.geojson", "x.geojson", "--tolerance", "1", "--method", "douglas-peucker", "--collapse", "maybe"],
        &["simplify", "lines.geojson", "x.geojson", "--tolerance", "-1", "--method", "douglas-peucker"],
        &["concave-hull", "lines.geojson", "x.geojson", "--ratio", "2"],
        &["set-geom-type", "lines.geojson", "x.geojson", "--linear", "--curve"],
        &["set-geom-type", "lines.geojson", "x.geojson", "--geometry-type", "TIN"],
        &["set-geom-type", "lines.geojson", "x.geojson", "--geometry-type", "POINT", "--multi"],
        &["combine", "lines.geojson", "x.geojson", "--group-by", "missing"],
        &["convert", "lines.geojson", "x.geojson", "--simplify", "1", "--segmentize", "1"],
    ] {
        assert!(!run(bad, d).status.success(), "{bad:?} should fail");
    }
}

#[test]
fn set_geom_type_writes_the_requested_declaration_to_a_geopackage() {
    use terrio::GeometryType::{MultiPolygon, Point, Polygon};
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let square = r#"{"type":"Feature","properties":{},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}}"#;
    let point = r#"{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,1]}}"#;
    let collection = |f: &str| format!(r#"{{"type":"FeatureCollection","features":[{f}]}}"#);
    std::fs::write(d.join("polygons.geojson"), collection(square)).unwrap();
    std::fs::write(d.join("mixed.geojson"), collection(&format!("{square},{point}"))).unwrap();
    let source = |name: &str| {
        let mut l = terrio::open_vector(d.join(name).to_str().unwrap(), &Default::default()).unwrap().layers.remove(0);
        l.name = name.split('.').next().unwrap().into();
        l
    };
    terrio::write_vector(&[source("polygons.geojson"), source("mixed.geojson")], d.join("two.gpkg").to_str().unwrap(), &Default::default())
        .unwrap();
    // (input, options, the declared type or the refusal); the feature types stay with --layer-only.
    type Declared = Result<Option<terrio::GeometryType>, &'static str>;
    let cases: &[(&str, &[&str], Declared)] = &[
        ("polygons.geojson", &["--layer-only", "--geometry-type", "GEOMETRY"], Ok(None)),
        ("polygons.geojson", &["--geometry-type", "GEOMETRY"], Ok(None)),
        ("polygons.geojson", &["--layer-only", "--geometry-type", "POLYGON"], Ok(Some(Polygon))),
        ("polygons.geojson", &["--layer-only", "--geometry-type", "POINT"], Err("does not match declared Point")),
        // Without a type by name, the features' type is declared, also for an input that has none.
        ("polygons.geojson", &["--layer-only"], Ok(Some(Polygon))),
        ("polygons.geojson", &["--layer-only", "--multi"], Ok(Some(Polygon))),
        ("polygons.geojson", &["--layer-only", "--dim", "XYZ"], Ok(Some(Polygon))),
        ("polygons.geojson", &["--multi"], Ok(Some(MultiPolygon))),
        ("polygons.geojson", &["--feature-only", "--multi"], Ok(Some(MultiPolygon))),
        ("polygons.geojson", &["--feature-only", "--geometry-type", "GEOMETRY"], Ok(Some(Polygon))),
        ("mixed.geojson", &["--layer-only", "--geometry-type", "GEOMETRY"], Ok(None)),
        // Features that cannot be converted are kept, and the inferred type covers them.
        ("mixed.geojson", &["--geometry-type", "POLYGON"], Ok(None)),
        ("mixed.geojson", &["--geometry-type", "POINT", "--skip"], Ok(Some(Point))),
        ("two.gpkg", &["--layer-only", "--geometry-type", "GEOMETRY"], Ok(None)),
    ];
    for (input, options, expected) in cases {
        // Without a flag features are streamed; --overwrite and --append write whole layers.
        for mode in [None, Some("--overwrite"), Some("--append")] {
            let output = d.join("out.gpkg");
            let _ = std::fs::remove_file(&output);
            match mode {
                None => std::fs::write(&output, "old").unwrap(),
                // Replaces the layers of the same names.
                Some("--overwrite") => {
                    let existing = terrio::open_vector(d.join(input).to_str().unwrap(), &Default::default()).unwrap();
                    terrio::write_vector(&existing.layers, output.to_str().unwrap(), &Default::default()).unwrap();
                }
                _ => {}
            }
            let before = std::fs::read(&output).ok();
            let mut args = vec!["set-geom-type", input, "out.gpkg"];
            args.extend(options.iter());
            args.extend(mode);
            let run = run(&args, d);
            let stderr = String::from_utf8_lossy(&run.stderr);
            match expected {
                Ok(declared) => {
                    assert!(run.status.success(), "{args:?}: {stderr}");
                    let out = terrio::open_vector(output.to_str().unwrap(), &Default::default()).unwrap();
                    assert_eq!(out.layers.len(), if *input == "two.gpkg" { 2 } else { 1 }, "{args:?}");
                    for l in &out.layers {
                        assert_eq!(l.geom_type, *declared, "{args:?}");
                    }
                }
                Err(message) => {
                    assert!(!run.status.success(), "{args:?}");
                    assert!(stderr.contains(message), "{args:?}: {stderr}");
                    assert_eq!(std::fs::read(&output).ok(), before, "{args:?}: a refusal keeps the existing file");
                }
            }
        }
    }
    // The other formats have no such declaration and are written as before.
    ok(&["set-geom-type", "polygons.geojson", "out.geojson", "--layer-only", "--geometry-type", "POINT"], d);
}

/// `--overwrite` of a GeoParquet file writes what a new file would hold, also over a damaged one.
#[test]
fn overwriting_a_file_of_one_layer_writes_a_new_file() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join("a.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"v":[1.5,2]},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
    for command in ["convert", "swap-xy"] {
        ok(&[command, "a.geojson", "new.parquet"], d);
        std::fs::write(d.join("old.parquet"), "damaged").unwrap();
        // Over the damaged file, then over the one just written.
        for run in 1..=2 {
            ok(&[command, "a.geojson", "old.parquet", "--overwrite"], d);
            assert!(std::fs::read(d.join("old.parquet")).unwrap() == std::fs::read(d.join("new.parquet")).unwrap(), "{command}, run {run}");
        }
    }
}

#[test]
fn standalone_simplify_propagates_errors_on_streamed_and_whole_layer_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join("singleton.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"LineString","coordinates":[[1,2]]}}]}"#).unwrap();
    for extra in [None, Some("--overwrite"), Some("--append")] {
        let mut args = vec!["simplify", "singleton.geojson", "simplified.geojson", "--tolerance", "1"];
        args.extend(extra);
        let output = run(&args, d);
        assert!(!output.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("at least two points"));
    }
    ok(&["convert", "singleton.geojson", "converted.geojson", "--simplify", "1"], d);
    assert_eq!(first(&d.join("converted.geojson")).features[0].geometry.as_ref().unwrap().all_coords().len(), 1);
}

#[test]
fn streamed_geometry_commands_refuse_one_name_for_multiple_layers() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("multiple.gpkg");
    let mut a = terrio::Layer::new("a");
    a.push(terrio::Feature { fid: 1, geometry: Some(terrio::Geometry::point(0., 0.)), attributes: vec![] });
    let mut b = a.clone();
    b.name = "b".into();
    terrio::write_vector(&[a, b], source.to_str().unwrap(), &Default::default()).unwrap();
    let output = run(&["simplify", "multiple.gpkg", "output.gpkg", "--tolerance", "1", "--nln", "same"], dir.path());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("single input layer"));
    assert!(!dir.path().join("output.gpkg").exists());
}

#[test]
fn vector_grid_accepts_negative_search_axes_and_refuses_large_grids() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(
        d.join("points.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[0,0,1]}}]}"#,
    )
    .unwrap();
    ok(
        &[
            "vector-grid",
            "nearest",
            "points.geojson",
            "grid.tif",
            "--radius1",
            "-1",
            "--radius2",
            "-1",
            "--extent",
            "-1",
            "-1",
            "1",
            "1",
            "--size",
            "2",
            "2",
        ],
        d,
    );
    let missing = run(&["vector-grid", "nearest", "points.geojson", "partial.tif", "-l", "points", "-l", "typo"], d);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("typo"));
    assert!(!d.join("partial.tif").exists());
    let result = run(&["vector-grid", "nearest", "points.geojson", "large.tif", "--size", "100000", "100000"], d);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("too large"));
    assert!(!d.join("large.tif").exists());
}

/// `convert -f` writes terrio's JP2 under each name of a JPEG 2000 driver, in builds with the GDAL
/// backend too, whose drivers are used only for names terrio does not know: `JP2MrSID` was refused
/// (`unknown raster format`). The file reads back as JP2, with its pixels.
#[test]
fn convert_writes_jp2_under_each_jpeg_2000_driver_name() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cfg = terrio::RasterConfig { cols: 4, rows: 3, data_type: terrio::DataType::U8, ..Default::default() };
    let mut ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, (0..12).map(f64::from).collect()).unwrap(), false);
    ds.raster.crs.epsg = Some(4326);
    terrio::write_raster_dataset(&ds, d.join("in.tif").to_str().unwrap(), &Default::default()).unwrap();
    for name in ["JP2MrSID", "JP2OpenJPEG", "JPEG2000", "JP2KAK", "JP2ECW"] {
        let out = format!("{name}.jp2");
        ok(&["convert", "in.tif", &out, "-f", name], d);
        let back = terrio::open_raster(d.join(&out).to_str().unwrap()).unwrap();
        assert_eq!(back.driver, terrio::formats::RasterDriver::JP2, "{name}");
        let terrio::raster::RasterData::U8(values) = &back.raster.data else { panic!("{name}: not Byte") };
        assert_eq!(values, &(0..12).collect::<Vec<u8>>(), "{name}");
    }
}

/// Streamed TIFF outputs clip as GDAL 3.13.3 does, with diagnostics on stderr.
#[test]
fn translate_reports_wider_packed_clipping_but_keeps_bilevel_silent() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for (bits, data_type, value) in [(1, terrio::DataType::U8, 255.), (12, terrio::DataType::U16, 65535.)] {
        let cfg = terrio::RasterConfig { cols: 4, rows: 6, data_type, ..Default::default() };
        let ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, vec![value; 24]).unwrap(), false);
        terrio::write_raster_dataset(&ds, d.join("source.tif").to_str().unwrap(), &Default::default()).unwrap();
        for driver in ["GTiff", "COG"] {
            let output = format!("{driver}-{bits}.tif");
            let nbits = format!("NBITS={bits}");
            let result = run(&["translate", "source.tif", &output, "-f", driver, "--co", &nbits], d);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{stderr}");
            assert_eq!(stderr.matches("clipped to fit").count(), usize::from(bits > 1), "{stderr}");
            let back = terrio::open_raster(d.join(&output).to_str().unwrap()).unwrap();
            let maximum = ((1u32 << bits) - 1) as f64;
            assert!(back.raster.data.to_f64_vec().iter().all(|&v| v == maximum));
        }
    }
}

#[test]
fn streamed_centroid_make_valid_clean_and_buffer_match_whole_layer_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(
        d.join("mixed.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"id":1},"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,0],[2,2],[0,2],[0,0]]]}},{"type":"Feature","properties":{"id":2},"geometry":{"type":"LineString","coordinates":[]}},{"type":"Feature","properties":{"id":3},"geometry":null}]}"#,
    )
    .unwrap();
    std::fs::write(
        d.join("repair.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"bowtie"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,2],[0,2],[2,0],[0,0]]]}},{"type":"Feature","properties":{"name":"ok_z"},"geometry":{"type":"Point","coordinates":[5,6,7]}}]}"#,
    )
    .unwrap();
    ok(&["convert", "mixed.geojson", "mixed.gpkg"], d);
    ok(&["convert", "repair.geojson", "repair.gpkg"], d);

    let assert_same_layer = |left: &terrio::Layer, right: &terrio::Layer| {
        assert_eq!(left.geom_type, right.geom_type);
        let fields = |l: &terrio::Layer| l.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>();
        assert_eq!(fields(left), fields(right));
        assert_eq!(left.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())), right.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())));
        assert_eq!(left.features.len(), right.features.len());
        for (a, b) in left.features.iter().zip(&right.features) {
            assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
        }
    };

    // Streamed vs whole-layer (--overwrite) parity for centroid (including empty & null).
    ok(&["centroid", "mixed.gpkg", "c_stream.gpkg"], d);
    ok(&["centroid", "mixed.gpkg", "c_whole.gpkg", "--overwrite"], d);
    assert_same_layer(&first(&d.join("c_stream.gpkg")), &first(&d.join("c_whole.gpkg")));

    // Streamed vs whole-layer parity for make-valid.
    ok(&["make-valid", "repair.gpkg", "mv_stream.gpkg"], d);
    ok(&["make-valid", "repair.gpkg", "mv_whole.gpkg", "--overwrite"], d);
    assert_same_layer(&first(&d.join("mv_stream.gpkg")), &first(&d.join("mv_whole.gpkg")));

    // Streamed vs whole-layer parity for clean, whose collapsed features stay without a geometry.
    std::fs::write(
        d.join("dirty.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"collapsed"},"geometry":{"type":"LineString","coordinates":[[5,5],[5.01,5.01]]}},{"type":"Feature","properties":{"name":"bowtie"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,2],[0,2],[2,0],[0,0]]]}},{"type":"Feature","properties":{"name":"null"},"geometry":null},{"type":"Feature","properties":{"name":"duplicates"},"geometry":{"type":"LineString","coordinates":[[0,0,1],[0.01,0,2],[1,1,3]]}}]}"#,
    )
    .unwrap();
    ok(&["convert", "dirty.geojson", "dirty.gpkg"], d);
    ok(&["clean", "dirty.gpkg", "clean_stream.gpkg", "--snap-grid", "0.1"], d);
    ok(&["clean", "dirty.gpkg", "clean_whole.gpkg", "--snap-grid", "0.1", "--overwrite"], d);
    let cleaned = first(&d.join("clean_stream.gpkg"));
    assert_same_layer(&cleaned, &first(&d.join("clean_whole.gpkg")));
    assert_eq!(cleaned.features.iter().map(|f| f.geometry.is_some()).collect::<Vec<_>>(), [false, true, false, true]);

    // Streamed vs whole-layer parity for buffer + error parity leaving no output.
    ok(&["buffer", "mixed.gpkg", "buf_stream.gpkg", "--distance", "0.25", "--quad-segs", "8"], d);
    ok(&["buffer", "mixed.gpkg", "buf_whole.gpkg", "--distance", "0.25", "--quad-segs", "8", "--overwrite"], d);
    assert_same_layer(&first(&d.join("buf_stream.gpkg")), &first(&d.join("buf_whole.gpkg")));

    let invalid_stream = run(&["buffer", "repair.gpkg", "buf_invalid.gpkg", "--distance", "0.25"], d);
    let invalid_whole = run(&["buffer", "repair.gpkg", "buf_invalid_whole.gpkg", "--distance", "0.25", "--overwrite"], d);
    assert!(!invalid_stream.status.success());
    assert!(!invalid_whole.status.success());
    assert_eq!(String::from_utf8_lossy(&invalid_stream.stderr), String::from_utf8_lossy(&invalid_whole.stderr));
    assert!(String::from_utf8_lossy(&invalid_stream.stderr).contains("feature 1 is invalid"));
    assert!(!d.join("buf_invalid.gpkg").exists());
    assert!(!d.join("buf_invalid_whole.gpkg").exists());

    let mut a = terrio::Layer::new("a");
    a.push(terrio::Feature { fid: 1, geometry: Some(terrio::Geometry::point(0., 0.)), attributes: vec![] });
    let mut b = a.clone();
    b.name = "b".into();
    terrio::write_vector(&[a, b], d.join("multi.gpkg").to_str().unwrap(), &Default::default()).unwrap();
    let bad = run(&["buffer", "multi.gpkg", "bad.gpkg", "--distance", "1", "--nln", "one"], d);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("single input layer"));
    assert!(!d.join("bad.gpkg").exists());

    // Multi-layer GeoPackage must still validate the destination before opening a sink.
    let remote = run(&["centroid", "multi.gpkg", "http://example.com/out.gpkg"], d);
    assert!(!remote.status.success());
    let remote_err = String::from_utf8_lossy(&remote.stderr);
    assert!(remote_err.contains("http://example.com/out.gpkg") || remote_err.contains("local"), "{remote_err}");

    // Existing hard-linked destination must survive a failed buffer command intact and still
    // succeed when the input is valid.
    #[cfg(unix)]
    {
        let keep = d.join("keep.geojson");
        let link = d.join("keep_link.geojson");
        let original = b"{\"type\":\"FeatureCollection\",\"features\":[]}\n";
        std::fs::write(&keep, original).unwrap();
        std::fs::hard_link(&keep, &link).unwrap();
        let failed = run(&["buffer", "repair.gpkg", "keep.geojson", "--distance", "0.25"], d);
        assert!(!failed.status.success());
        assert_eq!(std::fs::read(&keep).unwrap(), original);
        assert_eq!(std::fs::read(&link).unwrap(), original);

        ok(&["centroid", "mixed.gpkg", "keep.geojson"], d);
        assert_eq!(first(&keep).features.len(), 3);
    }
}

/// A Shapefile written into files that are hard links to the input's, all of them, its table alone
/// or one in the place of another, holds every feature: the input is read before it is overwritten.
#[test]
fn a_shapefile_hard_linked_to_the_input_keeps_every_feature() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let mut layer = terrio::Layer::new("lines");
    layer.schema.add_field(terrio::FieldDef::new("id", terrio::FieldType::Integer));
    // More than the buffers hold: the input is still being read when the output is opened.
    for i in 0..20_000u64 {
        let line = (0..12).map(|k| terrio::vector::Coord::xy(i as f64 + k as f64, (k % 3) as f64)).collect();
        let attributes = vec![terrio::FieldValue::Integer(i as i64)];
        layer.push(terrio::Feature { fid: i + 1, geometry: Some(terrio::Geometry::LineString(line)), attributes });
    }
    let content = |p: &std::path::Path| first(p).features.into_iter().map(|f| (f.geometry, f.attributes)).collect::<Vec<_>>();
    for command in ["clean", "make-valid", "convert"] {
        let links = [&[("shp", "shp"), ("shx", "shx"), ("dbf", "dbf")][..], &[("dbf", "dbf")], &[("shp", "dbf")], &[("dbf", "prj")]];
        for (k, linked) in links.into_iter().enumerate() {
            let work = d.join(format!("{command}-{k}"));
            std::fs::create_dir(&work).unwrap();
            terrio::write_vector(std::slice::from_ref(&layer), work.join("in.shp").to_str().unwrap(), &Default::default()).unwrap();
            let expected = content(&work.join("in.shp"));
            assert_eq!(expected.len(), 20_000);
            for (from, to) in linked {
                std::fs::hard_link(work.join(format!("in.{from}")), work.join(format!("out.{to}"))).unwrap();
            }
            ok(&[command, "in.shp", "out.shp"], &work);
            assert!(content(&work.join("out.shp")) == expected, "{command}, {linked:?} linked");
        }
    }
}

#[test]
fn streamed_is_valid_matches_whole_layer_and_handles_field_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    let mut layer = terrio::Layer::new("polys");
    layer.geom_type = Some(terrio::GeometryType::Polygon);
    terrio::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut layer);
    layer.schema.add_field(terrio::FieldDef::new("is_valid", terrio::FieldType::Text));
    layer.schema.add_field(terrio::FieldDef::new("valid_reason", terrio::FieldType::Integer));
    layer.push(terrio::Feature {
        fid: 1,
        geometry: Some(terrio::Geometry::Polygon {
            exterior: terrio::vector::Ring(vec![
                terrio::vector::Coord::xyz(0., 0., 5.),
                terrio::vector::Coord::xyz(2., 0., 5.),
                terrio::vector::Coord::xyz(2., 2., 5.),
                terrio::vector::Coord::xyz(0., 2., 5.),
                terrio::vector::Coord::xyz(0., 0., 5.),
            ]),
            interiors: vec![],
        }),
        attributes: vec![terrio::FieldValue::Text("keep".into()), terrio::FieldValue::Integer(10)],
    });
    layer.push(terrio::Feature {
        fid: 2,
        geometry: Some(terrio::Geometry::Polygon {
            exterior: terrio::vector::Ring(vec![
                terrio::vector::Coord::xy(0., 0.),
                terrio::vector::Coord::xy(2., 2.),
                terrio::vector::Coord::xy(0., 2.),
                terrio::vector::Coord::xy(2., 0.),
                terrio::vector::Coord::xy(0., 0.),
            ]),
            interiors: vec![],
        }),
        attributes: vec![terrio::FieldValue::Text("bowtie".into()), terrio::FieldValue::Integer(20)],
    });
    layer.push(terrio::Feature {
        fid: 3,
        geometry: Some(terrio::Geometry::Polygon { exterior: terrio::vector::Ring(vec![]), interiors: vec![] }),
        attributes: vec![terrio::FieldValue::Text("empty".into()), terrio::FieldValue::Integer(30)],
    });
    layer.push(terrio::Feature {
        fid: 4,
        geometry: None,
        attributes: vec![terrio::FieldValue::Text("null".into()), terrio::FieldValue::Integer(40)],
    });
    terrio::write_vector(&[layer], d.join("in.gpkg").to_str().unwrap(), &Default::default()).unwrap();

    ok(&["is-valid", "in.gpkg", "v_stream.gpkg"], d);
    ok(&["is-valid", "in.gpkg", "v_whole.gpkg", "--overwrite"], d);
    let s = first(&d.join("v_stream.gpkg"));
    let w = first(&d.join("v_whole.gpkg"));
    assert_eq!(s.geom_type, w.geom_type);
    assert_eq!(s.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())), w.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())));
    assert_eq!(s.crs.as_ref().and_then(|c| c.epsg), Some(4326));
    assert_eq!(
        s.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
        vec![
            ("is_valid".into(), terrio::FieldType::Text),
            ("valid_reason".into(), terrio::FieldType::Integer),
            ("is_valid_2".into(), terrio::FieldType::Boolean),
            ("valid_reason_2".into(), terrio::FieldType::Text),
        ]
    );
    assert_eq!(
        w.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
        s.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>()
    );
    assert_eq!(s.features.len(), w.features.len());
    for (a, b) in s.features.iter().zip(&w.features) {
        assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
    }

    // GeoJSON -> GPKG also streams cleanly.
    ok(&["convert", "in.gpkg", "in.geojson"], d);
    ok(&["is-valid", "in.geojson", "v_geojson.gpkg"], d);
    let g = first(&d.join("v_geojson.gpkg"));
    assert_eq!(g.features.len(), 4);
    assert_eq!(g.features[0].attributes[2], terrio::FieldValue::Boolean(true));
    assert_eq!(g.features[1].attributes[2], terrio::FieldValue::Boolean(false));
    assert_eq!(g.features[3].attributes[2], terrio::FieldValue::Null);

    // Empty layer keeps CRS, geometry type and appended validity fields in streamed mode.
    let mut empty = terrio::Layer::new("empty_polys");
    empty.geom_type = Some(terrio::GeometryType::Polygon);
    terrio::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut empty);
    empty.schema.add_field(terrio::FieldDef::new("name", terrio::FieldType::Text));
    terrio::write_vector(&[empty], d.join("empty.gpkg").to_str().unwrap(), &Default::default()).unwrap();
    ok(&["is-valid", "empty.gpkg", "empty_stream.gpkg"], d);
    ok(&["is-valid", "empty.gpkg", "empty_whole.gpkg", "--overwrite"], d);
    let es = first(&d.join("empty_stream.gpkg"));
    let ew = first(&d.join("empty_whole.gpkg"));
    assert_eq!(es.features.len(), 0);
    assert_eq!(es.geom_type, ew.geom_type);
    assert_eq!(es.crs.as_ref().and_then(|c| c.epsg), Some(4326));
    assert_eq!(
        es.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
        vec![
            ("name".into(), terrio::FieldType::Text),
            ("is_valid".into(), terrio::FieldType::Boolean),
            ("valid_reason".into(), terrio::FieldType::Text),
        ]
    );
    assert_eq!(
        ew.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
        es.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>()
    );
}

#[test]
fn streamed_singlepart_and_vertices_match_whole_layer_across_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    let mut layer = terrio::Layer::new("multi");
    layer.geom_type = Some(terrio::GeometryType::MultiPolygon);
    terrio::crs::SpatialRef::from_epsg(4326).unwrap().apply_to_layer(&mut layer);
    layer.schema.add_field(terrio::FieldDef::new("source_fid", terrio::FieldType::Integer));
    layer.schema.add_field(terrio::FieldDef::new("vertex_index", terrio::FieldType::Text));
    layer.push(terrio::Feature {
        fid: 1,
        geometry: Some(terrio::Geometry::MultiPolygon(vec![
            (
                terrio::vector::Ring(vec![
                    terrio::vector::Coord::xyz(0., 0., 1.),
                    terrio::vector::Coord::xyz(2., 0., 1.),
                    terrio::vector::Coord::xyz(2., 2., 1.),
                    terrio::vector::Coord::xyz(0., 2., 1.),
                    terrio::vector::Coord::xyz(0., 0., 1.),
                ]),
                vec![],
            ),
            (
                terrio::vector::Ring(vec![
                    terrio::vector::Coord::xyz(4., 0., 2.),
                    terrio::vector::Coord::xyz(5., 0., 2.),
                    terrio::vector::Coord::xyz(5., 1., 2.),
                    terrio::vector::Coord::xyz(4., 1., 2.),
                    terrio::vector::Coord::xyz(4., 0., 2.),
                ]),
                vec![],
            ),
        ])),
        attributes: vec![terrio::FieldValue::Integer(101), terrio::FieldValue::Text("a".into())],
    });
    layer.push(terrio::Feature {
        fid: 2,
        geometry: Some(terrio::Geometry::MultiPolygon(vec![])),
        attributes: vec![terrio::FieldValue::Integer(102), terrio::FieldValue::Text("b".into())],
    });
    layer.push(terrio::Feature {
        fid: 3,
        geometry: None,
        attributes: vec![terrio::FieldValue::Integer(103), terrio::FieldValue::Text("c".into())],
    });
    layer.push(terrio::Feature {
        fid: 4,
        geometry: Some(terrio::Geometry::MultiPolygon(vec![(
            terrio::vector::Ring(vec![
                terrio::vector::Coord::xyz(6., 0., 3.),
                terrio::vector::Coord::xyz(7., 0., 3.),
                terrio::vector::Coord::xyz(7., 1., 3.),
                terrio::vector::Coord::xyz(6., 1., 3.),
                terrio::vector::Coord::xyz(6., 0., 3.),
            ]),
            vec![],
        )])),
        attributes: vec![terrio::FieldValue::Integer(104), terrio::FieldValue::Text("d".into())],
    });
    terrio::write_vector(&[layer], d.join("in.gpkg").to_str().unwrap(), &Default::default()).unwrap();

    for (cmd, op) in
        [("singlepart", terrio::ops::vector_geom::GeometryOp::Singlepart), ("vertices", terrio::ops::vector_geom::GeometryOp::Vertices)]
    {
        ok(&[cmd, "in.gpkg", &format!("{cmd}_stream.gpkg")], d);
        ok(&[cmd, "in.gpkg", &format!("{cmd}_whole.gpkg"), "--overwrite"], d);
        let s = first(&d.join(format!("{cmd}_stream.gpkg")));
        let w = first(&d.join(format!("{cmd}_whole.gpkg")));
        assert_eq!(s.geom_type, w.geom_type);
        assert_eq!(
            s.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
            w.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>()
        );
        assert_eq!(s.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())), w.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())));
        assert_eq!(s.features.len(), w.features.len());
        for (a, b) in s.features.iter().zip(&w.features) {
            assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
        }

        // Exercise actual chunk boundaries through `stream::convert` (chunk_size = 1).
        for ext in ["gpkg", "geojson"] {
            let chunked = d.join(format!("{cmd}_chunk1.{ext}"));
            let whole_ext = d.join(format!("{cmd}_whole_cmp.{ext}"));
            ok(&[cmd, "in.gpkg", whole_ext.file_name().unwrap().to_str().unwrap(), "--append"], d);
            let opts = terrio::stream::ConvertOptions {
                chunk_size: 1,
                translate: terrio::ops::vector_filter::VectorTranslateOptions {
                    geometry_op: Some(op.clone()),
                    strict_geometry_op: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            terrio::stream::convert(d.join("in.gpkg").to_str().unwrap(), chunked.to_str().unwrap(), &opts).unwrap();
            let c = first(&chunked);
            let we = first(&whole_ext);
            assert_eq!(c.geom_type, we.geom_type);
            assert_eq!(c.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())), we.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())));
            assert_eq!(
                c.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>(),
                we.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>()
            );
            assert_eq!(c.features.len(), we.features.len());
            for (a, b) in c.features.iter().zip(&we.features) {
                assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
            }
        }
    }

    // MultiCurve falls back cleanly to infer uniform single-part curve type.
    let mut mc = terrio::Layer::new("curves");
    mc.geom_type = Some(terrio::GeometryType::MultiCurve);
    mc.push(terrio::Feature {
        fid: 1,
        geometry: Some(terrio::Geometry::MultiCurve(vec![terrio::vector::Curve::CircularString(vec![
            terrio::vector::Coord::xy(0., 0.),
            terrio::vector::Coord::xy(1., 1.),
            terrio::vector::Coord::xy(2., 0.),
        ])])),
        attributes: vec![],
    });
    terrio::write_vector(&[mc], d.join("mc.gpkg").to_str().unwrap(), &Default::default()).unwrap();
    ok(&["singlepart", "mc.gpkg", "mc_out.gpkg"], d);
    assert_eq!(first(&d.join("mc_out.gpkg")).geom_type, Some(terrio::GeometryType::CircularString));
}

#[test]
fn rasterize_cli_streams_and_matches_like_and_background() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    let mut l1 = terrio::Layer::new("first");
    l1.schema.add_field(terrio::FieldDef::new("v", terrio::FieldType::Integer));
    l1.push(terrio::Feature {
        fid: 1,
        geometry: Some(terrio::Geometry::line_string(vec![terrio::vector::Coord::xy(0.5, 0.5), terrio::vector::Coord::xy(3.5, 3.5)])),
        attributes: vec![terrio::FieldValue::Integer(7)],
    });
    let mut l2 = terrio::Layer::new("second");
    l2.push(terrio::Feature { fid: 1, geometry: Some(terrio::Geometry::point(1.5, 1.5)), attributes: vec![] });
    terrio::write_vector(&[l1.clone()], d.join("one.geojson").to_str().unwrap(), &Default::default()).unwrap();
    terrio::write_vector(&[l1, l2], d.join("two.gpkg").to_str().unwrap(), &Default::default()).unwrap();

    // Multi-layer dataset without --layer or --sql reports the layer selection error.
    let err = run(&["rasterize", "two.gpkg", "err.tif", "--burn", "1", "--ts", "4", "4"], d);
    assert!(!err.status.success());
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(stderr.contains("the dataset has 2 layers: choose with --layer or --sql"), "{stderr}");

    ok(&["rasterize", "two.gpkg", "base.tif", "-l", "first", "-a", "v", "--ts", "4", "4", "--te", "0", "0", "4", "4"], d);
    ok(&["rasterize", "one.geojson", "like.tif", "--like", "base.tif", "--burn", "3"], d);
    ok(&["rasterize", "two.gpkg", "bg.tif", "-l", "second", "--background", "base.tif", "--burn", "10", "--add"], d);

    let base = terrio::open_raster(d.join("base.tif").to_str().unwrap()).unwrap();
    let like = terrio::open_raster(d.join("like.tif").to_str().unwrap()).unwrap();
    let bg = terrio::open_raster(d.join("bg.tif").to_str().unwrap()).unwrap();
    assert_eq!(like.geo_transform(), base.geo_transform());
    assert_eq!(bg.raster.band_to_vec_f64(0)[9], base.raster.band_to_vec_f64(0)[9] + 10.0);
}

/// Between GeoParquet files, `sort` writes the features in the order of the sort of the whole layer, and
/// the columns keep their types; also in place and with `--append`.
#[test]
fn a_sort_between_geoparquet_files_keeps_the_types_of_the_columns() {
    use terrio::ops::vector_geom::{SortMethod, sort};
    use terrio::ops::vector_schema::{OgrFieldType, OgrType};
    use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry};
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let file = |name: &str| d.join(name).to_str().unwrap().to_string();
    let read = |name: &str| terrio::open_vector(&file(name), &Default::default()).unwrap();
    let mut layer = terrio::Layer::new("in").with_epsg(4326);
    layer.schema.add_field(FieldDef::new("n", FieldType::Integer));
    layer.schema.add_field(FieldDef::new("values", FieldType::Json));
    for i in 0..500u64 {
        let point = format!("POINT ({} {})", i * 37 % 50, i * 61 % 20);
        let geometry = (i % 25 != 3).then(|| Geometry::from_wkt(&point).unwrap());
        let values = if i % 7 == 1 { FieldValue::Null } else { FieldValue::Text(format!("[{i}.5,{i}.25]")) };
        layer.push(Feature { fid: i + 1, geometry, attributes: vec![FieldValue::Integer(i as i64), values] });
    }
    let mut options = terrio::VectorWriteOptions::default();
    options.parquet.list_types.insert("values".into(), OgrType::new(OgrFieldType::RealList));
    terrio::write_vector(&[layer], &file("in.parquet"), &options).unwrap();
    let source = read("in.parquet");
    let rows = |l: &terrio::Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
    for (name, method) in [("hilbert", SortMethod::Hilbert), ("strtree", SortMethod::StrTree)] {
        let sorted = rows(&sort(&source.layers[0], method));
        assert_ne!(sorted, rows(&source.layers[0]));
        std::fs::copy(d.join("in.parquet"), d.join("same.parquet")).unwrap();
        for args in [["in.parquet", "out.parquet", "--overwrite"], ["same.parquet", "same.parquet", "--overwrite"]] {
            ok(&[&["sort"], &args[..], &["--method", name]].concat(), d);
            let got = read(args[1]);
            assert_eq!(rows(&got.layers[0]), sorted, "{name} {args:?}");
            assert_eq!(got.list_types.values().next(), source.list_types.values().next(), "{name} {args:?}");
        }
        ok(&["sort", "in.parquet", "out.parquet", "--append", "--method", name], d);
        let got = read("out.parquet");
        assert_eq!(rows(&got.layers[0]), [&sorted[..], &sorted[..]].concat(), "{name}");
        assert_eq!(got.list_types.len(), 1, "{name}");
    }
}

/// Issue 2482: a transformer option that `warp` does not read was ignored, a misspelt safeguard too.
#[test]
fn warp_refuses_transformer_options_it_does_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("dem.asc"), "ncols 3\nnrows 3\nxllcorner 10\nyllcorner 45\ncellsize 1\n1 2 3\n4 5 6\n7 8 9\n").unwrap();
    let warp = |to: &str| run(&["warp", "dem.asc", "out.tif", "--s-srs", "EPSG:4326", "--t-srs", "EPSG:3857", "--to", to], d);
    for to in ["COORDINATE_OPERATION=+proj=noop", "ONLYBEST=YES", "NOT_AN_OPTION=1"] {
        let output = warp(to);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains("unsupported transformer option"), "{to}: {stderr}");
        assert!(!d.join("out.tif").exists(), "{to}");
    }
    for to in ["only_best=YES", "ALLOW_BALLPARK=NO", "method=geotransform", "RPC_HEIGHT=100"] {
        let output = warp(to);
        assert!(output.status.success(), "{to}: {}", String::from_utf8_lossy(&output.stderr));
    }
}

/// A misspelt `METHOD`, or one the source has no georeferencing for, was ignored, and so were the GCP
/// methods.
#[test]
fn warp_method_picks_the_georeferencing_of_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("dem.asc"), "ncols 3\nnrows 3\nxllcorner 10\nyllcorner 45\ncellsize 1\n1 2 3\n4 5 6\n7 8 9\n").unwrap();
    // Five GCPs no affine transformation fits.
    let points =
        [(0.0, 0.0, 10.0, 45.0), (60.0, 0.0, 10.6, 45.02), (60.0, 50.0, 10.62, 44.5), (0.0, 50.0, 9.98, 44.51), (30.0, 25.0, 10.33, 44.77)];
    let config = terrio::raster::RasterConfig {
        cols: 60,
        rows: 50,
        bands: 1,
        data_type: terrio::DataType::F32,
        crs: terrio::raster::CrsInfo::from_epsg(4326),
        ..Default::default()
    };
    let raster = terrio::raster::Raster::from_data(config, (0..3000).map(f64::from).collect()).unwrap();
    let options = terrio::RasterWriteOptions {
        gcps: points.map(|(pixel, line, x, y)| terrio::Gcp { pixel, line, x, y, ..Default::default() }).to_vec(),
        ..Default::default()
    };
    terrio::write_raster_dataset(&terrio::RasterDataset::new(raster, false), d.join("gcp.tif").to_str().unwrap(), &options).unwrap();
    let warp = |input: &str, out: &str, options: &[&str]| {
        run(&[&["warp", input, out, "--s-srs", "EPSG:4326", "--t-srs", "EPSG:3857"], options].concat(), d)
    };
    let refused = |input: &str, options: &[&str], message: &str| {
        let output = warp(input, "refused.tif", options);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && stderr.contains(message), "{input} {options:?}: {stderr}");
        assert!(!d.join("refused.tif").exists(), "{input} {options:?}");
    };
    refused("dem.asc", &["--to", "METHOD=RPCC"], "unsupported METHOD 'RPCC' (supported: GEOTRANSFORM, ");
    refused("dem.asc", &["--to", "SRC_METHOD=NO_GEOTRANSFORM"], "unsupported METHOD");
    refused("dem.asc", &["--to", "METHOD=GCP_TPS"], "has no GCPs");
    refused("gcp.tif", &["--to", "METHOD=GEOTRANSFORM"], "has no geotransform");
    refused("gcp.tif", &["--tps", "--to", "METHOD=GCP_POLYNOMIAL"], "excludes");
    // Every source is placed by its own geotransform.
    let two = |second: &str| {
        run(&["warp", "dem.asc", second, "two.tif", "--s-srs", "EPSG:4326", "--t-srs", "EPSG:4326", "--to", "METHOD=GEOTRANSFORM"], d)
    };
    assert!(String::from_utf8_lossy(&two("gcp.tif").stderr).contains("gcp.tif has no geotransform") && !d.join("two.tif").exists());
    std::fs::write(d.join("east.asc"), "ncols 3\nnrows 3\nxllcorner 13\nyllcorner 45\ncellsize 1\n1 2 3\n4 5 6\n7 8 9\n").unwrap();
    assert!(two("east.asc").status.success());
    assert_eq!(terrio::open_raster(d.join("two.tif").to_str().unwrap()).unwrap().raster.cols, 6);

    let warped = |out: &str, options: &[&str]| {
        let output = warp("gcp.tif", out, options);
        assert!(output.status.success(), "{options:?}: {}", String::from_utf8_lossy(&output.stderr));
        let ds = terrio::open_raster(d.join(out).to_str().unwrap()).unwrap();
        format!("{:?} {:?}", ds.geo_transform(), ds.raster.data)
    };
    let default = warped("default.tif", &[]);
    let tps = warped("tps.tif", &["--to", "METHOD=GCP_TPS"]);
    assert!(tps == warped("flag.tif", &["--tps"]) && tps != default);
    // GDAL's choice for 5 GCPs is the homography.
    assert!(default == warped("homography.tif", &["--to", "METHOD=GCP_HOMOGRAPHY"]));
    assert!(default != warped("polynomial.tif", &["--to", "METHOD=GCP_POLYNOMIAL"]));
}
