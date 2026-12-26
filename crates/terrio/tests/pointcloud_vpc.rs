// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Virtual point clouds, as `pdal_wrench build_vpc` writes them.

use serde_json::{Value, json};
use terrio::crs::SpatialRef;
use terrio::pointcloud::{self, Dimension, PointCloud, Values};

#[path = "common/pointcloud.rs"]
mod common;

fn write(cloud: &PointCloud, path: &std::path::Path) -> String {
    let path = path.to_str().unwrap().to_string();
    pointcloud::write_points(cloud, &path, &Default::default()).unwrap();
    path
}

fn read(path: &str) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn vpc_links_each_tile_with_its_header_footprint_and_crs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("tiles")).unwrap();
    write(&common::cloud(100, 1), &dir.path().join("tiles/a.laz"));
    write(&common::cloud(50, 2), &dir.path().join("tiles/b.las"));
    let output = dir.path().join("index.vpc");
    let output = output.to_str().unwrap();
    let folder = dir.path().join("tiles").to_str().unwrap().to_string();

    assert_eq!(pointcloud::build_vpc(&[folder], output).unwrap(), 2);

    let vpc = read(output);
    assert_eq!(vpc["type"], "FeatureCollection");
    let a = &vpc["features"][0];
    assert_eq!(a["id"], "a");
    assert_eq!(a["assets"]["data"]["href"], "./tiles/a.laz");
    assert_eq!(a["properties"]["pc:count"], 100);
    assert!(a["properties"]["proj:wkt2"].as_str().unwrap().contains("UTM zone 17N"));
    assert_eq!(a["properties"]["proj:projjson"]["type"], "ProjectedCRS");
    assert_eq!(a["properties"]["proj:projjson"]["id"]["code"], 32617);
    // The native extent is the header's, the footprint its WGS 84 equivalent.
    let h = pointcloud::open_points(dir.path().join("tiles/a.laz").to_str().unwrap()).unwrap().header().clone();
    assert_eq!(a["properties"]["proj:bbox"], json!([h.min[0], h.min[1], h.min[2], h.max[0], h.max[1], h.max[2]]));
    let lon = a["bbox"][0].as_f64().unwrap();
    let lat = a["bbox"][1].as_f64().unwrap();
    assert!((-82.0..-80.0).contains(&lon) && (36.0..37.0).contains(&lat), "{lon} {lat}");
    // PDAL's names and order, with the overlap flag it lists for every LAS point format.
    let names: Vec<_> = a["properties"]["pc:schemas"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names[..4], ["X", "Y", "Z", "Intensity"]);
    assert!(names.contains(&"Overlap") && names.contains(&"ScanAngleRank"), "{names:?}");
}

#[test]
fn vpc_refuses_tiles_without_a_shared_crs() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let mut other = common::cloud(10, 2);
    other.assign_crs(SpatialRef::from_epsg(32616).unwrap());
    let b = write(&other, &dir.path().join("b.las"));
    other.assign_crs(SpatialRef::default());
    let none = write(&other, &dir.path().join("none.las"));
    let output = dir.path().join("index.vpc");
    let output = output.to_str().unwrap();

    let error = pointcloud::build_vpc(&[a.clone(), b], output).unwrap_err().to_string();
    assert!(error.contains("different CRSs"), "{error}");
    let error = pointcloud::build_vpc(&[none], output).unwrap_err().to_string();
    assert!(error.contains("no CRS"), "{error}");
    let error = pointcloud::build_vpc(&[a], "index.json").unwrap_err().to_string();
    assert!(error.contains(".vpc"), "{error}");
    assert!(!std::path::Path::new(output).exists());
}

#[test]
fn vpc_links_start_with_a_dot_when_the_tiles_are_outside_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["tiles", "index"] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
    }
    let tile = write(&common::cloud(10, 1), &dir.path().join("tiles/a.laz"));
    let output = dir.path().join("index/a.vpc");
    let output = output.to_str().unwrap();

    pointcloud::build_vpc(&[tile], output).unwrap();

    // QGIS resolves only the relative links that start with `./`.
    assert_eq!(read(output)["features"][0]["assets"]["data"]["href"], "./../tiles/a.laz");
}

#[test]
fn vpc_redacts_signed_url_credentials_in_error_messages() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("index.vpc");
    let output = output.to_str().unwrap();

    let signed = "http://user:secretpass@127.0.0.1:1/tile.copc.laz?sig=topsecret&token=xyz".to_string();
    let err = pointcloud::build_vpc(&[signed], output).unwrap_err().to_string();
    assert!(!err.contains("secretpass") && !err.contains("topsecret") && !err.contains("xyz"), "{err}");
    assert!(err.contains("?<redacted>"), "{err}");

    let signed_zip = "/vsizip//vsicurl/https://user:secretpass@example.com/a.zip?sig=topsecret/tile.las".to_string();
    let err = pointcloud::build_vpc(&[signed_zip], output).unwrap_err().to_string();
    assert!(!err.contains("secretpass") && !err.contains("topsecret"), "{err}");
    assert!(err.contains("?<redacted>"), "{err}");

    let signed_out = "https://user:secretpass@example.com/out.vpc?token=topsecret";
    let err = pointcloud::build_vpc(&[], signed_out).unwrap_err().to_string();
    assert!(!err.contains("secretpass") && !err.contains("topsecret"), "{err}");
    assert!(err.contains("?<redacted>"), "{err}");
}

#[test]
fn vpc_preserves_compound_crs_in_projjson() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 3);
    c.assign_crs(SpatialRef::parse("EPSG:6588+6360").unwrap());
    let tile = write(&c, &dir.path().join("compound.las"));
    let output = dir.path().join("index.vpc");
    let output = output.to_str().unwrap();

    assert_eq!(pointcloud::build_vpc(&[tile], output).unwrap(), 1);
    let props = &read(output)["features"][0]["properties"];
    assert_eq!(props["proj:projjson"]["type"], "CompoundCRS");
    assert_eq!(props["proj:projjson"]["components"][0]["id"]["code"], 6588);
    assert_eq!(props["proj:projjson"]["components"][1]["id"]["code"], 6360);
    assert!(props["proj:wkt2"].as_str().unwrap().contains("COMPD_CS"));
}

#[test]
fn vpc_preserves_custom_extra_dimension_names_and_scales() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 4);
    c.dimensions.push(Dimension::new("temperature", Values::U16(vec![200; 10])));
    let mut scaled = Dimension::new("scaled_temp", Values::U16(vec![200; 10]));
    scaled.scale = Some(0.01);
    c.dimensions.push(scaled);
    let mut offset_only = Dimension::new("offset_only", Values::I16(vec![5; 10]));
    offset_only.offset = Some(10.0);
    c.dimensions.push(offset_only);
    let mut unit = Dimension::new("unit_scaled", Values::U16(vec![1; 10]));
    unit.scale = Some(1.0);
    unit.offset = Some(0.0);
    c.dimensions.push(unit);

    let tile = write(&c, &dir.path().join("extra.las"));
    let output = dir.path().join("index.vpc");
    let output = output.to_str().unwrap();

    assert_eq!(pointcloud::build_vpc(&[tile], output).unwrap(), 1);
    let schemas = read(output)["features"][0]["properties"]["pc:schemas"].as_array().unwrap().clone();
    let find = |name: &str| schemas.iter().find(|d| d["name"] == name).cloned();
    assert!(find("Temperature").is_none(), "custom name should not be PascalCased: {schemas:?}");
    assert_eq!(find("temperature"), Some(json!({ "name": "temperature", "type": "unsigned", "size": 2 })));
    assert_eq!(find("scaled_temp"), Some(json!({ "name": "scaled_temp", "type": "floating", "size": 8 })));
    assert_eq!(find("offset_only"), Some(json!({ "name": "offset_only", "type": "floating", "size": 8 })));
    assert_eq!(find("unit_scaled"), Some(json!({ "name": "unit_scaled", "type": "unsigned", "size": 2 })));
}

/// A copy of `cloud` with its x and y moved by `dx` and `dy`.
fn shifted(cloud: &PointCloud, dx: f64, dy: f64) -> PointCloud {
    let mut c = cloud.clone();
    if let Values::F64(xs) = &mut c.dim_mut("x").unwrap().values {
        for x in xs {
            *x += dx;
        }
    }
    if let Values::F64(ys) = &mut c.dim_mut("y").unwrap().values {
        for y in ys {
            *y += dy;
        }
    }
    c
}

#[test]
fn vpc_reads_every_tile_whole() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(100, 1), &dir.path().join("a.laz"));
    let b = write(&common::cloud(50, 2), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc").to_str().unwrap().to_string();
    pointcloud::build_vpc(&[a.clone(), b.clone()], &vpc).unwrap();

    assert!(pointcloud::is_point_cloud_path(&vpc));
    let mut reader = pointcloud::open_points(&vpc).unwrap();
    assert_eq!(reader.format_name(), "VPC");
    let a_header = pointcloud::open_points(&a).unwrap().header().clone();
    let b_header = pointcloud::open_points(&b).unwrap().header().clone();
    let h = reader.header();
    assert_eq!(h.point_count, 150);
    let min = [a_header.min[0].min(b_header.min[0]), a_header.min[1].min(b_header.min[1]), a_header.min[2].min(b_header.min[2])];
    let max = [a_header.max[0].max(b_header.max[0]), a_header.max[1].max(b_header.max[1]), a_header.max[2].max(b_header.max[2])];
    assert_eq!(h.min, min);
    assert_eq!(h.max, max);
    assert_eq!(reader.crs().epsg, Some(32617));

    let whole = reader.read(&Default::default()).unwrap();
    let a_cloud = pointcloud::read_points(&a, &Default::default()).unwrap();
    let b_cloud = pointcloud::read_points(&b, &Default::default()).unwrap();
    assert_eq!(whole.len(), 150);
    // The whole has the first tile's dimensions (names and types).
    assert_eq!(whole.dimension_names(), a_cloud.dimension_names());
    let kinds = |c: &PointCloud| c.dimensions.iter().map(|d| std::mem::discriminant(&d.values)).collect::<Vec<_>>();
    assert_eq!(kinds(&whole), kinds(&a_cloud));
    let x = whole.coords("x").unwrap();
    assert_eq!(&x[..100], a_cloud.coords("x").unwrap());
    assert_eq!(&x[100..], b_cloud.coords("x").unwrap());
}

#[test]
fn vpc_read_opens_only_the_tiles_the_bounds_meet() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&shifted(&common::cloud(100, 1), 0.0, 0.0), &dir.path().join("a.laz"));
    let b = write(&shifted(&common::cloud(50, 2), 10_000.0, 0.0), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc").to_str().unwrap().to_string();
    pointcloud::build_vpc(&[a.clone(), b.clone()], &vpc).unwrap();

    let b_cloud = pointcloud::read_points(&b, &Default::default()).unwrap();
    let bx = b_cloud.coords("x").unwrap();
    let by = b_cloud.coords("y").unwrap();
    let (x0, x1) = (bx.iter().copied().fold(f64::INFINITY, f64::min), bx.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    let (y0, y1) = (by.iter().copied().fold(f64::INFINITY, f64::min), by.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    let options = pointcloud::PointReadOptions {
        filter: pointcloud::PointFilter { bounds: Some([x0 - 1.0, y0 - 1.0, x1 + 1.0, y1 + 1.0]), ..Default::default() },
        ..Default::default()
    };
    let mut reader = pointcloud::open_points(&vpc).unwrap();
    let read = reader.read(&options).unwrap();
    assert_eq!(read.len(), 50);
    assert_eq!(read.coords("x").unwrap(), bx);
    assert_eq!(read.coords("y").unwrap(), by);
}

#[test]
fn vpc_read_refuses_tiles_with_different_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let mut extra = common::cloud(10, 2);
    extra.dimensions.push(Dimension::new("temperature", Values::U16(vec![200; 10])));
    let b = write(&extra, &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc").to_str().unwrap().to_string();
    pointcloud::build_vpc(&[a, b], &vpc).unwrap();

    let error = pointcloud::open_points(&vpc).unwrap().read(&Default::default()).unwrap_err().to_string();
    assert!(error.contains("dimensions"), "{error}");
}

#[test]
fn vpc_read_refuses_an_empty_feature_collection() {
    let dir = tempfile::tempdir().unwrap();
    let vpc = dir.path().join("index.vpc");
    std::fs::write(&vpc, br#"{"type":"FeatureCollection","features":[]}"#).unwrap();

    let error = pointcloud::open_points(vpc.to_str().unwrap()).unwrap_err().to_string();
    assert!(error.contains("no point clouds"), "{error}");
}

#[test]
fn vpc_read_never_opens_non_meeting_tiles_in_either_order() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&shifted(&common::cloud(100, 1), 0.0, 0.0), &dir.path().join("a.laz"));
    let b = write(&shifted(&common::cloud(50, 2), 10_000.0, 0.0), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc").to_str().unwrap().to_string();
    // Put the matching tile FIRST and the non-matching tile SECOND, then delete the non-matching tile.
    pointcloud::build_vpc(&[b.clone(), a.clone()], &vpc).unwrap();
    let b_cloud = pointcloud::read_points(&b, &Default::default()).unwrap();
    std::fs::remove_file(&a).unwrap();

    let bx = b_cloud.coords("x").unwrap();
    let by = b_cloud.coords("y").unwrap();
    let (x0, x1) = (bx.iter().copied().fold(f64::INFINITY, f64::min), bx.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    let (y0, y1) = (by.iter().copied().fold(f64::INFINITY, f64::min), by.iter().copied().fold(f64::NEG_INFINITY, f64::max));
    let options = pointcloud::PointReadOptions {
        filter: pointcloud::PointFilter { bounds: Some([x0 - 1.0, y0 - 1.0, x1 + 1.0, y1 + 1.0]), ..Default::default() },
        ..Default::default()
    };
    let read = pointcloud::open_points(&vpc).unwrap().read(&options).unwrap();
    assert_eq!(read.len(), 50);
    assert_eq!(read.coords("x").unwrap(), bx);
}

#[test]
fn vpc_read_thins_across_tiles_with_max_points() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&shifted(&common::cloud(100, 1), 0.0, 0.0), &dir.path().join("a.laz"));
    let b = write(&shifted(&common::cloud(100, 2), 10_000.0, 0.0), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc").to_str().unwrap().to_string();
    pointcloud::build_vpc(&[a, b], &vpc).unwrap();

    // 200 total points, max_points=25 -> stride=8 -> 25 kept points (indices 0, 8, 16, ..., 192).
    let options = pointcloud::PointReadOptions { max_points: Some(25), ..Default::default() };
    let mut reader = pointcloud::open_points(&vpc).unwrap();
    // Read in small chunks (17 points per chunk) to verify stride continuity across chunks and tiles.
    let mut total = 0usize;
    for chunk in reader.chunks(&options, 17).unwrap() {
        let c = chunk.unwrap();
        assert!(!c.is_empty());
        total += c.len();
    }
    assert_eq!(total, 25);
}

#[test]
fn vpc_read_accepts_projjson_object_without_wkt2() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    let mut doc = read(vpc.to_str().unwrap());
    doc["features"][0]["properties"].as_object_mut().unwrap().remove("proj:wkt2");
    assert!(doc["features"][0]["properties"]["proj:projjson"].is_object());
    std::fs::write(&vpc, serde_json::to_vec(&doc).unwrap()).unwrap();

    let reader = pointcloud::open_points(vpc.to_str().unwrap()).unwrap();
    assert_eq!(reader.crs().epsg, Some(32617));
}

#[test]
fn vpc_read_refuses_missing_pc_count() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    let mut doc = read(vpc.to_str().unwrap());
    doc["features"][0]["properties"].as_object_mut().unwrap().remove("pc:count");
    std::fs::write(&vpc, serde_json::to_vec(&doc).unwrap()).unwrap();

    let error = pointcloud::open_points(vpc.to_str().unwrap()).unwrap_err().to_string();
    assert!(error.contains("item 0") && error.contains("pc:count"), "{error}");
}

#[test]
fn vpc_read_refuses_nested_vpc_tile() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    let mut doc = read(vpc.to_str().unwrap());
    doc["features"][0]["assets"]["data"]["href"] = json!("./index.vpc");
    std::fs::write(&vpc, serde_json::to_vec(&doc).unwrap()).unwrap();

    let error = pointcloud::open_points(vpc.to_str().unwrap()).unwrap_err().to_string();
    assert!(error.contains("VPC"), "{error}");
}

#[test]
fn vpc_info_stats_matches_tile_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&shifted(&common::cloud(20, 1), 0.0, 0.0), &dir.path().join("a.laz"));
    let b = write(&shifted(&common::cloud(10, 2), 500.0, 0.0), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a, b], vpc.to_str().unwrap()).unwrap();

    let mut reader = pointcloud::open_points(vpc.to_str().unwrap()).unwrap();
    let info = pointcloud::info::point_cloud_info(&mut reader, true).unwrap();
    let stats = info.statistics.expect("statistics");
    let x_stat = stats.dimensions.iter().find(|d| d.name == "x").expect("x stats");
    assert!((x_stat.min - info.bounds[0]).abs() < 0.01, "{x_stat:?} vs {:?}", info.bounds);
    assert!((x_stat.max - info.bounds[3]).abs() < 0.01, "{x_stat:?} vs {:?}", info.bounds);
}

#[test]
fn vpc_convert_preserves_extra_dimension_types() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 1);
    c.dimensions.push(Dimension::new("temperature", Values::U16(vec![250; 10])));
    let a = write(&c, &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    let out = dir.path().join("out.las");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    pointcloud::convert(vpc.to_str().unwrap(), out.to_str().unwrap(), &Default::default()).unwrap();
    let converted = pointcloud::read_points(out.to_str().unwrap(), &Default::default()).unwrap();
    let temp = converted.dim("temperature").expect("temperature extra dim");
    assert!(matches!(temp.values, Values::U16(ref v) if v.len() == 10 && v.iter().all(|&x| x == 250)), "{temp:?}");
}

#[test]
fn vpc_read_2d_proj_geometry_not_excluded_by_z_range() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 1);
    if let Values::F64(zs) = &mut c.dim_mut("z").unwrap().values {
        zs.fill(150.0);
    }
    let a = write(&c, &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    // Strip proj:bbox and top-level bbox, and turn proj:geometry into a 2D polygon (no z coordinates).
    let mut doc = read(vpc.to_str().unwrap());
    doc["features"][0].as_object_mut().unwrap().remove("bbox");
    let props = doc["features"][0]["properties"].as_object_mut().unwrap();
    let b = props.remove("proj:bbox").unwrap();
    let (x0, y0, x1, y1) = (b[0].as_f64().unwrap(), b[1].as_f64().unwrap(), b[3].as_f64().unwrap(), b[4].as_f64().unwrap());
    props.insert("proj:geometry".into(), json!({ "type": "Polygon", "coordinates": [[[x0, y0], [x0, y1], [x1, y1], [x1, y0], [x0, y0]]] }));
    std::fs::write(&vpc, serde_json::to_vec(&doc).unwrap()).unwrap();

    let mut reader = pointcloud::open_points(vpc.to_str().unwrap()).unwrap();
    assert!(reader.header().min.iter().all(|v| v.is_finite()) && reader.header().max.iter().all(|v| v.is_finite()));
    let options = pointcloud::PointReadOptions {
        filter: pointcloud::PointFilter { z_range: Some((100.0, 200.0)), ..Default::default() },
        ..Default::default()
    };
    let read = reader.read(&options).unwrap();
    assert_eq!(read.len(), 10);
}

#[test]
fn vpc_read_refuses_tile_with_different_crs() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let mut other = common::cloud(10, 2);
    other.crs = terrio::crs::SpatialRef::from_epsg(32618).unwrap();
    write(&other, &dir.path().join("b.las"));

    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();
    let mut doc = read(vpc.to_str().unwrap());
    let mut second = doc["features"][0].clone();
    second["id"] = json!("b");
    second["assets"]["data"]["href"] = json!("./b.las");
    doc["features"].as_array_mut().unwrap().push(second);
    std::fs::write(&vpc, serde_json::to_vec(&doc).unwrap()).unwrap();

    let error = pointcloud::open_points(vpc.to_str().unwrap()).unwrap().read(&Default::default()).unwrap_err();
    assert!(matches!(error, terrio::Error::Crs(_)), "{error:?}");
    let msg = error.to_string();
    assert!(msg.contains("b.las") && msg.contains("CRS"), "{msg}");
}

#[test]
fn vpc_reads_compound_crs_and_reports_vertical_crs_in_stats() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 1);
    c.assign_crs(SpatialRef::parse("EPSG:32617+5703").unwrap());
    let a = write(&c, &dir.path().join("a.las"));
    let b = write(&shifted(&c, 500.0, 0.0), &dir.path().join("b.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a, b], vpc.to_str().unwrap()).unwrap();

    let mut reader = pointcloud::open_points(vpc.to_str().unwrap()).unwrap();
    let info = pointcloud::info::point_cloud_info(&mut reader, true).unwrap();
    assert_eq!(info.vertical_epsg, Some(5703));
    let cloud = reader.read(&Default::default()).unwrap();
    assert_eq!(cloud.len(), 20);
}

#[test]
fn vpc_read_refuses_mismatched_extra_dimension_scale() {
    let dir = tempfile::tempdir().unwrap();
    let mut c1 = common::cloud(10, 1);
    let mut d1 = Dimension::new("temperature", Values::U16(vec![100; 10]));
    d1.scale = Some(0.1);
    c1.dimensions.push(d1);
    let a = write(&c1, &dir.path().join("a.las"));

    let mut c2 = common::cloud(10, 2);
    let mut d2 = Dimension::new("temperature", Values::U16(vec![100; 10]));
    d2.scale = Some(0.2);
    c2.dimensions.push(d2);
    let b = write(&c2, &dir.path().join("b.las"));

    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a, b], vpc.to_str().unwrap()).unwrap();
    let error = pointcloud::open_points(vpc.to_str().unwrap()).unwrap().read(&Default::default()).unwrap_err().to_string();
    assert!(error.contains("b.las") && error.contains("scale"), "{error}");
}

#[test]
fn vpc_template_adopts_first_tile_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = common::cloud(10, 1);
    let mut d = Dimension::new("temperature", Values::U16(vec![100; 10]));
    d.scale = Some(0.1);
    c.dimensions.push(d);
    let a = write(&c, &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();

    let mut reader = pointcloud::open_points(vpc.to_str().unwrap()).unwrap();
    let template = reader.template().unwrap();
    // Scaled extra dimension is advertised as f64 in pc:schemas, but template adopts tile's U16.
    let temp = template.dim("temperature").expect("temperature");
    assert!(matches!(temp.values, Values::U16(_)), "{temp:?}");
}

#[test]
fn vpc_refuses_zip_archive_member() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&common::cloud(10, 1), &dir.path().join("a.las"));
    let vpc = dir.path().join("index.vpc");
    pointcloud::build_vpc(&[a], vpc.to_str().unwrap()).unwrap();
    let zip_path = dir.path().join("bundle.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("index.vpc", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut zip, &std::fs::read(&vpc).unwrap()).unwrap();
        zip.finish().unwrap();
    }
    let member = format!("/vsizip/{}/index.vpc", zip_path.display());
    let error = pointcloud::open_points(&member).unwrap_err();
    assert!(matches!(error, terrio::Error::Unsupported(_)), "{error:?}");
}

#[cfg(unix)]
#[test]
fn vpc_resolves_symlinks_before_parent_components() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("other/sub")).unwrap();
    write(&common::cloud(10, 5), &dir.path().join("other/tile.las"));
    // Decoy at the lexical `link/..` path with a different point count.
    write(&common::cloud(50, 6), &dir.path().join("tile.las"));
    std::os::unix::fs::symlink(dir.path().join("other/sub"), dir.path().join("link")).unwrap();

    let tile = dir.path().join("link/../tile.las").to_str().unwrap().to_string();
    let output = dir.path().join("link/../out.vpc");
    let output_str = output.to_str().unwrap();

    assert_eq!(pointcloud::build_vpc(&[tile], output_str).unwrap(), 1);

    let real_out = dir.path().join("other/out.vpc");
    assert!(real_out.exists(), "output should be written to symlink-resolved parent");
    assert!(!dir.path().join("out.vpc").exists(), "output should not be written to lexical parent");
    let vpc = read(real_out.to_str().unwrap());
    assert_eq!(vpc["features"][0]["properties"]["pc:count"], 10);
    assert_eq!(vpc["features"][0]["assets"]["data"]["href"], "./tile.las");
}

#[test]
fn vpc_links_a_local_ept_path_relative_to_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("index")).unwrap();
    let ept = write(&common::cloud(100, 1), &dir.path().join("tiles/ept.json"));
    let folder = ept.strip_suffix("/ept.json").or_else(|| ept.strip_suffix("\\ept.json")).unwrap();
    let output = dir.path().join("index/a.vpc").to_str().unwrap().to_string();

    // By its folder or its `ept.json`.
    for input in [format!("ept://{folder}"), format!("ept://{ept}")] {
        pointcloud::build_vpc(&[input], &output).unwrap();
        assert_eq!(read(&output)["features"][0]["assets"]["data"]["href"], "./../tiles/ept.json");
        assert_eq!(pointcloud::read_points(&output, &Default::default()).unwrap().len(), 100);
    }
}
