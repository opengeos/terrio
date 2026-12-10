// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Virtual point clouds, as `pdal_wrench build_vpc` writes them.

use serde_json::{Value, json};
use terrio::crs::SpatialRef;
use terrio::pointcloud::{self, PointCloud};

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
