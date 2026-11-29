// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Time small native GeoTIFF reads, both idle and alongside full-band reads.

#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};
#[cfg(not(target_family = "wasm"))]
use terrio::{LazyRaster, Window, WindowOptions};

#[cfg(not(target_family = "wasm"))]
fn read(reader: &mut LazyRaster, window: Window, options: &WindowOptions) -> terrio::Result<Duration> {
    let start = Instant::now();
    let _pixels = reader.read_window(window, options)?;
    Ok(start.elapsed())
}

#[cfg(not(target_family = "wasm"))]
fn latency(mut samples: Vec<Duration>) -> serde_json::Value {
    if samples.is_empty() {
        return serde_json::json!({"samples": 0, "median_ms": null, "p95_ms": null});
    }
    samples.sort_unstable();
    let ms = |percentile: usize| samples[(samples.len() * percentile).div_ceil(100usize) - 1].as_secs_f64() * 1000.0;
    serde_json::json!({"samples": samples.len(), "median_ms": ms(50), "p95_ms": ms(95)})
}

#[cfg(not(target_family = "wasm"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(2..=4).contains(&args.len()) {
        return Err("usage: thread_limit_latency GEOTIFF [default|THREADS] [FULL READS, default 5]".into());
    }
    let limit = args.get(2).filter(|v| v.as_str() != "default").map(|v| v.parse::<usize>()).transpose()?;
    let reads = args.get(3).map(|v| v.parse::<std::num::NonZeroUsize>()).transpose()?.map_or(5, std::num::NonZeroUsize::get);
    if let Some(limit) = limit {
        terrio::set_max_threads(limit)?;
    }
    terrio::block_cache::set_max_bytes(0);
    let mut small = terrio::open_raster_lazy(&args[1])?;
    let full_window = Window::full(small.width(), small.height());
    // Straddle the first internal block boundary where one exists, so the small read needs several chunks.
    let (block_cols, block_rows) = small.block_size().ok_or("expected a blocked GeoTIFF")?;
    let boundary_x = if block_cols < small.width() { block_cols } else { small.width() / 2 };
    let boundary_y = if block_rows < small.height() { block_rows } else { small.height() / 2 };
    let x = boundary_x.saturating_sub(64).min(small.width().saturating_sub(128));
    let y = boundary_y.saturating_sub(64).min(small.height().saturating_sub(128));
    let small_window = Window::new(x, y, 128.min(small.width() - x), 128.min(small.height() - y));
    let options = WindowOptions { bands: vec![1], overview: None };
    let mut warm = terrio::open_raster_lazy(&args[1])?;
    read(&mut warm, full_window, &options)?;
    drop(warm);
    read(&mut small, small_window, &options)?;
    let idle = (0..30).map(|_| read(&mut small, small_window, &options)).collect::<terrio::Result<Vec<_>>>()?;

    let start = std::sync::Barrier::new(2);
    let (full, concurrent) = std::thread::scope(|scope| -> terrio::Result<_> {
        let full = scope.spawn(|| {
            let large = terrio::open_raster_lazy(&args[1]);
            start.wait();
            let mut large = large?;
            (0..reads).map(|_| read(&mut large, full_window, &options)).collect::<terrio::Result<Vec<_>>>()
        });
        start.wait();
        let mut concurrent = Vec::new();
        // Only reads started while the full-band reader is still running count as concurrent.
        while !full.is_finished() {
            concurrent.push(read(&mut small, small_window, &options)?);
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok((full.join().expect("full reader panicked")?, concurrent))
    })?;
    println!(
        "{}",
        serde_json::json!({
            "thread_limit": limit,
            "full_band": latency(full),
            "small_idle": latency(idle),
            "small_during_full_band": latency(concurrent),
        })
    );
    Ok(())
}

#[cfg(target_family = "wasm")]
fn main() {}
