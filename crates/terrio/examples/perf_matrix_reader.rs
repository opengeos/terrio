// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The `rust` tool of `scripts/perf_matrix.py`: a case's reads through terrio's Rust API, without
//! Python, so the matrix separates the cost of the Python module from the reader's.
//!
//! `perf_matrix_reader SPEC`, SPEC a JSON object the harness's worker writes:
//! `{"kind": "raster" | "table", "src", "warm", "threads", "items": [...]}`. A raster item reads
//! `bands` (numbered from 1; all when absent) of `window` `[x, y, width, height]` (the whole
//! raster when absent) with `LazyRaster::read_window`, or into `size` `[width, height]` by nearest
//! neighbour with `LazyRaster::read_resampled` (through an overview, as GDAL's `RasterIO`); an item
//! of `windows`, a list of windows of one size, reads each in turn, its values the windows' bands
//! one after another. A
//! table item reads a GeoParquet file's rows in `bbox` with `columns` (`arrow::open_geoparquet`),
//! or runs `sql` on it (`ops::sql::query_path`, then `arrow::layer_to_arrow`).
//!
//! The program opens `warm` (the warm-up file) and reads a 64 x 64 window of it, or the whole
//! table, prints `ready` and waits for a line on standard input, while the worker evicts a cold
//! fixture and marks where the case's HTTP requests begin. It then opens `src` and reads the
//! items, timed: with `threads` above 0, that many threads each open a handle and read every
//! `threads`-th item, their opens timed as the read. It prints one JSON line: `init_s`, `open_s`
//! and `read_s`; `io`, the process's `rchar` and `read_bytes` (Linux's `/proc/self/io`) at the
//! start, after the open and after the read; and `rss_mb`, its peak resident memory (`VmHWM`).
//! Then, after the measurements, each item's values: an 8-byte little-endian length, then an
//! `.npy` array `(bands, rows, columns)` or an Arrow IPC stream. Linux only (`/proc`). It allocates
//! through `terrio::HugePageAllocator`, as the Python module and the `terrio` command do.

use std::error::Error;
use std::io::{BufRead, Write};
use std::sync::Barrier;
use std::time::Instant;

use arrow_array::{RecordBatch, RecordBatchReader};
use arrow_schema::SchemaRef;
use serde_json::{Value, json};
use terrio::arrow::GeoParquetReadOptions;
use terrio::ops::Resampling;
use terrio::ops::overview::OverviewSelection;
use terrio::raster::RasterData;
use terrio::{LazyRaster, ResampledReadOptions, Window, WindowOptions};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Large buffers backed by transparent huge pages, as in the Python package and the `terrio`
/// command: see [`terrio::HugePageAllocator`].
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: terrio::HugePageAllocator = terrio::HugePageAllocator;

/// What an item read.
enum Values {
    /// Pixels, band-major, and their `(bands, rows, columns)`: one window's, or several of the same
    /// size and type, written as one array of their bands one after another.
    Raster(Vec<(RasterData, [usize; 3])>),
    /// Rows.
    Table(SchemaRef, Vec<RecordBatch>),
}

/// An open source: a raster, or a GeoParquet file's path (each table read opens the file).
enum Handle {
    Raster(LazyRaster),
    Table(String),
}

fn open(kind: &str, path: &str) -> Result<Handle> {
    Ok(match kind {
        "raster" => Handle::Raster(terrio::open_raster_lazy(path)?),
        "table" => Handle::Table(path.to_string()),
        other => return Err(format!("unknown kind {other}").into()),
    })
}

/// The unsigned integers of an item's array `key` (`None` when absent); an error for anything else.
fn ints(item: &Value, key: &str) -> Result<Option<Vec<usize>>> {
    let Some(v) = item.get(key) else { return Ok(None) };
    let a = v.as_array().ok_or_else(|| format!("{key}: not an array: {v}"))?;
    let ints =
        a.iter().map(|x| x.as_u64().and_then(|x| usize::try_from(x).ok()).ok_or_else(|| format!("{key}: not an unsigned integer: {x}")));
    Ok(Some(ints.collect::<std::result::Result<_, _>>()?))
}

/// The `N` numbers of an item's array `key` (`None` when absent); an error for another length.
fn fixed<T: Copy, const N: usize>(key: &str, values: Option<Vec<T>>) -> Result<Option<[T; N]>> {
    values.map(|v| <[T; N]>::try_from(v).map_err(|v| format!("{key}: {} numbers, not {N}", v.len()).into())).transpose()
}

fn read(handle: &mut Handle, item: &Value) -> Result<Values> {
    match handle {
        Handle::Raster(r) => match item.get("windows") {
            Some(ws) => {
                let ws = ws.as_array().ok_or_else(|| format!("windows: not an array: {ws}"))?;
                Ok(Values::Raster(ws.iter().map(|w| read_raster(r, &json!({"window": w}))).collect::<Result<_>>()?))
            }
            None => Ok(Values::Raster(vec![read_raster(r, item)?])),
        },
        Handle::Table(path) => {
            if let Some(sql) = item.get("sql").and_then(Value::as_str) {
                let layer = terrio::ops::sql::query_path(path, sql, &Default::default())?;
                let table = terrio::arrow::layer_to_arrow(&layer, &Default::default())?;
                return Ok(Values::Table(table.schema, table.batches));
            }
            let columns = match item.get("columns") {
                Some(c) => Some(
                    c.as_array()
                        .ok_or_else(|| format!("columns: not an array: {c}"))?
                        .iter()
                        .map(|x| x.as_str().map(String::from).ok_or_else(|| format!("columns: not a string: {x}")))
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                ),
                None => None,
            };
            let bbox = match item.get("bbox") {
                Some(b) => {
                    let a = b.as_array().ok_or_else(|| format!("bbox: not an array: {b}"))?;
                    let numbers = a.iter().map(|x| x.as_f64().ok_or_else(|| format!("bbox: not a number: {x}")));
                    fixed::<f64, 4>("bbox", Some(numbers.collect::<std::result::Result<_, _>>()?))?.map(|b| (b[0], b[1], b[2], b[3]))
                }
                None => None,
            };
            let batches = terrio::arrow::open_geoparquet(path, &GeoParquetReadOptions { columns, bbox, batch_size: 65536 })?;
            let schema = batches.schema();
            Ok(Values::Table(schema, batches.collect::<std::result::Result<_, _>>()?))
        }
    }
}

/// One raster item's pixels and their `(bands, rows, columns)` (see the module's documentation).
fn read_raster(r: &mut LazyRaster, item: &Value) -> Result<(RasterData, [usize; 3])> {
    let bands = ints(item, "bands")?.unwrap_or_default();
    let window: Option<[usize; 4]> = fixed("window", ints(item, "window")?)?;
    let ds = match fixed::<usize, 2>("size", ints(item, "size")?)? {
        Some(size) => {
            let window = window.map(|w| (w[0] as f64, w[1] as f64, w[2] as f64, w[3] as f64));
            let options = ResampledReadOptions {
                bands,
                window,
                size: (size[0], size[1]),
                resampling: Resampling::Nearest,
                overview: OverviewSelection::Auto,
            };
            r.read_resampled(&options)?
        }
        None => {
            let w = window.unwrap_or([0, 0, r.width(), r.height()]);
            let window = Window { x: w[0], y: w[1], width: w[2], height: w[3] };
            r.read_window(window, &WindowOptions { bands, overview: None })?
        }
    };
    let raster = ds.raster;
    Ok((raster.data, [raster.bands, raster.rows, raster.cols]))
}

/// This process's `rchar` and `read_bytes`.
fn io() -> Result<[u64; 2]> {
    let text = std::fs::read_to_string("/proc/self/io")?;
    let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.trim().parse::<u64>().ok()).ok_or("no /proc/self/io counter");
    Ok([get("rchar:")?, get("read_bytes:")?])
}

/// This process's peak resident memory in MiB.
fn peak_mb() -> Result<f64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let kb = status.lines().find_map(|l| l.strip_prefix("VmHWM:")?.trim().strip_suffix("kB")?.trim().parse::<f64>().ok());
    Ok(kb.ok_or("no VmHWM in /proc/self/status")? / 1024.0)
}

/// An `.npy` file's header (format 1.0) for an array of `descr` and `shape`, in C order.
fn npy_header(descr: &str, shape: [usize; 3]) -> Vec<u8> {
    let dict = format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': ({}, {}, {}), }}", shape[0], shape[1], shape[2]);
    // magic (6), version (2) and length (2), then the dictionary padded with spaces and ended by a
    // newline to a multiple of 64 bytes
    let len = (10 + dict.len() + 1).next_multiple_of(64) - 10;
    let mut h = b"\x93NUMPY\x01\x00".to_vec();
    h.extend_from_slice(&(len as u16).to_le_bytes());
    h.extend_from_slice(format!("{dict:<0$}\n", len - 1).as_bytes());
    h
}

/// Runs `$body` on the values of `$data`, whatever their type, as `$v`.
macro_rules! with_values {
    ($data:expr, |$v:ident| $body:expr) => {
        match $data {
            RasterData::U8($v) => $body,
            RasterData::I8($v) => $body,
            RasterData::U16($v) => $body,
            RasterData::I16($v) => $body,
            RasterData::U32($v) => $body,
            RasterData::I32($v) => $body,
            RasterData::U64($v) => $body,
            RasterData::I64($v) => $body,
            RasterData::F32($v) => $body,
            RasterData::F64($v) => $body,
        }
    };
}

/// The `.npy` type of `data`'s values.
fn descr(data: &RasterData) -> &'static str {
    match data {
        RasterData::U8(_) => "|u1",
        RasterData::I8(_) => "|i1",
        RasterData::U16(_) => "<u2",
        RasterData::I16(_) => "<i2",
        RasterData::U32(_) => "<u4",
        RasterData::I32(_) => "<i4",
        RasterData::U64(_) => "<u8",
        RasterData::I64(_) => "<i8",
        RasterData::F32(_) => "<f4",
        RasterData::F64(_) => "<f8",
    }
}

/// Writes an item's values, as an 8-byte length and an `.npy` array or an Arrow IPC stream.
fn write_values(out: &mut impl Write, values: &Values) -> Result<()> {
    match values {
        Values::Raster(parts) => {
            let Some((first, [_, rows, cols])) = parts.first() else { return Err("an item of no windows".into()) };
            if parts.iter().any(|(d, [_, r, c])| (r, c) != (rows, cols) || descr(d) != descr(first)) {
                return Err("windows of different sizes or types".into());
            }
            let header = npy_header(descr(first), [parts.iter().map(|p| p.1[0]).sum(), *rows, *cols]);
            let bytes: usize = parts.iter().map(|(d, _)| with_values!(d, |v| std::mem::size_of_val(&v[..]))).sum();
            out.write_all(&((header.len() + bytes) as u64).to_le_bytes())?;
            out.write_all(&header)?;
            for (data, _) in parts {
                with_values!(data, |v| {
                    for chunk in v.chunks(1 << 16) {
                        out.write_all(&chunk.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>())?;
                    }
                });
            }
        }
        Values::Table(schema, batches) => {
            let mut buf = Vec::new();
            let mut w = arrow_ipc::writer::StreamWriter::try_new(&mut buf, schema)?;
            for b in batches {
                w.write(b)?;
            }
            w.finish()?;
            drop(w);
            out.write_all(&(buf.len() as u64).to_le_bytes())?;
            out.write_all(&buf)?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let ti = Instant::now();
    let spec: Value = serde_json::from_str(&std::env::args().nth(1).ok_or("usage: perf_matrix_reader SPEC")?)?;
    let field = |k: &str| spec[k].as_str().ok_or_else(|| format!("no {k} in the spec"));
    let (kind, src) = (field("kind")?, field("src")?);
    let items = spec["items"].as_array().ok_or("no items in the spec")?;
    let n_threads = spec["threads"].as_u64().unwrap_or(0) as usize;

    let mut warm = open(kind, field("warm")?)?;
    read(&mut warm, &if kind == "raster" { json!({"window": [0, 0, 64, 64]}) } else { json!({}) })?;
    drop(warm);
    let init_s = ti.elapsed().as_secs_f64();
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "ready")?;
    stdout.flush()?;
    if std::io::stdin().lock().read_line(&mut String::new())? == 0 {
        return Err("standard input closed before the read".into());
    }

    let io0 = io()?;
    let t0 = Instant::now();
    let (open_s, io1, out) = if n_threads > 0 {
        // Each thread waits for the others to start, then opens its own handle.
        let started = Barrier::new(n_threads);
        let parts: Vec<Vec<(usize, Values)>> = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..n_threads)
                .map(|k| {
                    let started = &started;
                    s.spawn(move || -> Result<Vec<(usize, Values)>> {
                        started.wait();
                        let mut h = open(kind, src)?;
                        (k..items.len()).step_by(n_threads).map(|i| Ok((i, read(&mut h, &items[i])?))).collect()
                    })
                })
                .collect();
            jobs.into_iter().map(|j| j.join().expect("a reading thread panicked")).collect::<Result<_>>()
        })?;
        let mut out: Vec<(usize, Values)> = parts.into_iter().flatten().collect();
        out.sort_by_key(|x| x.0);
        (0.0, io0, out.into_iter().map(|x| x.1).collect::<Vec<_>>())
    } else {
        let mut h = open(kind, src)?;
        let open_s = t0.elapsed().as_secs_f64();
        let io1 = io()?;
        (open_s, io1, items.iter().map(|item| read(&mut h, item)).collect::<Result<Vec<_>>>()?)
    };
    let read_s = t0.elapsed().as_secs_f64() - open_s;
    let io2 = io()?;
    let rss_mb = peak_mb()?;
    let result = json!({"init_s": init_s, "open_s": open_s, "read_s": read_s, "io": [io0, io1, io2], "rss_mb": rss_mb});
    writeln!(stdout, "{result}")?;
    let mut out_w = std::io::BufWriter::with_capacity(1 << 20, stdout);
    for values in &out {
        write_values(&mut out_w, values)?;
    }
    out_w.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{fixed, ints, npy_header};
    use serde_json::json;

    #[test]
    fn spec_arrays_of_the_wrong_length_or_type_are_errors() {
        let item = json!({"window": [0, 0, 64], "bands": [1, "2"], "size": [8, 8]});
        assert!(fixed::<usize, 4>("window", ints(&item, "window").unwrap()).unwrap_err().to_string().contains("3 numbers, not 4"));
        assert!(ints(&item, "bands").unwrap_err().to_string().contains("not an unsigned integer"));
        assert_eq!(fixed::<usize, 2>("size", ints(&item, "size").unwrap()).unwrap(), Some([8, 8]));
        assert_eq!(ints(&item, "missing").unwrap(), None);
    }

    #[test]
    fn npy_header_is_padded_to_64_bytes_and_ends_with_a_newline() {
        let h = npy_header("<u2", [1, 512, 512]);
        assert_eq!(h.len() % 64, 0);
        assert_eq!(&h[..8], b"\x93NUMPY\x01\x00");
        assert_eq!(u16::from_le_bytes([h[8], h[9]]) as usize, h.len() - 10);
        assert!(h.ends_with(b"\n"));
        assert!(std::str::from_utf8(&h[10..]).unwrap().starts_with("{'descr': '<u2', 'fortran_order': False, 'shape': (1, 512, 512), }"));
    }
}
