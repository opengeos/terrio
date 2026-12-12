// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Compiled expressions against the interpreter on real imagery and DEMs, and a harness that
//! times both engines.
//!
//! The files live outside the repository: set `TERRIO_TEST_DATA` to their directory (see
//! `scripts/fetch_test_data.sh`). Without it,
//! [`compiled_calc_matches_the_interpreter_on_real_data`] passes without checking anything.
//!
//! The timing harness is ignored by default. Run it with
//! `cargo test -p terrio --release --lib ops::calc::engines::timings -- --ignored --nocapture`,
//! configured with these environment variables:
//!
//! - `TERRIO_CALC_SIZE`: synthetic rasters of N x N pixels, N at least 2 (default 4096);
//! - `TERRIO_CALC_RUNS`: timed runs of each engine, after one warm-up run each (default 5); the
//!   median is reported;
//! - `TERRIO_CALC_THREADS`: terrio's thread limit (default: none, so the thread pool's size, which
//!   `RAYON_NUM_THREADS` sets; the interpreter uses at most 16 workers, the compiled engine all);
//! - `TERRIO_CALC_MULTIBAND=PATH` with `TERRIO_CALC_RED=B` and `TERRIO_CALC_NIR=B` (default 3
//!   and 4): band arithmetic of a multiband image (NDVI and more);
//! - `TERRIO_CALC_RED_FILE=PATH` and `TERRIO_CALC_NIR_FILE=PATH`: the same over two single-band
//!   files (Sentinel-2 bands);
//! - `TERRIO_CALC_DEM=PATH`: thresholds and conditionals over a DEM.
//!
//! The synthetic inputs are a smooth Float32 DEM with a nodata block, the same DEM with noise, and
//! two UInt16 bands with nodata 0. Each line prints the case, the medians of both engines, the
//! speedup and `matches`: the same type, nodata value and pixels, the bits of every pixel equal
//! except that any NaN equals any other (the harness stops on any difference). Every case is
//! checked to run the compiled engine, so `compiled` is the compiled engine's time.

use super::compile::tests::check;
use super::{CalcInput, CalcOptions};
use crate::raster::DataType;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;
#[cfg(not(target_family = "wasm"))]
use {
    super::calc_with,
    super::compile::tests::COMPILED,
    crate::RasterDataset,
    crate::raster::{Raster, RasterConfig},
    std::cell::Cell,
};

fn test_data(name: &str) -> Option<String> {
    let p = std::path::PathBuf::from(std::env::var_os("TERRIO_TEST_DATA")?).join(name);
    assert!(p.exists(), "{} is missing from TERRIO_TEST_DATA", p.display());
    Some(p.to_string_lossy().into_owned())
}

/// Compiled expressions give the interpreter's outputs, bit for bit (any NaN equal to any other),
/// on real imagery and DEMs: band arithmetic of Landsat scenes (Byte bands with nodata 0) and
/// thresholds of DEMs (Int16 without nodata, Float64 with NaN nodata), each with the default and
/// explicit output types. Every case must run the compiled engine.
#[test]
fn compiled_calc_matches_the_interpreter_on_real_data() {
    let mut cases: Vec<(&str, usize, usize, &str, Option<DataType>)> = Vec::new();
    // landsat.tif's red and near-infrared bands; two of landsat7.tif's three.
    for (f, a, b) in [("landsat.tif", 3, 4), ("landsat7.tif", 1, 3)] {
        for (expr, ty) in [
            ("(B.astype(float32) - A) / (B.astype(float32) + A)", Some(DataType::F32)),
            ("(B - A) / (B + A)", None),
            ("where((B - A) / (B + A) > 0.3, 2, where((B - A) / (B + A) > 0.1, 1, 0))", Some(DataType::U8)),
            ("A + B", None),
            ("clip(B * 1.0 / maximum(A, 1), 0, 10)", Some(DataType::F32)),
            ("sqrt(A * A + B * B) // 3", Some(DataType::I16)),
        ] {
            cases.push((f, a, b, expr, ty));
        }
    }
    for f in ["srtm90.tif", "dem.tif"] {
        for (expr, ty) in [
            ("where(A > 2000, A / 7, -A)", None),
            ("where(A > 500, A - 500, 0)", None),
            ("(A > 250) * 1 + (A > 500) * 1 + (A > 1000) * 1", Some(DataType::U8)),
            ("round(A * 3.28084, 1)", Some(DataType::F32)),
            ("clip((A - 100) / 10, 0, 254)", Some(DataType::U8)),
            ("A ** 2 % 1000 - log1p(abs(A))", None),
        ] {
            cases.push((f, 1, 1, expr, ty));
        }
    }
    for (f, a, b, expr, output_type) in cases {
        let Some(p) = test_data(f) else {
            eprintln!("skipped: set TERRIO_TEST_DATA to compare the engines on real files");
            return;
        };
        let ds = crate::open_raster(&p).unwrap();
        let inputs = [CalcInput { name: "A".into(), ds: &ds, band: a }, CalcInput { name: "B".into(), ds: &ds, band: b }];
        let inputs = if a == b { &inputs[..1] } else { &inputs[..] };
        let o = CalcOptions { calc: vec![expr.into()], output_type, ..Default::default() };
        assert!(check(inputs, &o), "{f}: {expr} was not compiled");
    }
}

#[cfg(not(target_family = "wasm"))]
fn synthetic(size: usize, dt: DataType, nodata: f64, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
    let values = (0..size * size).map(|i| f(i / size, i % size)).collect();
    let cfg = RasterConfig { cols: size, rows: size, bands: 1, data_type: dt, nodata, ..Default::default() };
    RasterDataset::new(Raster::from_data(cfg, values).expect("synthetic raster"), true)
}

#[cfg(not(target_family = "wasm"))]
fn median(mut t: Vec<f64>) -> f64 {
    t.sort_by(f64::total_cmp);
    let m = t.len() / 2;
    if t.len().is_multiple_of(2) { (t[m - 1] + t[m]) / 2.0 } else { t[m] }
}

#[cfg(not(target_family = "wasm"))]
fn time(runs: usize, f: impl Fn() -> RasterDataset) -> f64 {
    drop(f());
    median(
        (0..runs)
            .map(|_| {
                let t = Instant::now();
                drop(std::hint::black_box(f()));
                t.elapsed().as_secs_f64()
            })
            .collect(),
    )
}

#[cfg(not(target_family = "wasm"))]
fn case(name: &str, inputs: &[CalcInput], expr: &str, output_type: Option<DataType>, runs: usize) {
    let o = CalcOptions { calc: vec![expr.into()], output_type, ..Default::default() };
    // The outputs match (any NaN equal to any other), and the compiled engine ran.
    assert!(check(inputs, &o), "{name}: {expr} was not compiled");
    let ti = time(runs, || calc_with(inputs, &o, false).expect("interpreter"));
    let before = COMPILED.with(Cell::get);
    let tc = time(runs, || calc_with(inputs, &o, true).expect("compiled"));
    assert_eq!(COMPILED.with(Cell::get) - before, runs + 1, "{name}: not every run was compiled");
    let px = inputs[0].ds.raster.cols * inputs[0].ds.raster.rows;
    println!("{name:<34} {px:>10} px  interpreted {ti:>8.3} s  compiled {tc:>7.3} s  {:>6.1}x  matches  {expr}", ti / tc);
}

// The thread limit is not available on wasm.
#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "a timing harness: run it with --release --ignored --nocapture (see the module's documentation)"]
fn timings() {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let num = |k: &str, default: usize| env(k).map_or(default, |v| v.parse().unwrap_or_else(|_| panic!("{k}: a number")));
    let (size, runs) = (num("TERRIO_CALC_SIZE", 4096), num("TERRIO_CALC_RUNS", 5).max(1));
    // `calc` leaves a raster whose last chunk has one pixel to the interpreter.
    assert!(size >= 2, "TERRIO_CALC_SIZE: at least 2");
    if let Some(t) = env("TERRIO_CALC_THREADS") {
        crate::set_max_threads(t.parse().expect("TERRIO_CALC_THREADS: a number")).expect("thread limit");
    }
    let threads = crate::par::threads();
    println!(
        "thread limit: {}; workers: interpreter {} (at most 16), compiled {threads}",
        crate::max_threads().map_or("none (the thread pool's size)".into(), |t| t.to_string()),
        threads.min(16)
    );

    let dem_f32 = synthetic(size, DataType::F32, -9999.0, |r, c| {
        if (r * 7 / size, c * 9 / size) == (3, 4) { -9999.0 } else { (c as f64 / 23.0).sin() * (r as f64 / 17.0).cos() * 1000.0 + 1500.0 }
    });
    let noisy = synthetic(size, DataType::F32, -9999.0, |r, c| {
        (c as f64 / 23.0).sin() * (r as f64 / 17.0).cos() * 1000.0 + 1500.0 + ((r * 7919 + c * 104729) % 601) as f64 / 100.0 - 3.0
    });
    let red_u16 = synthetic(size, DataType::U16, 0.0, |r, c| ((r * 31 + c * 17) % 4000) as f64);
    let nir_u16 = synthetic(size, DataType::U16, 0.0, |r, c| ((r * 13 + c * 29) % 9000 + 500) as f64);
    let ab = [CalcInput { name: "A".into(), ds: &dem_f32, band: 1 }, CalcInput { name: "B".into(), ds: &noisy, band: 1 }];
    let a = &ab[..1];
    let rn = [CalcInput { name: "A".into(), ds: &red_u16, band: 1 }, CalcInput { name: "B".into(), ds: &nir_u16, band: 1 }];
    case("synthetic f32 A + B", &ab, "A + B", Some(DataType::F32), runs);
    case("synthetic f32 sqrt(abs(A))*2 + A/3", a, "sqrt(abs(A)) * 2 + A / 3", None, runs);
    case(
        "synthetic f32 3-step chain",
        &ab,
        "where(where((A - B) > 0.5, A - B, 0) > 2.0, 3, where(where((A - B) > 0.5, A - B, 0) > 1.0, 2, \
         where(where((A - B) > 0.5, A - B, 0) > 0, 1, 0)))",
        Some(DataType::U8),
        runs,
    );
    case("synthetic u16 NDVI", &rn, "(B.astype(float32) - A) / (B.astype(float32) + A)", Some(DataType::F32), runs);
    case("synthetic f32 DEM threshold", a, "where(A > 1500, A - 1500, 0)", None, runs);
    case("synthetic f32 DEM classes", a, "(A > 1000) * 1 + (A > 1500) * 1 + (A > 2000) * 1", Some(DataType::U8), runs);

    let bands = |rn: &[CalcInput]| {
        case("multiband NDVI (float32)", rn, "(N.astype(float32) - R) / (N.astype(float32) + R)", Some(DataType::F32), runs);
        case("multiband NDVI (native types)", rn, "(N - R) / (N + R)", None, runs);
        case(
            "multiband NDVI classes",
            rn,
            "where((N - R) / (N + R) > 0.3, 2, where((N - R) / (N + R) > 0.1, 1, 0))",
            Some(DataType::U8),
            runs,
        );
        case("multiband ratio, clipped", rn, "clip(N * 1.0 / maximum(R, 1), 0, 10)", Some(DataType::F32), runs);
    };
    let describe = |p: &str, ds: &RasterDataset| {
        let r = &ds.raster;
        println!("{p}: {} band(s) of {:?}, {} x {}, nodata {:?}", r.bands, r.data_type, r.cols, r.rows, ds.nodata());
    };
    if let Some(p) = env("TERRIO_CALC_MULTIBAND") {
        let (red, nir) = (num("TERRIO_CALC_RED", 3), num("TERRIO_CALC_NIR", 4));
        let ds = crate::open_raster(&p).expect("multiband raster");
        describe(&p, &ds);
        bands(&[CalcInput { name: "R".into(), ds: &ds, band: red }, CalcInput { name: "N".into(), ds: &ds, band: nir }]);
    }
    if let (Some(r), Some(n)) = (env("TERRIO_CALC_RED_FILE"), env("TERRIO_CALC_NIR_FILE")) {
        let (rd, nd) = (crate::open_raster(&r).expect("red band"), crate::open_raster(&n).expect("NIR band"));
        describe(&r, &rd);
        describe(&n, &nd);
        bands(&[CalcInput { name: "R".into(), ds: &rd, band: 1 }, CalcInput { name: "N".into(), ds: &nd, band: 1 }]);
    }
    if let Some(p) = env("TERRIO_CALC_DEM") {
        let ds = crate::open_raster(&p).expect("DEM");
        describe(&p, &ds);
        let a = [CalcInput { name: "A".into(), ds: &ds, band: 1 }];
        case("DEM threshold", &a, "where(A > 500, A - 500, 0)", None, runs);
        case("DEM classes", &a, "(A > 250) * 1 + (A > 500) * 1 + (A > 1000) * 1", Some(DataType::U8), runs);
        case("DEM feet, rounded", &a, "round(A * 3.28084, 1)", Some(DataType::F32), runs);
        case("DEM scaled to bytes", &a, "clip((A - 100) / 10, 0, 254)", Some(DataType::U8), runs);
    }
}
