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

#[test]
fn filter_range_preserves_tile_schema_and_info_stays_metadata_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = cloud(10, 0.0);
    c.dimensions.push(Dimension::new("scan_angle_rank", Values::I8(vec![12; 10])));
    c.dimensions.push(Dimension::new("temperature", Values::U16(vec![300; 10])));
    pointcloud::write_points(&c, dir.path().join("a.las").to_str().unwrap(), &Default::default()).unwrap();
    pointcloud::build_vpc(&[dir.path().join("a.las").to_str().unwrap().to_string()], dir.path().join("index.vpc").to_str().unwrap())
        .unwrap();

    // `filter range` adopts the tile's actual dimensions before creating the output writer.
    let out = run(dir.path(), &["filter", "range", "--limits", "Classification[2:2]", "index.vpc", "filtered.las"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let filtered = pointcloud::read_points(dir.path().join("filtered.las").to_str().unwrap(), &Default::default()).unwrap();
    assert_eq!(filtered.len(), 10);
    let temp = filtered.dim("temperature").expect("temperature");
    assert!(matches!(temp.values, Values::U16(ref v) if v.len() == 10 && v.iter().all(|&x| x == 300)), "{temp:?}");

    // `info --json` without `--stats` reads VPC metadata only without opening tiles.
    std::fs::remove_file(dir.path().join("a.las")).unwrap();
    let info = run(dir.path(), &["info", "--json", "index.vpc"]);
    assert!(info.status.success(), "{}", String::from_utf8_lossy(&info.stderr));
    let v: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(v["driver"], "VPC");
    assert_eq!(v["point_count"], 10);
}

#[test]
fn restricted_mcp_confines_vpc_tile_hrefs_to_vpc_directory() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    tiles(dir.path());
    let external_tile = outside.path().join("ext.las");
    pointcloud::write_points(&cloud(5, 0.0), external_tile.to_str().unwrap(), &Default::default()).unwrap();

    // Relative tiles inside the VPC's own directory still work in restricted MCP calls.
    let ok = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["convert", "index.vpc", "local.las"])
        .current_dir(dir.path())
        .env("TERRIO_MCP_TOOL", "1")
        .env_remove("TERRIO_UI_TOOL")
        .output()
        .unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));

    // Rewrite the VPC with an absolute tile href outside its folder.
    let vpc_path = dir.path().join("abs.vpc");
    let mut doc: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.path().join("index.vpc")).unwrap()).unwrap();
    doc["features"][0]["assets"]["data"]["href"] = serde_json::Value::String(external_tile.to_str().unwrap().to_string());
    std::fs::write(&vpc_path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let blocked = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["info", "--json", "abs.vpc"])
        .current_dir(dir.path())
        .env("TERRIO_MCP_TOOL", "1")
        .env_remove("TERRIO_UI_TOOL")
        .output()
        .unwrap();
    assert!(!blocked.status.success(), "expected restricted MCP call to refuse absolute VPC tile href");
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(stderr.contains("restricted"), "{stderr}");

    // Local UI sessions (TERRIO_UI_TOOL=1) are not restricted.
    let ui_ok = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["info", "--json", "abs.vpc"])
        .current_dir(dir.path())
        .env("TERRIO_MCP_TOOL", "1")
        .env("TERRIO_UI_TOOL", "1")
        .output()
        .unwrap();
    assert!(ui_ok.status.success(), "{}", String::from_utf8_lossy(&ui_ok.stderr));

    // A symlink inside the VPC folder pointing outside it is refused when opened in restricted MCP mode.
    #[cfg(unix)]
    {
        let link = dir.path().join("escape.las");
        std::os::unix::fs::symlink(&external_tile, &link).unwrap();
        let sym_vpc = dir.path().join("sym.vpc");
        let mut sym_doc = doc.clone();
        sym_doc["features"][0]["assets"]["data"]["href"] = serde_json::Value::String("./escape.las".to_string());
        std::fs::write(&sym_vpc, serde_json::to_vec(&sym_doc).unwrap()).unwrap();
        let sym_blocked = Command::new(env!("CARGO_BIN_EXE_terrio"))
            .args(["convert", "sym.vpc", "escaped.las"])
            .current_dir(dir.path())
            .env("TERRIO_MCP_TOOL", "1")
            .env_remove("TERRIO_UI_TOOL")
            .output()
            .unwrap();
        assert!(!sym_blocked.status.success(), "expected restricted MCP call to refuse escaping symlink tile");
        let sym_stderr = String::from_utf8_lossy(&sym_blocked.stderr);
        assert!(sym_stderr.contains("restricted"), "{sym_stderr}");
    }
}
