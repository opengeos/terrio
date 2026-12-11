// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Read a GeoTIFF whole, or copy it to a COG through the streaming writer, within a thread limit,
//! printing the wall time. Run it under a tool that reports the process's CPU time (`/usr/bin/time`
//! on Linux, a process's `TotalProcessorTime` in PowerShell): CPU time over wall time is the
//! threads the work used, at most the limit.
//!
//! ```text
//! thread_limit_cpu read GEOTIFF THREADS      # LazyRaster::read_window_with_threads, whole raster
//! thread_limit_cpu cog GEOTIFF THREADS OUT   # 512-row slabs read and given to a COG GeoTiffWriter;
//!                                           # OUT must not exist
//! ```
//!
//! The COG is DEFLATE-compressed, and `cog` runs inside `terrio::with_thread_limit(THREADS, ..)`;
//! its THREADS 0 sets no limit.

#[cfg(not(target_family = "wasm"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use terrio::{GeoTiffWriter, LazyRaster, RasterWriteOptions, Window, WindowOptions};
    let args: Vec<String> = std::env::args().collect();
    let usage = "usage: thread_limit_cpu read GEOTIFF THREADS | cog GEOTIFF THREADS OUT";
    let (mode, path, threads) = match &args[1..] {
        [mode, path, threads, ..] => (mode.as_str(), path.as_str(), threads.parse::<usize>()?),
        _ => return Err(usage.into()),
    };
    let options = WindowOptions::default();
    let start = std::time::Instant::now();
    let mut reader = LazyRaster::open(path)?;
    let (cols, rows) = (reader.width(), reader.height());
    match (mode, args.get(4)) {
        ("read", None) => {
            reader.read_window_with_threads(Window::full(cols, rows), &options, threads)?;
        }
        ("cog", Some(out)) => {
            // The writer would truncate an input given as its output, by any name.
            if std::path::Path::new(out).exists() {
                return Err(format!("{out} exists: name a new file").into());
            }
            let mut copy = || -> terrio::Result<()> {
                let write = RasterWriteOptions {
                    driver: Some(terrio::formats::RasterDriver::Cog),
                    compression: Some("DEFLATE".into()),
                    ..Default::default()
                };
                let mut writer = GeoTiffWriter::create(out, &reader.header(), &write)?;
                for y in (0..rows).step_by(512) {
                    let n = (rows - y).min(512);
                    let slab = reader.read_window(Window::new(0, y, cols, n), &options)?;
                    writer.write_rows(&slab.raster.data, n, None)?;
                }
                writer.finish()
            };
            if threads == 0 { copy() } else { terrio::with_thread_limit(threads, copy) }?
        }
        _ => return Err(usage.into()),
    }
    println!("{mode} {cols} x {rows}, {threads} thread(s): {:.3} s", start.elapsed().as_secs_f64());
    Ok(())
}

#[cfg(target_family = "wasm")]
fn main() {}
