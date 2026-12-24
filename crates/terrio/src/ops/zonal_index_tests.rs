// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Zone spans built from scanlines against the dense windows they replaced: rasterized masks
//! (binary, bit for bit) and Sutherland–Hodgman weights (fractional, within 1e-10).
use super::super::super::rasterize::{Grid, RasterizeOptions, rasterize};
use super::super::fractional::tests::{Rng, TOLERANCE, reference, star};
use super::tests::spans;
use super::*;
use crate::vector::Coord;
use crate::{DataType, Geometry};

/// The spans a zone had: a dense window of a byte (binary) or an `f64` (fractional) per pixel.
fn dense_spans(
    geometry: &Geometry,
    (col, row): (usize, usize),
    (cols, rows): (usize, usize),
    all_touched: bool,
    fractional: bool,
) -> Vec<Span> {
    if fractional {
        return spans(&reference(geometry, col, row, cols, rows), col, row, cols);
    }
    let mut layer = Layer::new("zone");
    layer.features.push(Feature { fid: 1, geometry: Some(geometry.clone()), attributes: Vec::new() });
    let options = RasterizeOptions {
        burn_values: vec![1.0],
        data_type: Some(DataType::U8),
        all_touched,
        grid: Some(Grid { cols, rows, geo_transform: [col as f64, 1.0, 0.0, -(row as f64), 0.0, -1.0], crs: SpatialRef::default() }),
        ..Default::default()
    };
    let mask = rasterize(&[layer], &options).unwrap();
    let crate::raster::RasterData::U8(pixels) = mask.raster.data else { unreachable!() };
    spans(&pixels, col, row, cols)
}

/// Spans as a map of cell to weight.
fn cells(spans: &[Span]) -> std::collections::BTreeMap<(u32, u32), f64> {
    spans.iter().flat_map(|s| (0..s.len).map(move |i| ((s.row, s.col + i), s.coverage))).collect()
}

fn assert_fractional_spans_match(g: &Geometry, at: (usize, usize), size: (usize, usize)) {
    let fast = zone_spans(g, at, size, false, true).unwrap();
    let oracle = dense_spans(g, at, size, false, true);
    let (f, o) = (cells(&fast), cells(&oracle));
    for (cell, w) in &f {
        let expected = o.get(cell).copied().unwrap_or(0.0);
        assert!((w - expected).abs() <= TOLERANCE, "cell {cell:?}: {w} != {expected}");
    }
    for (cell, w) in &o {
        assert!(f.contains_key(cell) || *w <= TOLERANCE, "cell {cell:?} ({w}) missing");
    }
    // Spans are row-major, disjoint, full runs merged.
    for pair in fast.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        assert!((a.row, a.col + a.len) <= (b.row, b.col), "{a:?} then {b:?}");
        assert!(!(a.coverage == 1.0 && b.coverage == 1.0 && a.row == b.row && a.col + a.len == b.col), "{a:?} not merged with {b:?}");
    }
}

fn polygon(points: &[(f64, f64)], holes: &[&[(f64, f64)]]) -> Geometry {
    let ring = |p: &[(f64, f64)]| p.iter().map(|&(x, y)| Coord::xy(x, y)).collect::<Vec<_>>();
    Geometry::polygon(ring(points), holes.iter().map(|h| ring(h)).collect())
}

fn sample_zones(rng: &mut Rng) -> Vec<Geometry> {
    let mut zones = vec![
        polygon(&[(2., -2.), (7., -2.), (7., -6.), (2., -6.), (2., -2.)], &[]),
        polygon(&[(1.5, -1.5), (6.5, -1.5), (6.5, -4.), (4., -4.), (4., -6.5), (1.5, -6.5), (1.5, -1.5)], &[]),
        polygon(&[(0.2, -0.1), (0.9, -0.1), (39.8, -39.7), (39.1, -39.7), (0.2, -0.1)], &[]),
        polygon(
            &[(-5.3, 4.1), (50.2, 3.7), (49.6, -50.3), (-5.8, -49.9), (-5.3, 4.1)],
            &[&[(10.5, -10.5), (30.2, -10.4), (20.1, -30.7), (10.5, -10.5)]],
        ),
        Geometry::multi_polygon(vec![
            (vec![Coord::xy(0.5, -0.5), Coord::xy(6.5, -0.7), Coord::xy(6.2, -6.4), Coord::xy(0.4, -6.1), Coord::xy(0.5, -0.5)], vec![]),
            (vec![Coord::xy(8.1, -1.3), Coord::xy(14.8, -1.1), Coord::xy(14.6, -9.9), Coord::xy(8.1, -1.3)], vec![]),
        ]),
    ];
    for case in 0..60 {
        let c = (rng.range(5.0, 35.0), -rng.range(5.0, 35.0));
        let r1 = rng.range(0.7, 25.0);
        let mut ext = star(rng, c, (r1 * 0.4, r1), 3 + case % 40, case % 4 == 0);
        if case % 2 == 1 {
            ext.reverse();
        }
        let holes = if case % 3 == 0 && r1 > 4.0 { vec![star(rng, c, (r1 * 0.1, r1 * 0.3), 5, false)] } else { vec![] };
        let g = polygon(&ext, &holes.iter().map(Vec::as_slice).collect::<Vec<_>>());
        if super::super::super::topology::require_valid(&g, 0).is_ok() {
            zones.push(g);
        }
    }
    zones
}

const WINDOWS: [((usize, usize), (usize, usize)); 4] = [((0, 0), (64, 64)), ((5, 7), (20, 30)), ((0, 0), (1, 1)), ((30, 2), (40, 9))];

#[test]
fn binary_spans_equal_the_rasterized_mask() {
    let mut rng = Rng(7);
    for g in sample_zones(&mut rng) {
        for (at, size) in WINDOWS {
            for all_touched in [false, true] {
                assert_eq!(
                    zone_spans(&g, at, size, all_touched, false).unwrap(),
                    dense_spans(&g, at, size, all_touched, false),
                    "all_touched {all_touched}, window {at:?} {size:?}"
                );
            }
        }
    }
}

#[test]
fn fractional_spans_match_sutherland_hodgman() {
    let mut rng = Rng(11);
    for g in sample_zones(&mut rng) {
        for (at, size) in WINDOWS {
            assert_fractional_spans_match(&g, at, size);
        }
    }
}

/// P5: zones built on one thread equal zones built on many.
#[test]
fn zone_index_is_the_same_on_one_thread_and_many() {
    let mut rng = Rng(3);
    let mut layer = Layer::new("zones");
    for (fid, g) in sample_zones(&mut rng).into_iter().enumerate() {
        layer.features.push(Feature { fid: fid as u64, geometry: Some(g), attributes: Vec::new() });
    }
    let grid = GridKey { cols: 48, rows: 48, geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], crs: SpatialRef::default() };
    for (all_touched, fractional) in [(false, false), (true, false), (false, true)] {
        let one = crate::par::with_thread_limit(1, || build(&layer, &grid, all_touched, fractional)).unwrap();
        let many = build(&layer, &grid, all_touched, fractional).unwrap();
        assert_eq!(one.zones.len(), many.zones.len());
        for (a, b) in one.zones.iter().zip(&many.zones) {
            assert_eq!((a.feature, a.row_start, a.row_end), (b.feature, b.row_start, b.row_end));
            assert_eq!(a.on_grid, b.on_grid);
            assert_eq!(a.spans, b.spans);
            assert!(a.spans.iter().all(|s| s.coverage.to_bits() != (-0.0f64).to_bits() && s.coverage > 0.0 && s.coverage <= 1.0));
        }
    }
}

#[test]
fn zone_index_computes_on_grid_for_edge_crossing_zones() {
    let mut layer = Layer::new("zones");
    // Half on the 10x10 grid (x in [-4, 4], y in [-4, 0]), and wholly inside (x in [1, 5], y in [-5, -1]).
    layer.features.push(Feature {
        fid: 1,
        geometry: Some(polygon(&[(-4., 0.), (4., 0.), (4., -4.), (-4., -4.), (-4., 0.)], &[])),
        attributes: Vec::new(),
    });
    layer.features.push(Feature {
        fid: 2,
        geometry: Some(polygon(&[(1., -1.), (5., -1.), (5., -5.), (1., -5.), (1., -1.)], &[])),
        attributes: Vec::new(),
    });
    let grid = GridKey { cols: 10, rows: 10, geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], crs: SpatialRef::default() };
    for (all_touched, fractional) in [(false, false), (true, false), (false, true)] {
        let idx = build(&layer, &grid, all_touched, fractional).unwrap();
        assert_eq!(idx.zones.len(), 2);
        let z0 = idx.zones.iter().find(|z| z.feature == 0).unwrap();
        let z1 = idx.zones.iter().find(|z| z.feature == 1).unwrap();
        assert!((z0.on_grid - 0.5).abs() < 1e-12, "all_touched={all_touched} fractional={fractional}: {}", z0.on_grid);
        assert_eq!(z1.on_grid, 1.0, "all_touched={all_touched} fractional={fractional}");
    }
}

/// A HUC12/floodplain-like zone, a 20,000-vertex ragged ring with a hole over 4096 x 4096
/// pixels, or a 3-pixel diagonal corridor across them.
fn bench_zone(name: &str) -> Geometry {
    let mut rng = Rng(42);
    match name {
        "huc" => {
            let ext = star(&mut rng, (2048.0, -2048.0), (1500.0, 2040.0), 20_000, false);
            let hole = star(&mut rng, (2048.0, -2048.0), (200.0, 600.0), 500, false);
            polygon(&ext, &[&hole])
        }
        "corridor" => polygon(&[(1.2, -0.3), (4.2, -0.3), (4094.8, -4095.7), (4091.8, -4095.7), (1.2, -0.3)], &[]),
        _ => panic!("unknown zone {name}"),
    }
}

fn time<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let t = std::time::Instant::now();
    let out = f();
    (out, t.elapsed().as_secs_f64())
}

/// Times the dense and scanline builds of the benchmark zones and checks they agree. Run with
/// `--release --ignored --nocapture`. With `ZONAL_BENCH=<old|new>-<frac|bin>-<huc|corridor>`
/// (or `none-<frac|bin>-<zone>`, the zone alone) it builds that one only, to measure a process's
/// peak memory.
#[test]
#[ignore]
fn bench_zone_spans() {
    let window = ((0, 0), (4096, 4096));
    if let Ok(which) = std::env::var("ZONAL_BENCH") {
        let parts: Vec<&str> = which.split('-').collect();
        let g = bench_zone(parts[2]);
        let fractional = parts[1] == "frac";
        // Repeated for two seconds, so that a sampler outside sees the process's peak.
        let start = std::time::Instant::now();
        let (mut spans, mut secs, mut runs) = (Vec::new(), f64::INFINITY, 0);
        while runs == 0 || start.elapsed().as_secs_f64() < 2.0 {
            drop(std::mem::take(&mut spans));
            let (s, t) = time(|| match parts[0] {
                "old" => dense_spans(&g, window.0, window.1, false, fractional),
                "new" => zone_spans(&g, window.0, window.1, false, fractional).unwrap(),
                _ => Vec::new(),
            });
            (spans, secs, runs) = (s, secs.min(t), runs + 1);
        }
        println!("{which}: {} spans in {secs:.4} s", spans.len());
        // Alive a little longer, for the sampler's last look.
        std::thread::sleep(std::time::Duration::from_millis(500));
        return;
    }
    for name in ["huc", "corridor"] {
        let g = bench_zone(name);
        for fractional in [true, false] {
            let kind = if fractional { "fractional" } else { "binary" };
            let (old, t_old) = time(|| dense_spans(&g, window.0, window.1, false, fractional));
            let mut t_new = f64::INFINITY;
            let mut new = Vec::new();
            for _ in 0..3 {
                let (s, t) = time(|| zone_spans(&g, window.0, window.1, false, fractional).unwrap());
                t_new = t_new.min(t);
                new = s;
            }
            let worst = if fractional {
                let (o, n) = (cells(&old), cells(&new));
                let worst = o
                    .iter()
                    .map(|(c, w)| (w - n.get(c).copied().unwrap_or(0.0)).abs())
                    .chain(n.iter().map(|(c, w)| (w - o.get(c).copied().unwrap_or(0.0)).abs()))
                    .fold(0.0, f64::max);
                assert!(worst <= TOLERANCE, "{name}: worst cell difference {worst:e}");
                let (so, sn): (f64, f64) = (o.values().sum(), n.values().sum());
                println!("  {name} {kind}: area old {so:.10} new {sn:.10} (|diff| {:e})", (so - sn).abs());
                worst
            } else {
                assert_eq!(old, new, "{name}: binary spans differ");
                0.0
            };
            let span_bytes = new.len() * std::mem::size_of::<Span>();
            println!(
                "{name} {kind}: dense {t_old:.4} s, scanline {t_new:.4} s, {:.1}x; {} spans ({span_bytes} B) vs a {} B window; worst cell difference {worst:e}",
                t_old / t_new,
                new.len(),
                4096 * 4096 * if fractional { 8 } else { 1 },
            );
        }
    }
}
