// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! `terrio convert` and `terrio translate` to a COG copy the overviews of a GeoTIFF source, as
//! `gdal_translate -of COG` does (`OVERVIEWS=AUTO`), and take the `OVERVIEWS` option.

use std::path::{Path, PathBuf};
use std::process::Command;
use terrio::{Window, WindowOptions};

/// A raster of 64 x 48 pixels, three Byte bands and a mask, with overviews of 32 x 24, 16 x 12
/// and 8 x 6 pixels, each with a mask of its own, which a COG of the default 512-pixel tiles would
/// not compute any overview for.
fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../terrio/tests/data/resampled_reads/rgb_mask.tif")
}

fn run(dir: &Path, command: &str, input: &Path, args: &[&str]) -> (bool, String, PathBuf) {
    let out = dir.join("out.tif");
    let result = Command::new(env!("CARGO_BIN_EXE_terrio")).arg(command).arg(input).arg(&out).args(args).output().unwrap();
    (result.status.success(), String::from_utf8_lossy(&result.stderr).into_owned(), out)
}

/// A level of a file: its size, band values and mask.
type Level = ((usize, usize), Vec<u8>, Option<Vec<u8>>);

/// Every level of a file.
fn levels(path: &Path) -> Vec<Level> {
    let mut r = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
    let mut sizes: Vec<(Option<usize>, (usize, usize))> = vec![(None, (r.width(), r.height()))];
    sizes.extend(r.overviews().into_iter().enumerate().map(|(i, s)| (Some(i), s)));
    sizes
        .into_iter()
        .map(|(overview, (w, h))| {
            let window = Window::full(w, h);
            let data = r.read_window(window, &WindowOptions { bands: vec![], overview }).unwrap().raster.data;
            let terrio::raster::RasterData::U8(v) = data else { panic!("not Byte") };
            ((w, h), v, r.read_level_mask(window, overview).unwrap())
        })
        .collect()
}

#[test]
fn convert_copies_the_source_overviews_and_their_masks() {
    let source = levels(&fixture());
    assert_eq!(source.iter().map(|l| l.0).collect::<Vec<_>>(), vec![(64, 48), (32, 24), (16, 12), (8, 6)]);
    let dir = tempfile::tempdir().unwrap();
    let (ok, error, out) = run(dir.path(), "convert", &fixture(), &["-f", "COG"]);
    assert!(ok, "{error}");
    assert_eq!(levels(&out), source);
    options(dir.path(), "convert", &fixture(), &source);
}

/// `translate` has no mask to copy: an unmasked raster of 300 x 200 pixels, whose overviews
/// (by factors 3 and 5) are not the halvings a COG would compute.
#[test]
fn translate_copies_the_source_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = terrio::RasterConfig { cols: 300, rows: 200, data_type: terrio::DataType::U8, ..Default::default() };
    let values = (0..300 * 200).map(|i| (i * 7 % 251) as f64).collect();
    let ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    let input = dir.path().join("in.tif");
    let tiled = terrio::RasterWriteOptions { tile_size: Some(64), ..Default::default() };
    terrio::write_raster_dataset(&ds, input.to_str().unwrap(), &tiled).unwrap();
    let o = terrio::ops::overview::OverviewOptions { levels: vec![3, 5], ..Default::default() };
    terrio::ops::overview::add_overviews(input.to_str().unwrap(), &o).unwrap();
    let source = levels(&input);
    assert_eq!(source.iter().map(|l| l.0).collect::<Vec<_>>(), vec![(300, 200), (100, 67), (60, 40)]);
    let (ok, error, out) = run(dir.path(), "translate", &input, &["-f", "COG"]);
    assert!(ok, "{error}");
    assert_eq!(levels(&out), source);
    options(dir.path(), "translate", &input, &source);
}

/// The `OVERVIEWS` and `OVERVIEW_COUNT` creation options, GDAL's.
fn options(dir: &Path, command: &str, input: &Path, source: &[Level]) {
    for (mode, count) in [("IGNORE_EXISTING", 0), ("NONE", 0), ("AUTO", source.len() - 1), ("FORCE_USE_EXISTING", source.len() - 1)] {
        let (ok, error, out) = run(dir, command, input, &["-f", "COG", "--co", &format!("OVERVIEWS={mode}")]);
        assert!(ok, "{command} {mode}: {error}");
        let n = terrio::open_raster_lazy(out.to_str().unwrap()).unwrap().overviews().len();
        // The rasters fit one 512-pixel tile: overviews computed are none.
        assert_eq!(n, count, "{command} {mode}");
    }
    let (ok, error, out) = run(dir, command, input, &["-f", "COG", "--co", "OVERVIEW_COUNT=1"]);
    assert!(ok, "{command}: {error}");
    assert_eq!(levels(&out), source[..2].to_vec(), "{command} OVERVIEW_COUNT=1");
    let (ok, error, _) = run(dir, command, input, &["-f", "COG", "--co", "OVERVIEWS=SOMETIMES"]);
    assert!(!ok && error.contains("OVERVIEWS"), "{command}: {error}");
}

/// GDAL 3.13.3 copies the overviews of a source into a JPEG COG (and a WebP one) too (also with
/// `FORCE_USE_EXISTING`), and terrio does, without a warning.
#[test]
fn lossy_cogs_copy_the_source_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = terrio::RasterConfig { cols: 300, rows: 200, data_type: terrio::DataType::U8, ..Default::default() };
    let values = (0..300 * 200).map(|i| (i * 7 % 251) as f64).collect();
    let ds = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    let input = dir.path().join("in.tif");
    let tiled = terrio::RasterWriteOptions { tile_size: Some(64), ..Default::default() };
    terrio::write_raster_dataset(&ds, input.to_str().unwrap(), &tiled).unwrap();
    let o = terrio::ops::overview::OverviewOptions { levels: vec![3, 5], ..Default::default() };
    terrio::ops::overview::add_overviews(input.to_str().unwrap(), &o).unwrap();
    for (compress, mode) in [("JPEG", "AUTO"), ("JPEG", "FORCE_USE_EXISTING")] {
        let args = ["-f", "COG", "--compress", compress, "--co", &format!("OVERVIEWS={mode}")];
        let (ok, error, out) = run(dir.path(), "convert", &input, &args);
        assert!(ok, "{compress} {mode}: {error}");
        assert!(!error.contains("computed"), "{error}");
        let sizes = terrio::open_raster_lazy(out.to_str().unwrap()).unwrap().overviews();
        assert_eq!(sizes, vec![(100, 67), (60, 40)], "{compress} {mode}");
    }
}
