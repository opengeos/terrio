// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Times `ops::calc::calc` (compiled expressions) against `ops::calc::calc_interpreted` (the
//! reference interpreter) on the same inputs, and checks that their outputs are identical: the
//! output type, the nodata value and the bits of every pixel (any NaN equal to any other).
//!
//! Run `cargo run -p terrio --release --example calc_engines -- [OPTIONS]`:
//!
//! - `--size N`: synthetic rasters of N x N pixels (default 4096);
//! - `--runs R`: timed runs of each engine, after one warm-up run each (default 5); the median
//!   is reported;
//! - `--threads T`: terrio's thread limit (default: all logical CPUs);
//! - `--multiband PATH --red B --nir B`: band arithmetic of a multiband image (NDVI and more);
//! - `--red-file PATH --nir-file PATH`: the same over two single-band files (Sentinel-2 bands);
//! - `--dem PATH`: thresholds and conditionals over a DEM.
//!
//! The synthetic inputs are a smooth Float32 DEM with a nodata block, the same DEM with noise,
//! and two UInt16 bands with nodata 0. Each line prints the case, the medians of both engines,
//! the speedup and `identical` (the program stops on any difference).

use std::time::Instant;
use terrio::ops::calc::{CalcInput, CalcOptions, calc, calc_interpreted};
use terrio::raster::RasterData;
use terrio::{DataType, Raster, RasterConfig, RasterDataset};

fn synthetic(size: usize, dt: DataType, nodata: f64, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
    let values = (0..size * size).map(|i| f(i / size, i % size)).collect();
    let cfg = RasterConfig { cols: size, rows: size, bands: 1, data_type: dt, nodata, ..Default::default() };
    RasterDataset::new(Raster::from_data(cfg, values).expect("synthetic raster"), true)
}

/// The bits of every pixel, the same for every NaN.
fn bits(d: &RasterData) -> Vec<u64> {
    match d {
        RasterData::U8(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I8(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U16(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I16(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U32(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::I32(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::U64(v) => v.clone(),
        RasterData::I64(v) => v.iter().map(|x| *x as u64).collect(),
        RasterData::F32(v) => v.iter().map(|x| if x.is_nan() { f32::NAN } else { *x }.to_bits() as u64).collect(),
        RasterData::F64(v) => v.iter().map(|x| if x.is_nan() { f64::NAN } else { *x }.to_bits()).collect(),
    }
}

fn median(mut t: Vec<f64>) -> f64 {
    t.sort_by(f64::total_cmp);
    t[t.len() / 2]
}

fn time(runs: usize, f: impl Fn() -> RasterDataset) -> (f64, RasterDataset) {
    let out = f();
    let times = (0..runs)
        .map(|_| {
            let t = Instant::now();
            drop(std::hint::black_box(f()));
            t.elapsed().as_secs_f64()
        })
        .collect();
    (median(times), out)
}

fn case(name: &str, inputs: &[CalcInput], expr: &str, output_type: Option<DataType>, runs: usize) {
    let o = CalcOptions { calc: vec![expr.into()], output_type, ..Default::default() };
    let (ti, a) = time(runs, || calc_interpreted(inputs, &o).expect("calc_interpreted"));
    let (tc, b) = time(runs, || calc(inputs, &o).expect("calc"));
    assert_eq!(a.raster.data_type, b.raster.data_type, "{name}: output types");
    assert_eq!(a.nodata().map(f64::to_bits), b.nodata().map(f64::to_bits), "{name}: nodata values");
    assert!(bits(&a.raster.data) == bits(&b.raster.data), "{name}: the pixels differ");
    let px = a.raster.cols * a.raster.rows;
    println!(
        "{name:<34} {px:>10} px  interpreted {:>8.3} s  compiled {:>7.3} s  {:>6.1}x  identical ({:?})  {expr}",
        ti,
        tc,
        ti / tc,
        b.raster.data_type
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut size, mut runs, mut multiband, mut dem, mut red, mut nir) = (4096, 5, None, None, 3, 4);
    let (mut red_file, mut nir_file) = (None, None);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--size" => size = value().parse().expect("--size N"),
            "--runs" => runs = value().parse::<usize>().expect("--runs R").max(1),
            "--threads" => terrio::set_max_threads(value().parse().expect("--threads T")).expect("thread limit"),
            "--multiband" => multiband = Some(value()),
            "--dem" => dem = Some(value()),
            "--red" => red = value().parse().expect("--red B"),
            "--nir" => nir = value().parse().expect("--nir B"),
            "--red-file" => red_file = Some(value()),
            "--nir-file" => nir_file = Some(value()),
            _ => panic!("unknown option {a}"),
        }
    }
    println!("threads: {}", terrio::max_threads().map_or("all".into(), |t| t.to_string()));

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
        println!(
            "{p}: {} band(s) of {:?}, {} x {}, nodata {:?}",
            ds.raster.bands,
            ds.raster.data_type,
            ds.raster.cols,
            ds.raster.rows,
            ds.nodata()
        );
    };
    if let Some(p) = multiband {
        let ds = terrio::open_raster(&p).expect("multiband raster");
        describe(&p, &ds);
        bands(&[CalcInput { name: "R".into(), ds: &ds, band: red }, CalcInput { name: "N".into(), ds: &ds, band: nir }]);
    }
    if let (Some(r), Some(n)) = (red_file, nir_file) {
        let (rd, nd) = (terrio::open_raster(&r).expect("red band"), terrio::open_raster(&n).expect("NIR band"));
        describe(&r, &rd);
        describe(&n, &nd);
        bands(&[CalcInput { name: "R".into(), ds: &rd, band: 1 }, CalcInput { name: "N".into(), ds: &nd, band: 1 }]);
    }
    if let Some(p) = dem {
        let ds = terrio::open_raster(&p).expect("DEM");
        describe(&p, &ds);
        let a = [CalcInput { name: "A".into(), ds: &ds, band: 1 }];
        case("DEM threshold", &a, "where(A > 500, A - 500, 0)", None, runs);
        case("DEM classes", &a, "(A > 250) * 1 + (A > 500) * 1 + (A > 1000) * 1", Some(DataType::U8), runs);
        case("DEM feet, rounded", &a, "round(A * 3.28084, 1)", Some(DataType::F32), runs);
        case("DEM scaled to bytes", &a, "clip((A - 100) / 10, 0, 254)", Some(DataType::U8), runs);
    }
}
