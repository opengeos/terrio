// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Time small native GeoTIFF reads, both idle and alongside full-band reads.

#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};
#[cfg(not(target_family = "wasm"))]
use terrio::{LazyRaster, Window, WindowOptions};

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy)]
struct ReadSample {
    start: Instant,
    end: Instant,
}

#[cfg(not(target_family = "wasm"))]
fn read(reader: &mut LazyRaster, window: Window, options: &WindowOptions) -> terrio::Result<ReadSample> {
    let start = Instant::now();
    let _pixels = reader.read_window(window, options)?;
    Ok(ReadSample { start, end: Instant::now() })
}

/// Keep only positive-duration reads overlapping an actual full-band read, not gaps between reads.
#[cfg(not(target_family = "wasm"))]
fn overlapping_reads(samples: Vec<ReadSample>, full: &[ReadSample]) -> Vec<ReadSample> {
    samples
        .into_iter()
        .filter(|sample| {
            sample.start < sample.end
                && full.iter().any(|active| active.start < active.end && sample.start < active.end && active.start < sample.end)
        })
        .collect()
}

#[cfg(not(target_family = "wasm"))]
fn latency(samples: Vec<ReadSample>) -> serde_json::Value {
    let mut samples: Vec<Duration> = samples.into_iter().map(|sample| sample.end.duration_since(sample.start)).collect();
    if samples.is_empty() {
        return serde_json::json!({"samples": 0, "median_ms": null, "p95_ms": null});
    }
    samples.sort_unstable();
    let ms = |percentile: usize| samples[(samples.len() * percentile).div_ceil(100usize) - 1].as_secs_f64() * 1000.0;
    serde_json::json!({"samples": samples.len(), "median_ms": ms(50), "p95_ms": ms(95)})
}

#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Default,
    Global(usize),
    Scoped(usize),
}

#[cfg(not(target_family = "wasm"))]
fn parse_mode(arg: Option<&str>) -> Result<Mode, Box<dyn std::error::Error>> {
    match arg {
        None | Some("default") => Ok(Mode::Default),
        Some(value) => {
            if let Some(rest) = value.strip_prefix("scoped:") {
                let n = rest.parse::<std::num::NonZeroUsize>()?.get();
                Ok(Mode::Scoped(n))
            } else {
                Ok(Mode::Global(value.parse::<usize>()?))
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(2..=4).contains(&args.len()) {
        return Err("usage: thread_limit_latency GEOTIFF [default|THREADS|scoped:THREADS] [FULL READS, default 5]".into());
    }
    let mode = parse_mode(args.get(2).map(String::as_str))?;
    let reads = args.get(3).map(|v| v.parse::<std::num::NonZeroUsize>()).transpose()?.map_or(5, std::num::NonZeroUsize::get);
    if let Mode::Global(limit) = mode {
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
            let mut run_reads = || (0..reads).map(|_| read(&mut large, full_window, &options)).collect::<terrio::Result<Vec<_>>>();
            match mode {
                Mode::Scoped(limit) => terrio::with_thread_limit(limit, run_reads),
                Mode::Default | Mode::Global(_) => run_reads(),
            }
        });
        start.wait();
        let mut concurrent = Vec::new();
        // Collect candidates while the worker is alive; use actual read intervals after joining.
        while !full.is_finished() {
            concurrent.push(read(&mut small, small_window, &options)?);
            std::thread::sleep(Duration::from_millis(1));
        }
        let full = full.join().expect("full reader panicked")?;
        let concurrent = overlapping_reads(concurrent, &full);
        Ok((full, concurrent))
    })?;
    let (limit, scope_name) = match mode {
        Mode::Default => (None, "default"),
        Mode::Global(n) => (Some(n), "global"),
        Mode::Scoped(n) => (Some(n), "scoped"),
    };
    println!(
        "{}",
        serde_json::json!({
            "mode": scope_name,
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

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn concurrent_samples_require_actual_read_overlap() {
        let origin = Instant::now();
        let sample = |start, end| ReadSample { start: origin + Duration::from_millis(start), end: origin + Duration::from_millis(end) };
        let full = [sample(10, 20), sample(30, 40), sample(50, 50)];
        let candidates = [(0, 10), (5, 11), (11, 12), (15, 25), (20, 30), (25, 35), (35, 45), (40, 50), (31, 31)]
            .map(|(start, end)| sample(start, end))
            .to_vec();
        let retained = overlapping_reads(candidates, &full);
        let starts: Vec<_> = retained.iter().map(|sample| sample.start.duration_since(origin).as_millis()).collect();
        assert_eq!(starts, [5, 11, 15, 25, 35]);
        assert!(overlapping_reads(vec![sample(12, 13)], &[]).is_empty());
    }

    #[test]
    fn an_empty_overlap_set_has_no_latency_estimate() {
        assert_eq!(latency(Vec::new()), serde_json::json!({"samples": 0, "median_ms": null, "p95_ms": null}));
    }
}
