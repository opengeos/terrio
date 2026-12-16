// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A window of a level read alone (`gdal_translate -ovr N -srcwin`) that crosses the level's edge
//! reads the part of the level it covers, not the whole level: the bytes it takes from a local
//! port, and its pixels against the level read whole.

#![cfg(all(not(target_family = "wasm"), feature = "remote"))]

#[path = "common/serve.rs"]
mod serve;
use serve::serve;
use std::sync::atomic::Ordering;
use terrio::ops::Resampling;
use terrio::ops::overview::OverviewSelection;
use terrio::ops::translate::{Size, TranslateOptions, translate, translate_lazy};
use terrio::{Window, WindowOptions};

/// A 2048 x 2048 UInt16 COG of noise, uncompressed in tiles of 256, with its overviews: level 0
/// is 1024 x 1024 (2 MiB).
fn cog(dir: &std::path::Path) -> std::path::PathBuf {
    let (cols, rows) = (2048, 2048);
    let values: Vec<u16> = (0..(rows * cols) as u64).map(|i| ((i.wrapping_mul(2_654_435_761) >> 9) & 0xffff) as u16).collect();
    let cfg = terrio::raster::RasterConfig {
        cols,
        rows,
        bands: 1,
        data_type: terrio::DataType::U16,
        x_min: 500000.0,
        y_min: 5000000.0 - 20480.0,
        cell_size: 10.0,
        ..Default::default()
    };
    let ds =
        terrio::RasterDataset::new(terrio::raster::Raster::from_data_native(cfg, terrio::raster::RasterData::U16(values)).unwrap(), false);
    let path = dir.join("noise.tif");
    let options = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        creation_options: [("BLOCKSIZE", "256"), ("COMPRESS", "NONE")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
    path
}

#[test]
fn windows_past_the_edge_of_a_level_read_alone_read_only_what_they_cover() {
    let dir = tempfile::tempdir().unwrap();
    let local = cog(dir.path());
    let (base, requests, sent) = serve(dir.path().to_path_buf());
    let url = format!("{base}/noise.tif");
    assert_eq!(terrio::open_raster_lazy(&url).unwrap().overviews()[0], (1024, 1024));
    let level_bytes = 1024 * 1024 * 2;
    // The level read whole, which the outputs are compared with.
    let mut whole = terrio::open_raster_lazy(local.to_str().unwrap()).unwrap();
    let level = whole.read_window(Window::full(1024, 1024), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
    // Full-resolution windows: past the left edge, past the top-left corner by a fraction of a
    // pixel, and past the bottom-right corner; each is 512 x 256 level pixels at most.
    let windows = [(-512.0, 512.0, 1024.0, 512.0), (-3.5, -7.25, 1000.0, 500.0), (1536.0, 1800.0, 1024.0, 512.0)];
    let mut links = 0;
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
        for win in windows {
            let options = TranslateOptions { src_win: Some(win), resampling: Some(resampling), ..Default::default() };
            // A link (or, where links are refused, a copy) of its own, so that no tile an earlier
            // case read is cached.
            links += 1;
            let name = format!("case{links}.tif");
            let path = dir.path().join(&name);
            std::fs::hard_link(&local, &path).or_else(|_| std::fs::copy(&local, &path).map(drop)).unwrap();
            let mut remote = terrio::open_raster_lazy(&format!("{base}/{name}")).unwrap();
            requests.store(0, Ordering::SeqCst);
            sent.store(0, Ordering::SeqCst);
            let out = translate_lazy(&mut remote, &options, OverviewSelection::Level(0)).unwrap();
            let (gets, bytes) = (requests.load(Ordering::SeqCst), sent.load(Ordering::SeqCst));
            let case = format!("{resampling:?} {win:?}: {gets} GETs, {bytes} bytes");
            // At most half the level (8 of its 16 tiles of 128 KiB), where the level read whole
            // took all of it.
            assert!(bytes <= level_bytes / 2, "{case}");
            // The same output as the level read whole, translated with the window scaled to it.
            let (x, y, xs, ys) = win;
            let level_options = TranslateOptions {
                src_win: Some((x / 2.0, y / 2.0, xs / 2.0, ys / 2.0)),
                out_size: Some((Size::Pixels(out.raster.cols), Size::Pixels(out.raster.rows))),
                resampling: Some(resampling),
                ..Default::default()
            };
            let expected = translate(&level, &level_options).unwrap();
            assert_eq!(out.geo_transform(), expected.geo_transform(), "{case}");
            assert_eq!(out.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec(), "{case}");
        }
    }
}
