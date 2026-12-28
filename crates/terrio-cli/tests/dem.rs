//! `terrio dem`'s memory budget through the real executable: taken where the output is written a
//! strip at a time, refused where it is not, as in Python.

use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str], dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(dir).output().unwrap()
}

/// A small DEM, `dem.tif`, and a color file, `colors.txt`, in `d`.
fn fixture(d: &Path) -> terrio::RasterDataset {
    let (w, h) = (20, 15);
    let values: Vec<f64> = (0..w * h).map(|i| ((i * 31 % 53) as f64) * 2.0).collect();
    let cfg = terrio::RasterConfig { cols: w, rows: h, data_type: terrio::DataType::F32, cell_size: 10., ..Default::default() };
    let mut r = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    r.raster.crs.epsg = Some(32611);
    terrio::write_raster_dataset(&r, d.join("dem.tif").to_str().unwrap(), &Default::default()).unwrap();
    std::fs::write(d.join("colors.txt"), "0 0 0 0\n100 255 255 255\n").unwrap();
    r
}

#[test]
fn max_memory_applies_to_strips_only() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let r = fixture(d);
    for args in [
        &["dem", "slope", "dem.tif", "slope.tif", "--max-memory", "1"][..],
        &["dem", "color-relief", "dem.tif", "colors.txt", "relief.tif", "--max-memory", "1"],
    ] {
        let out = run(args, d);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    for args in [
        &["dem", "slope", "dem.tif", "dem.tif", "--max-memory", "1"][..],
        &["dem", "color-relief", "dem.tif", "colors.txt", "dem.tif", "--max-memory", "1"],
        &["dem", "color-relief", "dem.tif", "colors.txt", "relief.vrt", "--max-memory", "1"],
    ] {
        let out = run(args, d);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(String::from_utf8_lossy(&out.stderr).contains("--max-memory does not apply"), "{args:?}");
    }
    // The input is unchanged by the refusals.
    assert_eq!(terrio::open_raster(d.join("dem.tif").to_str().unwrap()).unwrap().raster.data.to_f64_vec(), r.raster.data.to_f64_vec());
}

/// An output that is a hard link to the input is refused a budget under the CLI's flag name, and
/// the input is left unchanged.
#[cfg(unix)]
#[test]
fn max_memory_refusal_names_the_flag_for_hard_links() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let r = fixture(d);
    std::fs::hard_link(d.join("dem.tif"), d.join("link.tif")).unwrap();
    for args in [
        &["dem", "slope", "dem.tif", "link.tif", "--max-memory", "1"][..],
        &["dem", "color-relief", "dem.tif", "colors.txt", "link.tif", "--max-memory", "1"],
    ] {
        let out = run(args, d);
        assert!(!out.status.success(), "{args:?} succeeded");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--max-memory does not apply") && !stderr.contains("max_memory_mib"), "{args:?}: {stderr}");
    }
    assert_eq!(terrio::open_raster(d.join("dem.tif").to_str().unwrap()).unwrap().raster.data.to_f64_vec(), r.raster.data.to_f64_vec());
}

#[test]
fn color_relief_redacts_file_tokens_under_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fixture(d);
    std::fs::write(d.join("secret.txt"), "0 SECRET_TOKEN_ALPHA\n").unwrap();
    let normal = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["dem", "color-relief", "dem.tif", "secret.txt", "out1.tif"])
        .current_dir(d)
        .env_remove("TERRIO_MCP_TOOL")
        .output()
        .unwrap();
    assert!(!normal.status.success());
    assert!(String::from_utf8_lossy(&normal.stderr).contains("SECRET_TOKEN_ALPHA"));

    let mcp = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["dem", "color-relief", "dem.tif", "secret.txt", "out2.tif"])
        .current_dir(d)
        .env("TERRIO_MCP_TOOL", "1")
        .env_remove("TERRIO_UI_TOOL")
        .output()
        .unwrap();
    assert!(!mcp.status.success());
    let stderr = String::from_utf8_lossy(&mcp.stderr);
    assert!(stderr.contains("unknown color in color file"), "{stderr}");
    assert!(!stderr.contains("SECRET_TOKEN_ALPHA"), "MCP error leaked file token: {stderr}");

    // Percentage token is also redacted under MCP.
    std::fs::write(d.join("pct.txt"), "99999% 255 0 0\n").unwrap();
    let mcp_pct = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["dem", "color-relief", "dem.tif", "pct.txt", "out3.tif"])
        .current_dir(d)
        .env("TERRIO_MCP_TOOL", "1")
        .env_remove("TERRIO_UI_TOOL")
        .output()
        .unwrap();
    assert!(!mcp_pct.status.success());
    let stderr = String::from_utf8_lossy(&mcp_pct.stderr);
    assert!(stderr.contains("wrong value for a percentage in color file"), "{stderr}");
    assert!(!stderr.contains("99999%"), "MCP error leaked percentage token: {stderr}");
}

#[test]
fn vrt_commands_refuse_remote_outputs_before_opening_sources() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cases: &[(&[&str], &str)] = &[
        (
            &["mosaic", "missing.tif", "s3://bucket/dir/out.vrt"],
            "cannot write to 's3://bucket/dir/out.vrt': only local outputs are supported",
        ),
        (&["mosaic", "missing.tif", "s3://bucket/dir/.vrt"], "cannot write to 's3://bucket/dir/.vrt': only local outputs are supported"),
        (
            &["mosaic", "missing.tif", "https://user:FAKE-TOKEN@example.com/dir/out.vrt?sig=SECRET"],
            "cannot write to 'https://example.com/dir/out.vrt?<redacted>': only local outputs are supported",
        ),
        (
            &["dem", "color-relief", "missing.tif", "missing-colors.txt", "s3://bucket/dir/out.vrt"],
            "cannot write to 's3://bucket/dir/out.vrt': only local outputs are supported",
        ),
        (
            &["dem", "color-relief", "missing.tif", "missing-colors.txt", "https://user:FAKE-TOKEN@example.com/dir/out.vrt?sig=SECRET"],
            "cannot write to 'https://example.com/dir/out.vrt?<redacted>': only local outputs are supported",
        ),
        (
            &["pansharpen", "missing-pan.tif", "missing-rgb.tif", "s3://bucket/dir/out.vrt"],
            "cannot write to 's3://bucket/dir/out.vrt': only local outputs are supported",
        ),
        (
            &["pansharpen", "missing-pan.tif", "missing-rgb.tif", "https://user:FAKE-TOKEN@example.com/dir/out.vrt?sig=SECRET"],
            "cannot write to 'https://example.com/dir/out.vrt?<redacted>': only local outputs are supported",
        ),
        (
            &["pansharpen", "-f", " VRT ", "missing-pan.tif", "missing-rgb.tif", "s3://bucket/dir/out.bin"],
            "cannot write to 's3://bucket/dir/out.bin': only local outputs are supported",
        ),
        (
            &["warp", "--cutline", "missing-cutline.geojson", "missing.tif", "s3://bucket/dir/out.vrt"],
            "cannot write to 's3://bucket/dir/out.vrt': only local outputs are supported",
        ),
        (
            &["warp", "--cutline", "missing-cutline.geojson", "missing.tif", "https://user:FAKE-TOKEN@example.com/dir/out.vrt?sig=SECRET"],
            "cannot write to 'https://example.com/dir/out.vrt?<redacted>': only local outputs are supported",
        ),
        (
            &[
                "warp",
                "--cutline",
                "missing-cutline.geojson",
                "missing.tif",
                "https://user:FAKE-TOKEN@example.com/download?filename=out.vrt",
            ],
            "cannot write to 'https://example.com/download?<redacted>': only local outputs are supported",
        ),
    ];
    for (args, expected) in cases {
        let out = run(args, d);
        assert!(!out.status.success(), "{args:?} succeeded");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{args:?}: expected {expected:?}, got {stderr:?}");
        assert!(!stderr.contains("FAKE-TOKEN") && !stderr.contains("SECRET"), "{args:?}: leaked secret in {stderr:?}");
    }
}
