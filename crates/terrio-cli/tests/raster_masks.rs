//! GDAL 3.13.2 reference behavior for per-dataset mask conversion and warping (#431).

use std::path::Path;
use std::process::Command;
use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

fn run(dir: &Path, args: &[&str]) {
    let result = Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(dir).args(args).output().unwrap();
    assert!(result.status.success(), "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
}

fn source(dir: &Path, external: bool) -> Vec<u8> {
    write_source(dir, "source", external, false)
}

/// Writes `{name}.tif` of 100s under a mask that is valid on the right, or on the left when
/// `invert` is set, so that two inverted sources leave no invalid pixel.
fn write_source(dir: &Path, name: &str, external: bool, invert: bool) -> Vec<u8> {
    let (cols, rows) = (65, 35);
    let raster =
        Raster::from_data(RasterConfig { cols, rows, data_type: DataType::U8, ..Default::default() }, vec![100.; cols * rows]).unwrap();
    let mut dataset = RasterDataset::new(raster, false);
    dataset.set_geo_transform([0., 1., 0., rows as f64, 0., -1.]);
    dataset.raster.crs.epsg = Some(3857);
    let mask: Vec<u8> = (0..cols * rows).map(|i| if (i % cols >= 31) != invert { 255 } else { 0 }).collect();
    let options = RasterWriteOptions {
        mask: (!external).then(|| mask.clone()),
        tile_size: Some(16),
        overviews: vec![2, 4],
        overview_resampling: Some("nearest".into()),
        ..Default::default()
    };
    terrio::write_raster_dataset(&dataset, dir.join(format!("{name}.tif")).to_str().unwrap(), &options).unwrap();
    if external {
        dataset.raster.data = Raster::from_data(
            RasterConfig { cols, rows, data_type: DataType::U8, ..Default::default() },
            mask.iter().map(|v| *v as f64).collect(),
        )
        .unwrap()
        .data;
        dataset.raster.metadata.push(("INTERNAL_MASK_FLAGS_1".into(), "2".into()));
        terrio::write_raster_dataset(
            &dataset,
            dir.join(format!("{name}.tif.msk")).to_str().unwrap(),
            &RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::GTiff), mask: None, ..options },
        )
        .unwrap();
    }
    mask
}

#[test]
fn convert_retains_internal_and_sidecar_masks_and_selected_windows() {
    for external in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mask = source(d, external);
        let mut input = terrio::open_raster_lazy(d.join("source.tif").to_str().unwrap()).unwrap();
        for format in ["GTiff", "COG"] {
            for (extra, window, overview) in [
                (vec![], Window::full(65, 35), None),
                (vec!["--srcwin", "27", "3", "17", "19"], Window::new(27, 3, 17, 19), None),
                (vec!["--overview", "0"], Window::full(33, 18), Some(0)),
                (vec!["--overview", "1", "--srcwin", "2", "1", "12", "7"], Window::new(2, 1, 12, 7), Some(1)),
            ] {
                let mut args = vec!["convert", "source.tif", "out.tif", "-f", format, "--tile-size", "16"];
                args.extend(extra);
                run(d, &args);
                let expected_mask = input.read_mask(window, overview).unwrap();
                let expected = input.read_window(window, &WindowOptions { overview, ..Default::default() }).unwrap();
                let mut out = terrio::open_raster_lazy(d.join("out.tif").to_str().unwrap()).unwrap();
                assert!(out.has_mask());
                assert_eq!(out.read_mask(Window::full(window.width, window.height), None).unwrap(), expected_mask);
                let actual = out.read().unwrap();
                assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
                assert_eq!(actual.geo_transform(), expected.geo_transform());
                assert_eq!(actual.raster.data_type, DataType::U8);
                if overview.is_none() && window.width == 65 {
                    assert_eq!(expected_mask, Some(mask.clone()));
                }
                for (i, (w, h)) in out.overviews().into_iter().enumerate() {
                    assert!(out.has_overview_mask(i));
                    assert!(out.read_mask(Window::full(w, h), Some(i)).unwrap().is_some());
                }
            }
        }
        // Replacing the source uses the whole-image fallback, which must retain validity too.
        run(d, &["convert", "source.tif", "source.tif", "-f", "COG", "--tile-size", "16"]);
        // The stale sidecar is removed with the rewrite, so the mask read is the rewritten COG's own.
        drop(input);
        assert!(!d.join("source.tif.msk").exists());
        let mut out = terrio::open_raster_lazy(d.join("source.tif").to_str().unwrap()).unwrap();
        assert!(out.has_mask());
        assert_eq!(out.read_mask(Window::full(65, 35), None).unwrap(), Some(mask));
    }
}

#[test]
fn convert_refuses_reprojecting_a_masked_raster() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    source(d, false);
    let result = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .current_dir(d)
        .args(["convert", "source.tif", "warped.tif", "--t-srs", "EPSG:4326"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("does not preserve dataset masks"));
    assert!(!d.join("warped.tif").exists());
}

#[test]
fn warp_uses_masks_in_streamed_memory_and_multiple_source_paths() {
    for external in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mask = source(d, external);
        write_source(d, "other", external, true);
        for inputs in [vec!["source.tif"], vec!["source.tif", "other.tif"]] {
            for overview in ["NONE", "AUTO", "0"] {
                let mut args = vec!["warp"];
                args.extend(inputs.clone());
                args.extend(["warped.tif", "--ts", "65", "35", "--overview", overview]);
                run(d, &args);
                let output = terrio::open_raster(d.join("warped.tif").to_str().unwrap()).unwrap();
                let values = output.raster.data.to_f64_vec();
                if inputs.len() == 2 {
                    // The inverted second source makes every pixel valid.
                    assert!(values.iter().all(|v| *v == 100.), "{inputs:?} at overview {overview}");
                } else if overview != "0" {
                    assert_eq!(values, mask.iter().map(|v| if *v == 0 { 0. } else { 100. }).collect::<Vec<_>>());
                } else {
                    // The 2x overview keeps the invalid left edge and the valid right edge.
                    for row in 0..35 {
                        assert_eq!(values[row * 65], 0.);
                        assert_eq!(values[row * 65 + 64], 100.);
                    }
                }
            }
        }
        let options = terrio::ops::warp::WarpOptions { overview: terrio::ops::overview::OverviewSelection::None, ..Default::default() };
        let mut lazy = terrio::open_raster_lazy(d.join("source.tif").to_str().unwrap()).unwrap();
        let output = terrio::ops::warp::warp_lazy(&mut lazy, &options).unwrap();
        assert_eq!(output.raster.data.to_f64_vec(), mask.iter().map(|v| if *v == 0 { 0. } else { 100. }).collect::<Vec<_>>());
    }
}

/// GDAL 3.12+ `gdal_translate` preserves internal and `.msk` sidecar masks to GeoTIFF and COG,
/// including cropped windows (with out-of-bounds pixels masked invalid), resized outputs
/// (mask resampled by nearest neighbour regardless of pixel resampling), scaled/retyped outputs,
/// and in-place overwrites, while refusing output formats that cannot carry dataset masks.
#[test]
fn translate_retains_internal_and_sidecar_masks_windows_and_resizing() {
    for external in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let mask = source(d, external);
        let mut input = terrio::open_raster_lazy(d.join("source.tif").to_str().unwrap()).unwrap();
        for format in ["GTiff", "COG"] {
            // Plain copy and cropped window.
            for (extra, window) in [(vec![], Window::full(65, 35)), (vec!["--srcwin", "27", "3", "17", "19"], Window::new(27, 3, 17, 19))] {
                let mut args = vec!["translate", "source.tif", "out.tif", "--of", format, "--tile-size", "16"];
                args.extend(extra);
                run(d, &args);
                let expected_mask = input.read_mask(window, None).unwrap();
                let mut out = terrio::open_raster_lazy(d.join("out.tif").to_str().unwrap()).unwrap();
                assert!(out.has_mask(), "external={external} {format} {window:?}");
                assert_eq!(out.read_mask(Window::full(window.width, window.height), None).unwrap(), expected_mask);
                for (i, (w, h)) in out.overviews().into_iter().enumerate() {
                    assert!(out.has_overview_mask(i));
                    assert!(out.read_mask(Window::full(w, h), Some(i)).unwrap().is_some());
                }
            }

            // Resized output: nearest, bilinear and average all resample the dataset mask by nearest.
            let mut nearest_mask = None;
            for resampling in ["near", "bilinear", "average"] {
                run(
                    d,
                    &[
                        "translate",
                        "source.tif",
                        "resized.tif",
                        "--of",
                        format,
                        "--tile-size",
                        "16",
                        "--outsize",
                        "32",
                        "18",
                        "-r",
                        resampling,
                    ],
                );
                let mut out = terrio::open_raster_lazy(d.join("resized.tif").to_str().unwrap()).unwrap();
                assert!(out.has_mask(), "external={external} {format} {resampling}");
                let got = out.read_mask(Window::full(32, 18), None).unwrap().unwrap();
                assert!(got.contains(&0) && got.contains(&255));
                if let Some(ref want) = nearest_mask {
                    assert_eq!(&got, want, "external={external} {format} {resampling} mask must match nearest");
                } else {
                    nearest_mask = Some(got);
                }
            }
        }

        // Partially out-of-bounds srcwin marks pixels outside the source extent invalid (0).
        run(d, &["translate", "source.tif", "oob.tif", "--srcwin", "-5", "-3", "40", "15"]);
        let mut oob = terrio::open_raster_lazy(d.join("oob.tif").to_str().unwrap()).unwrap();
        assert!(oob.has_mask());
        let oob_mask = oob.read_mask(Window::full(40, 15), None).unwrap().unwrap();
        for y in 0..15 {
            for x in 0..40 {
                let expected = if x < 5 || y < 3 { 0 } else { mask[(y - 3) * 65 + (x - 5)] };
                assert_eq!(oob_mask[y * 40 + x], expected, "external={external} oob ({x}, {y})");
            }
        }

        // Scaling + retyping uses the whole-image fallback and still retains the mask.
        run(d, &["translate", "source.tif", "scaled.tif", "--scale", "0", "255", "0", "100", "--ot", "Float32"]);
        let mut scaled = terrio::open_raster_lazy(d.join("scaled.tif").to_str().unwrap()).unwrap();
        assert!(scaled.has_mask());
        assert_eq!(scaled.read_mask(Window::full(65, 35), None).unwrap(), Some(mask.clone()));

        // Translating a masked source to a format that cannot preserve dataset masks is refused.
        let refused =
            Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(d).args(["translate", "source.tif", "masked.png"]).output().unwrap();
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("does not preserve dataset masks"));
        assert!(!d.join("masked.png").exists());

        // Overwriting the source in place retains the mask without relying on a stale sidecar.
        run(d, &["translate", "source.tif", "source.tif", "--of", "COG", "--tile-size", "16"]);
        drop(input);
        assert!(!d.join("source.tif.msk").exists());
        let mut out = terrio::open_raster_lazy(d.join("source.tif").to_str().unwrap()).unwrap();
        assert!(out.has_mask());
        assert_eq!(out.read_mask(Window::full(65, 35), None).unwrap(), Some(mask));
    }
}

#[test]
fn commands_keep_sidecar_when_it_is_a_source_and_resampled_mosaic_removes_stale_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let write_tif = |name: &str, cols: usize, rows: usize, xres: f64, val: u8| {
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
        let r = Raster::from_data(cfg, vec![f64::from(val); cols * rows]).unwrap();
        let mut ds = RasterDataset::with_driver(r, terrio::formats::RasterDriver::GTiff, false);
        ds.set_geo_transform([0.0, xres, 0.0, 16.0, 0.0, -xres]);
        ds.raster.crs.epsg = Some(32610);
        let opts = RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::GTiff), ..Default::default() };
        terrio::write_raster_dataset(&ds, d.join(name).to_str().unwrap(), &opts).unwrap();
    };
    write_tif("o.tif", 16, 16, 1.0, 1);
    write_tif("o.tif.msk", 16, 16, 1.0, 0);
    write_tif("s.tif", 8, 8, 2.0, 9);

    // Commands whose source is o.tif.msk must not delete o.tif.msk when writing o.tif.
    run(d, &["translate", "o.tif.msk", "o.tif"]);
    assert!(d.join("o.tif.msk").exists(), "translate must keep source .msk");
    run(d, &["convert", "o.tif.msk", "o.tif"]);
    assert!(d.join("o.tif.msk").exists(), "convert must keep source .msk");
    run(d, &["calc", "--input", "A=o.tif.msk", "--calc", "A", "o.tif"]);
    assert!(d.join("o.tif.msk").exists(), "calc must keep source .msk");
    run(d, &["mosaic", "o.tif.msk", "s.tif", "o.tif"]);
    assert!(d.join("o.tif.msk").exists(), "mosaic must keep source .msk");

    // A resampled mosaic over an existing masked file removes the stale .msk.
    write_tif("a.tif", 16, 16, 1.0, 5);
    run(d, &["mosaic", "--resolution", "highest", "a.tif", "s.tif", "o.tif"]);
    assert!(!d.join("o.tif.msk").exists(), "resampled mosaic removes stale .msk");
    let mut out = terrio::open_raster_lazy(d.join("o.tif").to_str().unwrap()).unwrap();
    assert!(!out.has_mask());
    assert_eq!(out.read().unwrap().raster.data.to_f64_vec(), vec![9.0; 256]);
}
