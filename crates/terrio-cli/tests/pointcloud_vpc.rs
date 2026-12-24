//! A `.vpc` is read as one point cloud by the commands that read point clouds.
//! Written to match the behavior of:
//!   PDAL 2.10.2:
//!     readers.stac
//! No code is translated from these sources.

use std::process::Command;
use terrio::crs::SpatialRef;
use terrio::pointcloud::{self, Dimension, PointCloud, Values};

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(dir).output().unwrap()
}

/// Points over `dx`..`dx+n` in UTM 17N, classified ground.
fn cloud(n: usize, dx: f64) -> PointCloud {
    PointCloud::new(
        vec![
            Dimension::new("x", Values::F64((0..n).map(|i| dx + i as f64).collect())),
            Dimension::new("y", Values::F64((0..n).map(|i| 4_000_000.0 + i as f64).collect())),
            Dimension::new("z", Values::F64(vec![0.0; n])),
            Dimension::new("classification", Values::U8(vec![2; n])),
        ],
        SpatialRef::from_epsg(32617).unwrap(),
    )
}

/// Writes two tiles (`a.laz`, `b.las`) and their VPC (`index.vpc`) in `dir`.
fn tiles(dir: &std::path::Path) {
    pointcloud::write_points(&cloud(10, 0.0), dir.join("a.laz").to_str().unwrap(), &Default::default()).unwrap();
    pointcloud::write_points(&cloud(5, 1000.0), dir.join("b.las").to_str().unwrap(), &Default::default()).unwrap();
    pointcloud::build_vpc(
        &[dir.join("a.laz").to_str().unwrap().to_string(), dir.join("b.las").to_str().unwrap().to_string()],
        dir.join("index.vpc").to_str().unwrap(),
    )
    .unwrap();
}

#[test]
fn info_reports_a_vpc_as_one_point_cloud() {
    let dir = tempfile::tempdir().unwrap();
    tiles(dir.path());
    let out = run(dir.path(), &["info", "--json", "index.vpc"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["type"], "pointcloud");
    assert_eq!(v["driver"], "VPC");
    assert_eq!(v["point_count"], 15);
    assert_eq!(v["bounds"][0], 0.0);
    assert_eq!(v["bounds"][3], 1004.0);
}

#[test]
fn convert_reads_a_vpc_and_writes_one_cloud() {
    let dir = tempfile::tempdir().unwrap();
    tiles(dir.path());
    let out = run(dir.path(), &["convert", "index.vpc", "merged.las"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let merged = pointcloud::read_points(dir.path().join("merged.las").to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(merged.len(), 15);
    let x = merged.coords("x").unwrap();
    assert!((x[0] - 0.0).abs() < 0.01, "{x:?}");
    assert!((x[10] - 1000.0).abs() < 0.01, "{x:?}");
}

#[test]
fn convert_reads_a_vpc_with_bounds() {
    let dir = tempfile::tempdir().unwrap();
    tiles(dir.path());
    // A box around tile b's points (x 1000..1005, y 4000000..4000005), clear of tile a's.
    let out = run(dir.path(), &["convert", "index.vpc", "one.las", "--bounds", "999.5", "3999999.5", "1005.5", "4000005.5"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let one = pointcloud::read_points(dir.path().join("one.las").to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(one.len(), 5);
    let x = one.coords("x").unwrap();
    assert!(x.iter().all(|v| (1000.0..1005.0).contains(v)), "{x:?}");
}

#[test]
fn filter_merge_reads_a_vpc_and_a_tile() {
    let dir = tempfile::tempdir().unwrap();
    tiles(dir.path());
    let out = run(dir.path(), &["filter", "merge", "index.vpc", "a.laz", "merged.las"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let merged = pointcloud::read_points(dir.path().join("merged.las").to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(merged.len(), 25);
}
