//! `raster-clip` and `warp -wo CUTLINE_ALL_TOUCHED=YES`. Expected values are from GDAL 3.13.3.
use std::path::Path;
use std::process::{Command, Output};
use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(dir).args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn write(dir: &Path, name: &str, cfg: RasterConfig, data: Vec<f64>) {
    let ds = RasterDataset::new(Raster::from_data(cfg, data).unwrap(), true);
    terrio::write_raster_dataset(&ds, dir.join(name).to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
}

/// 40x30 Byte raster of 10 m pixels on EPSG:32613 from (500000, 4440000), nodata 255; pixel
/// `(col, row)` holds `(row * 40 + col) % 200 + 1`.
fn utm_source(dir: &Path) {
    let cfg = RasterConfig {
        cols: 40,
        rows: 30,
        x_min: 500000.0,
        y_min: 4439700.0,
        cell_size: 10.0,
        cell_size_y: Some(10.0),
        nodata: 255.0,
        data_type: DataType::U8,
        crs: terrio::raster::CrsInfo::from_epsg(32613),
        ..Default::default()
    };
    write(dir, "src.tif", cfg, (0..1200).map(|i| (i % 200 + 1) as f64).collect());
}

/// `(cols, rows, bands, origin, valid pixels of band 1, sum of band 1)`.
fn summary(path: &Path) -> (usize, usize, usize, (f64, f64), usize, f64) {
    let d = terrio::open_raster(path.to_str().unwrap()).unwrap();
    let v = d.raster.data.to_f64_vec();
    let n = d.raster.cols * d.raster.rows;
    let gt = d.geo_transform();
    let valid = v[..n].iter().filter(|&&x| x != d.raster.nodata).count();
    (d.raster.cols, d.raster.rows, d.raster.bands, (gt[0], gt[3]), valid, v[..n].iter().sum())
}

// Edges stay off pixel corners, where GDAL's warp-cutline burn differs from terrio's.
const TRIANGLE: &str = "POLYGON((500055 4439930,500257 4439881,500155 4439760,500055 4439930))";

#[test]
fn raster_clip_bbox_polygon_alpha_and_outside_extent() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    utm_source(d);
    let p = |n: &str| d.join(n);

    // gdal raster clip --bbox 500055,4439720,500255,4439900
    ok(d, &["raster-clip", "src.tif", "bbox.tif", "--bbox", "500055,4439720,500255,4439900"]);
    assert_eq!(summary(&p("bbox.tif")), (21, 18, 1, (500050.0, 4439900.0), 378, 33768.0));

    // gdal raster clip --geometry <TRIANGLE> --geometry-crs EPSG:32613
    ok(d, &["raster-clip", "src.tif", "mask.tif", "--geometry", TRIANGLE, "--geometry-crs", "EPSG:32613"]);
    assert_eq!(summary(&p("mask.tif")), (21, 17, 1, (500050.0, 4439930.0), 183, 61904.0));

    // The same with --only-bbox keeps the whole envelope window (21x17, no pixel masked).
    ok(d, &["raster-clip", "src.tif", "only.tif", "--geometry", TRIANGLE, "--geometry-crs", "EPSG:32613", "--only-bbox"]);
    let only = summary(&p("only.tif"));
    assert_eq!((only.0, only.1, only.4), (21, 17, 21 * 17));

    // gdal raster clip --geometry <TRIANGLE> --geometry-crs EPSG:32613 --add-alpha
    ok(d, &["raster-clip", "src.tif", "alpha.tif", "--geometry", TRIANGLE, "--geometry-crs", "EPSG:32613", "--add-alpha"]);
    let a = terrio::open_raster(p("alpha.tif").to_str().unwrap()).unwrap();
    let v = a.raster.data.to_f64_vec();
    let n = 21 * 17;
    assert_eq!((a.raster.bands, v[n..].iter().filter(|&&x| x != 0.0).count(), v[..n].iter().sum::<f64>()), (2, 183, 17534.0));

    // A bbox past the raster is refused unless allowed.
    let outside = ["raster-clip", "src.tif", "out.tif", "--bbox", "499900,4439700,500100,4439900"];
    assert!(!run(d, &outside).status.success());
    assert!(!p("out.tif").exists());
    ok(d, &[&outside[..], &["--allow-bbox-outside-source"]].concat());
    assert!(p("out.tif").exists());

    // A region is required, and exactly one.
    assert!(!run(d, &["raster-clip", "src.tif", "none.tif"]).status.success());
    assert!(!run(d, &["raster-clip", "src.tif", "two.tif", "--bbox", "0,0,1,1", "--geometry", TRIANGLE]).status.success());
}

/// Reference: GDAL 3.13.3 `gdalwarp -cutline tri.geojson [-wo CUTLINE_ALL_TOUCHED=YES]` on a 10x10
/// raster over [0,10]x[0,10] and the triangle (1.2,1.3), (8.7,1.3), (8.7,8.8): 36 pixels without
/// the option, 43 with it.
#[test]
fn warp_wo_cutline_all_touched_keeps_pixels_the_cutline_touches() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    let cfg = RasterConfig {
        cols: 10,
        rows: 10,
        y_min: 0.0,
        cell_size: 1.0,
        nodata: 0.0,
        data_type: DataType::U8,
        crs: terrio::raster::CrsInfo::from_epsg(4326),
        ..Default::default()
    };
    write(d, "g.tif", cfg, vec![1.0; 100]);
    let tri = "POLYGON((1.2 1.3,8.7 1.3,8.7 8.8,1.2 1.3))";
    let count = |name: &str, extra: &[&str]| {
        ok(d, &[&["warp", "g.tif", name, "--cutline", tri, "--dstnodata", "0"][..], extra].concat());
        summary(&d.join(name)).4
    };
    assert_eq!(count("c.tif", &[]), 36);
    assert_eq!(count("t.tif", &["--wo", "CUTLINE_ALL_TOUCHED=YES"]), 43);
    assert!(!run(d, &["warp", "g.tif", "x.tif", "--cutline", tri, "--wo", "CUTLINE_ALL_TOUCHED=MAYBE"]).status.success());
}

#[test]
fn raster_clip_of_a_path_input_matches_gdal_values() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    utm_source(d);
    // gdal raster clip --geometry <TRIANGLE> --geometry-crs EPSG:32613 src.tif lazy.tif
    ok(d, &["raster-clip", "src.tif", "lazy.tif", "--geometry", TRIANGLE, "--geometry-crs", "EPSG:32613"]);
    assert_eq!(summary(&d.join("lazy.tif")), (21, 17, 1, (500050.0, 4439930.0), 183, 61904.0));
}

/// The source with an internal mask hiding every pixel whose index is a multiple of 7.
fn masked_utm_source(dir: &Path) {
    let cfg = RasterConfig {
        cols: 40,
        rows: 30,
        x_min: 500000.0,
        y_min: 4439700.0,
        cell_size: 10.0,
        cell_size_y: Some(10.0),
        nodata: 255.0,
        data_type: DataType::U8,
        crs: terrio::raster::CrsInfo::from_epsg(32613),
        ..Default::default()
    };
    let ds = RasterDataset::new(Raster::from_data(cfg, (0..1200).map(|i| (i % 200 + 1) as f64).collect()).unwrap(), true);
    let mask = (0..1200).map(|i| u8::from(i % 7 != 0)).collect();
    let o = RasterWriteOptions { mask: Some(mask), ..Default::default() };
    terrio::write_raster_dataset(&ds, dir.join("masked.tif").to_str().unwrap(), &o).unwrap();
}

#[test]
fn raster_clip_of_a_masked_source_keeps_the_window_mask_in_geotiff_and_refuses_png() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    masked_utm_source(d);
    // Columns 5..25, rows 10..28.
    ok(d, &["raster-clip", "masked.tif", "out.tif", "--bbox", "500050,4439720,500250,4439900"]);
    let mask =
        terrio::open_raster_lazy(d.join("out.tif").to_str().unwrap()).unwrap().read_mask(terrio::Window::full(20, 18), None).unwrap();
    let want: Vec<u8> = (10..28).flat_map(|r| (5..25).map(move |c| if (r * 40 + c) % 7 != 0 { 255 } else { 0 })).collect();
    assert_eq!(mask.unwrap(), want);

    let out = run(d, &["raster-clip", "masked.tif", "out.png", "--bbox", "500050,4439720,500250,4439900"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("this output format does not preserve dataset masks; write GeoTIFF or COG"));
    assert!(!d.join("out.png").exists());

    // A polygon clip applies the mask instead: masked pixels are nodata in any format.
    ok(d, &["raster-clip", "masked.tif", "poly.png", "--geometry", TRIANGLE, "--geometry-crs", "EPSG:32613"]);
    assert!(d.join("poly.png").exists());
}

#[test]
fn warp_keeps_metadata_items_unless_nomd() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    let cfg = RasterConfig {
        cols: 4,
        rows: 4,
        cell_size: 1.0,
        crs: terrio::raster::CrsInfo::from_epsg(32613),
        metadata: vec![("SENSOR".into(), "ETM".into())],
        ..Default::default()
    };
    write(d, "src.tif", cfg, vec![1.0; 16]);
    let sensor = |name: &str| {
        let items = terrio::open_raster(d.join(name).to_str().unwrap()).unwrap().raster.metadata;
        items.into_iter().find(|(k, _)| k == "SENSOR").map(|(_, v)| v)
    };
    ok(d, &["warp", "src.tif", "kept.tif"]);
    assert_eq!(sensor("kept.tif").as_deref(), Some("ETM"));
    ok(d, &["convert", "src.tif", "converted.tif", "--t-srs", "EPSG:32614"]);
    assert_eq!(sensor("converted.tif").as_deref(), Some("ETM"));
    ok(d, &["warp", "--nomd", "src.tif", "none.tif"]);
    assert_eq!(sensor("none.tif"), None);
}
