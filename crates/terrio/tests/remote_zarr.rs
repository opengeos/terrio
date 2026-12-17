//! Zarr stores read in place over HTTP: v2 and v3 stores served from a local port (chunks read
//! only for the windows asked, consolidated metadata, sharding with range requests, missing
//! chunks, float16, the `scale_offset` and `cast_value` codecs, GDAL's `ZARR:` names).
//!
//! The tests on public cloud stores are ignored by default: run them with
//! `cargo test --test remote_zarr -- --ignored`. Their expected values come from GDAL 3.12's Zarr
//! driver (`gdallocationinfo` through `/vsis3/` and `/vsigs/`).

#![cfg(not(target_family = "wasm"))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

/// What a test server has sent: requests and body bytes.
#[derive(Clone, Default)]
struct Counter {
    requests: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    /// While set, every request is answered 401 (as a server failing or denying access).
    fail: Arc<std::sync::atomic::AtomicBool>,
    /// The paths requested, in order.
    paths: Arc<std::sync::Mutex<Vec<String>>>,
    /// Paths answered 401, whatever the other settings.
    fail_paths: Arc<std::sync::Mutex<Vec<String>>>,
    /// While set, each request waits before its answer (a distant server) until this many
    /// requests have been in flight at once, for at most 10 seconds.
    hold_for: Arc<AtomicU64>,
    /// The requests being answered, and the most at once.
    in_flight: Arc<AtomicU64>,
    most_in_flight: Arc<AtomicU64>,
    /// Milliseconds each request waits before its answer (a distant server).
    delay_ms: Arc<AtomicU64>,
    /// Each request's path, start and end, in order of arrival.
    spans: Arc<std::sync::Mutex<Vec<(String, std::time::Instant, std::time::Instant)>>>,
    /// While not 0, a range request of this many bytes from the start of an object is answered
    /// 401.
    fail_start_len: Arc<AtomicU64>,
    /// While set, the server ignores `Range` and answers 200 with the whole object (no
    /// `Content-Range`).
    ignore_ranges: Arc<std::sync::atomic::AtomicBool>,
}

impl Counter {
    fn take(&self) -> (u64, u64) {
        (self.requests.swap(0, Ordering::SeqCst), self.bytes.swap(0, Ordering::SeqCst))
    }

    /// The paths requested since the last call.
    fn take_paths(&self) -> Vec<String> {
        std::mem::take(&mut *self.paths.lock().unwrap())
    }

    /// The rounds of requests made since the last call: groups of requests in flight together,
    /// each starting after the previous group was answered. Needs `delay_ms` for requests to
    /// overlap.
    fn take_rounds(&self) -> Vec<Vec<String>> {
        let mut spans = std::mem::take(&mut *self.spans.lock().unwrap());
        spans.sort_by_key(|s| s.1);
        let mut rounds: Vec<(std::time::Instant, Vec<String>)> = Vec::new();
        for (path, start, end) in spans {
            match rounds.last_mut() {
                Some((until, paths)) if start < *until => {
                    paths.push(path);
                    *until = (*until).max(end);
                }
                _ => rounds.push((end, vec![path])),
            }
        }
        rounds.into_iter().map(|(_, paths)| paths).collect()
    }
}

/// Serves the files of `root` on a local port, with range requests (`a-b`, `a-` and `-n`) and
/// 404 for missing files. Returns the base URL and the counter.
fn serve(root: PathBuf) -> (String, Counter) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let counter = Counter::default();
    let c = counter.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let root = root.clone();
            let c = c.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    return;
                }
                let mut range: Option<(Option<u64>, Option<u64>)> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse().ok(), b.parse().ok()));
                    }
                }
                let started = std::time::Instant::now();
                c.requests.fetch_add(1, Ordering::SeqCst);
                let now = c.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                c.most_in_flight.fetch_max(now, Ordering::SeqCst);
                let hold = c.hold_for.load(Ordering::SeqCst);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while c.most_in_flight.load(Ordering::SeqCst) < hold && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::thread::sleep(std::time::Duration::from_millis(c.delay_ms.load(Ordering::SeqCst)));
                let path = first.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().trim_start_matches('/').to_string();
                // Answered (or dropped) when this guard goes.
                struct Done(Arc<AtomicU64>);
                impl Drop for Done {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _done = Done(c.in_flight.clone());
                // Ended when it is answered: a request made after the answer starts later.
                c.spans.lock().unwrap().push((path.clone(), started, std::time::Instant::now()));
                c.paths.lock().unwrap().push(path.clone());
                let start_len = c.fail_start_len.load(Ordering::SeqCst);
                let start_failed = start_len != 0 && matches!(range, Some((Some(0), Some(e))) if e + 1 == start_len);
                if c.fail.load(Ordering::SeqCst) || start_failed || c.fail_paths.lock().unwrap().contains(&path) {
                    let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                let file = root.join(&path);
                let Ok(data) = std::fs::read(&file).map_err(|_| ()).and_then(|d| if file.is_file() { Ok(d) } else { Err(()) }) else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                };
                let len = data.len() as u64;
                let ignored = c.ignore_ranges.load(Ordering::SeqCst);
                let (status, a, b) = match range.filter(|_| !ignored) {
                    None => ("200 OK", 0, len.saturating_sub(1)),
                    Some((Some(a), b)) => ("206 Partial Content", a, b.unwrap_or(len - 1).min(len - 1)),
                    Some((None, Some(n))) => ("206 Partial Content", len.saturating_sub(n), len - 1),
                    Some((None, None)) => ("200 OK", 0, len.saturating_sub(1)),
                };
                let body = if len == 0 { Vec::new() } else { data[a as usize..=b as usize].to_vec() };
                c.bytes.fetch_add(body.len() as u64, Ordering::SeqCst);
                let content_range = if ignored { String::new() } else { format!("Content-Range: bytes {a}-{b}/{len}\r\n") };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n{content_range}Connection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&[head.into_bytes(), body].concat());
            });
        }
    });
    (url, counter)
}

/// A store whose objects the caller fetches (terrio-js, with `fetch`): opening and reads run
/// again with the objects they missed, a round per level of metadata, index and chunks.
#[test]
fn stores_fetched_by_the_caller_are_read_in_rounds() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("s.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [64, 64], "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [32, 32]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0, "dimension_names": ["y", "x"],
        "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32630"},
        "codecs": [{"name": "sharding_indexed", "configuration": {
            "chunk_shape": [8, 8], "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
            "index_location": "end"}}]
    });
    let value = |r: usize, c: usize| (r * 100 + c) as u16;
    write_sharded(&store.join("a"), [64, 64], [32, 32], [8, 8], meta, |iy, ix| {
        Some((iy * 8..iy * 8 + 8).flat_map(|r| (ix * 8..ix * 8 + 8).flat_map(move |c| value(r, c).to_le_bytes())).collect())
    });
    let objects = std::sync::Arc::new(SparseObjects::new());
    let mut requests = 0;
    let first_round = std::cell::RefCell::new(Vec::new());
    let mut fetch = |objects: &SparseObjects| {
        let missing = objects.missing();
        assert!(!missing.is_empty(), "permanent error without missing objects");
        if first_round.borrow().is_empty() {
            *first_round.borrow_mut() = missing.iter().map(|(key, _)| key.clone()).collect();
        }
        for (key, range) in missing {
            requests += 1;
            let data = std::fs::read(store.join(&key)).ok().map(|b| match range {
                ObjectRange::Whole => b,
                ObjectRange::At(o, l) => b[o as usize..(o + l) as usize].to_vec(),
                ObjectRange::Suffix(n) => b[b.len() - n as usize..].to_vec(),
            });
            objects.insert(&key, range, data);
        }
    };
    let mut rounds = 0;
    let mut r = loop {
        rounds += 1;
        assert!(rounds <= 32, "fetch loop did not converge");
        match terrio::LazyRaster::from_zarr_objects(objects.clone(), "s.zarr", "a") {
            Ok(r) if !objects.has_missing() => break r,
            _ => fetch(&objects),
        }
    };
    // The root's two documents and the array's at once.
    assert_eq!(rounds, 2);
    assert!(first_round.borrow().iter().any(|k| k.ends_with("a/zarr.json")), "{:?}", first_round.borrow());
    assert_eq!((r.width(), r.height(), r.crs().epsg), (64, 64, Some(32630)));
    // A window across two shards: their indexes, then their inner chunks.
    let (window, mut rounds) = (Window::new(28, 10, 8, 4), 0);
    let w = loop {
        rounds += 1;
        assert!(rounds <= 32, "fetch loop did not converge");
        match r.read_window(window, &WindowOptions::default()) {
            Ok(w) if !objects.has_missing() => break w,
            _ => fetch(&objects),
        }
    };
    assert_eq!(rounds, 3);
    assert_eq!((w.raster.get(0, 0, 0), w.raster.get(0, 3, 7)), (value(10, 28) as f64, value(13, 35) as f64));
    // Another window of those shards: their indexes are kept, the objects held are trimmed.
    objects.trim(0);
    rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 32, "fetch loop did not converge");
        match r.read_window(Window::new(40, 12, 2, 2), &WindowOptions::default()) {
            Ok(w) if !objects.has_missing() => break assert_eq!(w.raster.get(0, 1, 1), value(13, 41) as f64),
            _ => fetch(&objects),
        }
    }
    assert_eq!(rounds, 2);
    // A Zarr v2 array (without consolidated metadata: its documents looked for one by one).
    let v2 = dir.path().join("v2.zarr");
    std::fs::create_dir_all(v2.join("b")).unwrap();
    std::fs::write(v2.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
    let zarray = r#"{"zarr_format": 2, "shape": [4, 6], "chunks": [2, 3], "dtype": "<u2", "compressor": null,
        "fill_value": 0, "order": "C", "filters": null}"#;
    std::fs::write(v2.join("b/.zarray"), zarray).unwrap();
    for (cy, cx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        let chunk: Vec<u8> = (0..2).flat_map(|r| (0..3).flat_map(move |c| value(cy * 2 + r, cx * 3 + c).to_le_bytes())).collect();
        std::fs::write(v2.join(format!("b/{cy}.{cx}")), chunk).unwrap();
    }
    let objects = std::sync::Arc::new(SparseObjects::new());
    let fetch_v2 = |objects: &SparseObjects| {
        let missing = objects.missing();
        assert!(!missing.is_empty(), "permanent error without missing objects");
        for (key, range) in missing {
            assert_eq!(range, ObjectRange::Whole);
            objects.insert(&key, range, std::fs::read(v2.join(&key)).ok());
        }
    };
    let mut rounds = 0;
    let mut r = loop {
        rounds += 1;
        assert!(rounds <= 32);
        match terrio::LazyRaster::from_zarr_objects(objects.clone(), "v2.zarr", "b") {
            Ok(r) if !objects.has_missing() => break r,
            _ => fetch_v2(&objects),
        }
    };
    rounds = 0;
    let w = loop {
        rounds += 1;
        assert!(rounds <= 32);
        match r.read_window(Window::new(2, 1, 3, 2), &WindowOptions::default()) {
            Ok(w) if !objects.has_missing() => break w,
            _ => fetch_v2(&objects),
        }
    };
    assert_eq!((w.raster.get(0, 0, 0), w.raster.get(0, 1, 2)), (value(1, 2) as f64, value(2, 4) as f64));
    assert!(requests > 0);
}

/// A read of inner chunks of one shard, from a store whose objects the caller fetches (terrio-js),
/// is sent as the native reader sends it: the shard's index, then runs of inner chunks at most
/// 4 KiB apart, each run at most 1 MiB, and never split further to fill the requests in flight.
#[test]
fn caller_fetched_shard_reads_send_the_runs_of_a_native_read() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("s.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    // One shard of 768 x 768: 9 inner chunks of 256 x 256 (128 KiB each), next to each other.
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [768, 768], "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [768, 768]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0,
        "codecs": [{"name": "sharding_indexed", "configuration": {
            "chunk_shape": [256, 256], "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
            "index_location": "end"}}]
    });
    let value = |r: usize, c: usize| (r * 7 + c) as u16;
    write_sharded(&store.join("a"), [768, 768], [768, 768], [256, 256], meta, |iy, ix| {
        Some((iy * 256..iy * 256 + 256).flat_map(|r| (ix * 256..ix * 256 + 256).flat_map(move |c| value(r, c).to_le_bytes())).collect())
    });
    // Fetches the objects missed: the parts of them asked for.
    let fetch = |objects: &SparseObjects| -> Vec<ObjectRange> {
        let missing = objects.missing();
        assert!(!missing.is_empty(), "permanent error without missing objects");
        for (key, range) in &missing {
            let data = std::fs::read(store.join(key)).ok().map(|b| match *range {
                ObjectRange::Whole => b,
                ObjectRange::At(o, l) => b[o as usize..(o + l) as usize].to_vec(),
                ObjectRange::Suffix(n) => b[b.len() - n as usize..].to_vec(),
            });
            objects.insert(key, *range, data);
        }
        missing.into_iter().map(|(_, r)| r).collect()
    };
    let objects = Arc::new(SparseObjects::new());
    let mut r = loop {
        match terrio::LazyRaster::from_zarr_objects(objects.clone(), "s.zarr", "a") {
            Ok(r) if !objects.has_missing() => break r,
            _ => drop(fetch(&objects)),
        }
    };
    // A window of two inner chunks of two rows: a run of each row's two, 128 KiB apart. Then the
    // whole array, less those four chunks, which the window kept: a run of the third chunk and one
    // of the other four, as they are next to each other.
    let k = 128 << 10;
    for (window, runs) in [
        (Window::new(100, 37, 300, 300), vec![ObjectRange::At(0, 2 * k), ObjectRange::At(3 * k, 2 * k)]),
        (Window::new(0, 0, 768, 768), vec![ObjectRange::At(2 * k, k), ObjectRange::At(5 * k, 4 * k)]),
    ] {
        let mut sent = Vec::new();
        let w = loop {
            match r.read_window(window, &WindowOptions::default()) {
                Ok(w) if !objects.has_missing() => break w,
                _ => sent.extend(fetch(&objects).into_iter().filter(|r| matches!(r, ObjectRange::At(..)))),
            }
        };
        // Inner-chunk runs are fetched concurrently across threads, so missing ranges can be
        // recorded in any order.
        sent.sort_unstable_by_key(|r| match *r {
            ObjectRange::At(offset, length) => (offset, length),
            _ => (u64::MAX, u64::MAX),
        });
        assert_eq!(sent, runs, "{window:?}");
        let (x, y) = (window.x + window.width - 1, window.y + window.height - 1);
        assert_eq!(
            (w.raster.get(0, 0, 0), w.raster.get(0, window.height as isize - 1, window.width as isize - 1)),
            (value(window.y, window.x) as f64, value(y, x) as f64)
        );
    }
}

/// Coordinate objects must arrive before the public constructor exposes a final transform.
#[test]
fn caller_fetched_coordinates_are_required_before_open_succeeds() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    let objects = Arc::new(SparseObjects::new());
    let array = |shape: &[usize]| {
        serde_json::json!({
            "zarr_format":2,"shape":shape,"chunks":shape,"dtype":"<f8",
            "compressor":null,"fill_value":null,"order":"C","filters":null
        })
    };
    let metadata = serde_json::json!({
        ".zgroup":{"zarr_format":2}, ".zattrs":{},
        "a/.zarray":array(&[2,3]),
        "a/.zattrs":{"_ARRAY_DIMENSIONS":["y","x"]},
        "x/.zarray":array(&[3]), "x/.zattrs":{"_ARRAY_DIMENSIONS":["x"],"axis":"X"},
        "y/.zarray":array(&[2]), "y/.zattrs":{"_ARRAY_DIMENSIONS":["y"],"axis":"Y"}
    });
    objects.insert(".zmetadata", ObjectRange::Whole, Some(serde_json::to_vec(&serde_json::json!({"metadata":metadata})).unwrap()));
    objects.insert("zarr.json", ObjectRange::Whole, None);
    assert!(terrio::LazyRaster::from_zarr_objects(objects.clone(), "coordinates.zarr", "a").is_err());
    assert!(objects.has_missing());
    for (key, range) in objects.missing() {
        let values: &[f64] = match key.as_str() {
            "x/0" => &[105., 115., 125.],
            "y/0" => &[195., 185.],
            _ => panic!("unexpected {key}"),
        };
        objects.insert(&key, range, Some(values.iter().flat_map(|v| v.to_le_bytes()).collect()));
    }
    let raster = terrio::LazyRaster::from_zarr_objects(objects, "coordinates.zarr", "a").unwrap();
    assert_eq!(raster.geo_transform(), [100., 10., 0., 200., 0., -10.]);
}

/// A UInt16 raster of `cols` x `rows` x `bands` with distinct values, in EPSG:32633.
fn raster(cols: usize, rows: usize, bands: usize) -> RasterDataset {
    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        x_min: 500000.0,
        y_min: 4600000.0 - rows as f64 * 10.0,
        cell_size: 10.0,
        nodata: 0.0,
        data_type: DataType::U16,
        crs: terrio::raster::CrsInfo::from_epsg(32633),
        ..Default::default()
    };
    let values: Vec<f64> = (0..cols * rows * bands).map(|i| (1 + i % 60000) as f64).collect();
    let data = terrio::raster::RasterData::from_f64_vec(DataType::U16, values);
    RasterDataset::new(Raster::from_data_native(cfg, data).unwrap(), true)
}

fn write_zarr(dir: &Path, name: &str, ds: &RasterDataset, options: &[(&str, &str)]) -> PathBuf {
    let p = dir.join(name);
    let opts = RasterWriteOptions {
        creation_options: options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    terrio::write_raster_dataset(ds, p.to_str().unwrap(), &opts).unwrap();
    p
}

#[test]
fn remote_stores_are_read_by_window() {
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(700, 500, 3);
    // Chunks of one band and 256 x 256 pixels.
    write_zarr(dir.path(), "v2.zarr", &ds, &[]);
    write_zarr(dir.path(), "v3.zarr", &ds, &[("FORMAT", "ZARR_V3")]);
    let (url, counter) = serve(dir.path().to_path_buf());
    for name in ["v2.zarr", "v3.zarr"] {
        let local = terrio::open_raster(dir.path().join(name).to_str().unwrap()).unwrap();
        let remote = format!("{url}/{name}");
        let mut r = terrio::open_raster_lazy(&remote).unwrap();
        assert!(r.is_lazy());
        assert_eq!((r.width(), r.height(), r.band_count()), (700, 500, 3));
        assert_eq!(r.geo_transform(), local.geo_transform());
        assert_eq!(r.crs().epsg, Some(32633));
        counter.take();
        // A window inside one chunk of band 2: one chunk read.
        let w = r.read_window(Window::new(110, 20, 50, 40), &WindowOptions { bands: vec![2], overview: None }).unwrap();
        let (requests, bytes) = counter.take();
        assert_eq!(requests, 1, "{name}");
        assert!(bytes <= 256 * 256 * 2 + 1024, "{name}: {bytes} bytes");
        for (r0, c0) in [(0, 0), (39, 49), (17, 3)] {
            assert_eq!(w.raster.get(0, r0, c0), local.raster.get(1, 20 + r0, 110 + c0), "{name}");
        }
        // The whole raster, through the in-memory API too.
        let all = r.read().unwrap();
        assert_eq!(all.raster.data.to_f64_vec(), local.raster.data.to_f64_vec(), "{name}");
        let Ok(terrio::Dataset::Raster(whole)) = terrio::open(&remote) else { panic!("{name}") };
        assert_eq!(whole.raster.data.to_f64_vec(), local.raster.data.to_f64_vec(), "{name}");
        // GDAL's names.
        let gdal_name = format!("ZARR:\"/vsicurl/{url}/{name}\"");
        assert_eq!(terrio::open_raster_lazy(&gdal_name).unwrap().width(), 700);
    }
}

/// Runs the test `name` again in a process of its own whose thread pool has 2 threads, unless
/// this process is that one: whether this process is.
fn on_two_threads(name: &str) -> bool {
    const CHILD: &str = "TERRIO_TEST_TWO_THREADS";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .env("RAYON_NUM_THREADS", "2")
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success() && text.contains("1 passed"), "{name} on 2 threads:\n{text}");
    false
}

/// Requests wait on the server, not on the cores: a window of many chunks keeps more requests in
/// flight than terrio's pool has threads (here 2), up to the read's limit of 32.
#[test]
fn remote_chunks_are_fetched_more_at_once_than_cores() {
    if !on_two_threads("remote_chunks_are_fetched_more_at_once_than_cores") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // A chunk per band: 40 chunks for a window of all the bands.
    let ds = raster(16, 16, 40);
    write_zarr(dir.path(), "b.zarr", &ds, &[("FORMAT", "ZARR_V3")]);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("{url}/b.zarr")).unwrap();
    counter.take();
    counter.most_in_flight.store(0, Ordering::SeqCst);
    // The server answers once 24 requests are in flight (or after 10 s): on the pool's 2
    // threads, at most 2 would be.
    counter.hold_for.store(24, Ordering::SeqCst);
    let bands: Vec<usize> = (1..=40).collect();
    let w = r.read_window(Window::new(0, 0, 16, 16), &WindowOptions { bands, overview: None }).unwrap();
    assert_eq!(counter.take().0, 40);
    let most = counter.most_in_flight.load(Ordering::SeqCst);
    assert!((24..=32).contains(&most), "{most} requests in flight at most");
    let local = terrio::open_raster(dir.path().join("b.zarr").to_str().unwrap()).unwrap();
    assert_eq!(w.raster.data.to_f64_vec(), local.raster.data.to_f64_vec());
}

/// Once a chunk's request fails, no other chunk is requested: of 96 chunks fetched 32 at a time
/// from a server answering 401, only the first 32 are asked for.
#[test]
fn remote_chunks_are_not_requested_after_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(8, 8, 96);
    write_zarr(dir.path(), "f.zarr", &ds, &[("FORMAT", "ZARR_V3")]);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("{url}/f.zarr")).unwrap();
    counter.take();
    counter.fail.store(true, Ordering::SeqCst);
    let bands: Vec<usize> = (1..=96).collect();
    let err = r.read_window(Window::new(0, 0, 8, 8), &WindowOptions { bands, overview: None }).unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    let requests = counter.take().0;
    assert!((1..=32).contains(&requests), "{requests} requests after a failure");
}

/// A metadata document that cannot be read is an error naming the failure (not "no Zarr
/// metadata"), and is not remembered as missing: the store opens once the server answers.
#[test]
fn metadata_read_failures_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_zarr(dir.path(), "v2.zarr", &raster(30, 20, 1), &[]);
    let (url, counter) = serve(dir.path().to_path_buf());
    let remote = format!("{url}/v2.zarr");
    counter.fail.store(true, Ordering::SeqCst);
    let Err(err) = terrio::open_raster_lazy(&remote) else { panic!("the server fails") };
    let err = err.to_string();
    assert!(err.contains("401"), "{err}");
    counter.fail.store(false, Ordering::SeqCst);
    assert_eq!(terrio::open_raster_lazy(&remote).unwrap().width(), 30);
    // The root's `zarr.json`, looked for beside `.zmetadata`, failing does not fail a v2 store
    // whose consolidated metadata was read.
    counter.fail_paths.lock().unwrap().push("v2.zarr/zarr.json".into());
    assert_eq!(terrio::open_raster_lazy(&remote).unwrap().width(), 30);
    counter.fail_paths.lock().unwrap().clear();
    // An array document that is not JSON (as a truncated or error body sent with 200) is
    // reported as such, not taken for a missing array, and the next open asks for it again.
    write_zarr(dir.path(), "broken.zarr", &raster(30, 20, 1), &[]);
    let store = dir.path().join("broken.zarr");
    let _ = std::fs::remove_file(store.join(".zmetadata"));
    // The data variable is named after the store.
    let good = std::fs::read(store.join("broken/.zarray")).unwrap();
    std::fs::write(store.join("broken/.zarray"), b"{\"zarr_format\": 2, \"shape\"").unwrap();
    let broken = format!("{url}/broken.zarr/broken");
    for _ in 0..2 {
        let Err(err) = terrio::open_raster_lazy(&broken) else { panic!("a broken .zarray") };
        let err = err.to_string();
        assert!(err.contains("not valid JSON"), "{err}");
    }
    std::fs::write(store.join("broken/.zarray"), good).unwrap();
    assert_eq!(terrio::open_raster_lazy(&broken).unwrap().width(), 30);
}

/// A served multiscales store (Zarr v2, without consolidated metadata) whose overview level only
/// its group could place: a group `.zattrs` answered with a page (200, not JSON), as some servers
/// answer unknown paths, counts as missing, and the level keeps the scaled transform. A group
/// `.zattrs` whose read fails drops the level, with a warning: its position is unknown.
#[test]
fn a_served_multiscales_group_answered_with_a_page_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("ms.zarr");
    let write = |p: PathBuf, v: serde_json::Value| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, v.to_string()).unwrap();
    };
    let group = |p: &Path, attrs: serde_json::Value| {
        write(p.join(".zgroup"), serde_json::json!({"zarr_format": 2}));
        write(p.join(".zattrs"), attrs);
    };
    let arr = |p: &Path, w: usize, h: usize| {
        write(
            p.join(".zarray"),
            serde_json::json!({"zarr_format": 2, "shape": [h, w], "chunks": [h, w], "dtype": "<f4", "compressor": null,
                               "fill_value": "NaN", "order": "C", "filters": null}),
        );
        write(p.join(".zattrs"), serde_json::json!({"_ARRAY_DIMENSIONS": ["y", "x"]}));
        std::fs::write(p.join("0.0"), (0..w * h).flat_map(|i| (i as f32).to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    };
    group(
        &store,
        serde_json::json!({
            "multiscales": {"layout": [
                {"asset": "r10m/b04", "spatial:shape": [4, 6], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]},
                {"asset": "r20m/b04", "derived_from": "r10m/b04", "spatial:shape": [2, 3]}
            ]},
            "proj:code": "EPSG:32633",
            "spatial:dimensions": ["y", "x"]
        }),
    );
    group(&store.join("r10m"), serde_json::json!({}));
    arr(&store.join("r10m/b04"), 6, 4);
    group(&store.join("r20m"), serde_json::json!({}));
    arr(&store.join("r20m/b04"), 3, 2);
    std::fs::write(store.join("r20m/.zattrs"), b"<html>not found</html>").unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    // Without consolidated metadata, a served store's arrays are named: the layout names them.
    let remote = format!("{url}/ms.zarr/r10m/b04");
    let _ = terrio::warnings::take();
    let r = terrio::open_raster_lazy(&remote).unwrap();
    assert_eq!(r.overviews(), [(3, 2)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let warnings = terrio::warnings::take();
    assert!(!warnings.iter().any(|w| w.contains("overview level")), "{warnings:?}");
    counter.fail_paths.lock().unwrap().push("ms.zarr/r20m/.zattrs".into());
    let r = terrio::open_raster_lazy(&remote).unwrap();
    assert!(r.overviews().is_empty());
    let warnings = terrio::warnings::take();
    assert!(warnings.iter().any(|w| w.contains("overview level") && w.contains("not used")), "{warnings:?}");
    // The warning names the store without the credentials of its URL.
    let with_userinfo = remote.replacen("://", "://user:FAKE-TOKEN@", 1);
    let r = terrio::open_raster_lazy(&with_userinfo).unwrap();
    assert!(r.overviews().is_empty());
    let warnings = terrio::warnings::take();
    let w = warnings.iter().find(|w| w.contains("overview level")).unwrap_or_else(|| panic!("{warnings:?}"));
    assert!(!w.contains("FAKE-TOKEN") && !w.contains("user:"), "{w}");
    assert!(w.contains(&remote.replace("/r10m/b04", "/r20m/b04")), "{w}");
}

/// Little-endian bytes of the CRC32C checksum (Castagnoli) of `data`.
fn crc32c(data: &[u8]) -> [u8; 4] {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
        }
    }
    (!crc).to_le_bytes()
}

/// Writes a Zarr v3 array of `shape` with shards of `shard` and inner chunks of `inner`, the
/// inner chunks' `codecs` encoding the values that `encode` gives (bytes of one inner chunk, in C
/// order; `None` leaves the inner chunk out).
fn write_sharded(
    dir: &Path,
    shape: [usize; 2],
    shard: [usize; 2],
    inner: [usize; 2],
    meta: serde_json::Value,
    encode: impl Fn(usize, usize) -> Option<Vec<u8>>,
) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    let grid = [shape[0].div_ceil(shard[0]), shape[1].div_ceil(shard[1])];
    let per = [shard[0] / inner[0], shard[1] / inner[1]];
    for sy in 0..grid[0] {
        for sx in 0..grid[1] {
            let mut body = Vec::new();
            let mut index = Vec::new();
            for iy in 0..per[0] {
                for ix in 0..per[1] {
                    match encode(sy * per[0] + iy, sx * per[1] + ix) {
                        Some(chunk) => {
                            index.extend((body.len() as u64).to_le_bytes());
                            index.extend((chunk.len() as u64).to_le_bytes());
                            body.extend(chunk);
                        }
                        None => index.extend([0xffu8; 16]),
                    }
                }
            }
            let crc = crc32c(&index);
            body.extend(index);
            body.extend(crc);
            std::fs::create_dir_all(dir.join(format!("c/{sy}"))).unwrap();
            std::fs::write(dir.join(format!("c/{sy}/{sx}")), body).unwrap();
        }
    }
}

#[test]
fn sharded_stores_read_only_the_inner_chunks_needed() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("s.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let (shape, shard, inner) = ([200usize, 300usize], [128usize, 128usize], [16usize, 16usize]);
    // UInt16 values row * 1000 + col, an inner chunk left out (fill value 7).
    let value = |r: usize, c: usize| (r * 1000 + c) as u16;
    let missing = (3, 5);
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": shape, "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": shard}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 7, "dimension_names": ["y", "x"],
        "attributes": {"spatial:dimensions": ["y", "x"], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32633"},
        "codecs": [{"name": "sharding_indexed", "configuration": {
            "chunk_shape": inner,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "gzip", "configuration": {"level": 1}}],
            "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
            "index_location": "end"}}]
    });
    write_sharded(&store.join("a"), shape, shard, inner, meta, |iy, ix| {
        if (iy, ix) == missing {
            return None;
        }
        let mut raw = Vec::new();
        for r in iy * 16..iy * 16 + 16 {
            for c in ix * 16..ix * 16 + 16 {
                raw.extend(value(r, c).to_le_bytes());
            }
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        Some(gz.finish().unwrap())
    });
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/s.zarr\":/a")).unwrap();
    assert_eq!((r.width(), r.height()), (300, 200));
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 4600000.0, 0.0, -10.0]);
    assert_eq!(r.crs().epsg, Some(32633));
    counter.take();
    // A window over four inner chunks of one shard: the index, then one request for the chunks.
    let w = r.read_window(Window::new(40, 30, 20, 10), &WindowOptions::default()).unwrap();
    let (requests, bytes) = counter.take();
    assert_eq!(requests, 2);
    let shard_size = std::fs::metadata(store.join("a/c/0/0")).unwrap().len();
    assert!(bytes < shard_size / 4, "{bytes} of {shard_size}");
    assert_eq!(w.raster.get(0, 0, 0), value(30, 40) as f64);
    assert_eq!(w.raster.get(0, 9, 19), value(39, 59) as f64);
    // Another window of the shard: its index is kept, so one request for the inner chunks.
    let w = r.read_window(Window::new(70, 90, 8, 8), &WindowOptions::default()).unwrap();
    assert_eq!(counter.take().0, 1);
    assert_eq!(w.raster.get(0, 7, 7), value(97, 77) as f64);
    // The whole array, the missing inner chunk filled.
    let all = r.read().unwrap();
    for (row, col) in [(0, 0), (199, 299), (150, 290), (48, 80), (63, 95)] {
        let expected = if (row / 16, col / 16) == missing { 7.0 } else { value(row, col) as f64 };
        assert_eq!(all.raster.get(0, row as isize, col as isize), expected, "{row} {col}");
    }
    // The same store read locally.
    let local = terrio::open_raster(store.join("a").to_str().unwrap()).unwrap();
    assert_eq!(local.raster.data.to_f64_vec(), all.raster.data.to_f64_vec());
}

/// Overlapping windows of one open array, as tiles of a grid read them: each window fetches only
/// the bytes of its own chunks, no gap between them, and a chunk a window shares with an earlier
/// one is placed from the cache, neither fetched nor decoded again. A read covering whole chunks
/// keeps none of them, so the next window fetches its chunks.
#[test]
fn overlapping_windows_fetch_their_shared_edge_chunks_once() {
    // The default size, whatever the environment sets.
    terrio::block_cache::set_max_bytes(64 << 20);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("o.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    // 256 x 256 UInt16 values row * 256 + col, in chunks of 64 x 64 stored uncompressed (8 KiB
    // each): whole in their own objects (`u`), or inner chunks of one shard (`s`).
    let value = |r: usize, c: usize| (r * 256 + c) as u16;
    let chunk = |iy: usize, ix: usize| -> Vec<u8> {
        (iy * 64..iy * 64 + 64).flat_map(|r| (ix * 64..ix * 64 + 64).flat_map(move |c| value(r, c).to_le_bytes())).collect()
    };
    let bytes_codec = serde_json::json!([{"name": "bytes", "configuration": {"endian": "little"}}]);
    let meta = |chunks: usize, codecs: serde_json::Value| {
        serde_json::json!({
            "zarr_format": 3, "node_type": "array", "shape": [256, 256], "data_type": "uint16",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [chunks, chunks]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": 0, "dimension_names": ["y", "x"],
            "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32633"},
            "codecs": codecs
        })
    };
    let sharding = serde_json::json!([{"name": "sharding_indexed", "configuration": {
        "chunk_shape": [64, 64], "codecs": bytes_codec,
        "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
        "index_location": "end"}}]);
    write_sharded(&store.join("s"), [256, 256], [256, 256], [64, 64], meta(256, sharding), |iy, ix| Some(chunk(iy, ix)));
    std::fs::create_dir_all(store.join("u")).unwrap();
    std::fs::write(store.join("u/zarr.json"), serde_json::to_vec(&meta(64, bytes_codec)).unwrap()).unwrap();
    for iy in 0..4 {
        std::fs::create_dir_all(store.join(format!("u/c/{iy}"))).unwrap();
        for ix in 0..4 {
            std::fs::write(store.join(format!("u/c/{iy}/{ix}")), chunk(iy, ix)).unwrap();
        }
    }
    let (url, counter) = serve(dir.path().to_path_buf());
    let one = 64 * 64 * 2;
    // The shard's index: 16 entries of 16 bytes and a checksum.
    let index = 16 * 16 + 4;
    for (array, first_index) in [("s", index), ("u", 0)] {
        let name = format!("ZARR:\"{url}/o.zarr\":/{array}");
        let check = |w: &RasterDataset, x: usize, y: usize| {
            for (row, col) in [(0, 0), (99, 99), (50, 7)] {
                assert_eq!(w.raster.get(0, row as isize, col as isize), value(y + row, x + col) as f64, "{array} {row} {col}");
            }
        };
        let mut r = terrio::open_raster_lazy(&name).unwrap();
        counter.take();
        // Four chunks (rows and columns 0 and 1), the chunks between them left out.
        let w = r.read_window(Window::new(10, 10, 100, 100), &WindowOptions::default()).unwrap();
        check(&w, 10, 10);
        assert_eq!(counter.take().1, (4 * one + first_index) as u64, "{array}");
        // Columns 1 and 2: column 1 was read by the first window.
        let w = r.read_window(Window::new(70, 10, 100, 100), &WindowOptions::default()).unwrap();
        check(&w, 70, 10);
        assert_eq!(counter.take().1, 2 * one as u64, "{array}");
        // A reader that has read the whole array has kept none of its chunks.
        let mut r = terrio::open_raster_lazy(&name).unwrap();
        let all = r.read().unwrap();
        assert_eq!(all.raster.get(0, 255, 255), value(255, 255) as f64);
        counter.take();
        let w = r.read_window(Window::new(10, 10, 100, 100), &WindowOptions::default()).unwrap();
        check(&w, 10, 10);
        assert_eq!(counter.take().1, 4 * one as u64, "{array}");
    }
}

/// A read of every inner chunk of a shard asks for the start of the shard (all of it when it is
/// smaller than 1 MiB) at the same time as its index, so a small shard takes one round and no
/// byte of its inner chunks is fetched twice. A window leaving inner chunks out keeps the index
/// first, then only the runs it needs.
#[test]
fn whole_shard_reads_fetch_the_shard_start_with_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("w.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    // UInt16 values row * 1000 + col, stored uncompressed in one shard of 8 x 8 inner chunks:
    // `s` of 256 x 256 (256 KiB), `l` of 1024 x 1024 (2 MiB).
    let value = |r: usize, c: usize| (r * 1000 + c) as u16;
    for (name, side) in [("s", 256usize), ("l", 1024)] {
        let inner = side / 8;
        let meta = serde_json::json!({
            "zarr_format": 3, "node_type": "array", "shape": [side, side], "data_type": "uint16",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [side, side]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": 0, "dimension_names": ["y", "x"],
            "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32633"},
            "codecs": [{"name": "sharding_indexed", "configuration": {
                "chunk_shape": [inner, inner],
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
                "index_location": "end"}}]
        });
        write_sharded(&store.join(name), [side, side], [side, side], [inner, inner], meta, |iy, ix| {
            Some(
                (iy * inner..iy * inner + inner)
                    .flat_map(|r| (ix * inner..ix * inner + inner).flat_map(move |c| value(r, c).to_le_bytes()))
                    .collect(),
            )
        });
    }
    let (url, counter) = serve(dir.path().to_path_buf());
    // The shard's index: 64 entries of 16 bytes and a checksum.
    let index = 64 * 16 + 4;
    for (name, side, whole_requests) in [("s", 256usize, 2), ("l", 1024, 3)] {
        let inner = side / 8;
        let shard_size = (side * side * 2 + index) as u64;
        let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/{name}")).unwrap();
        // Each of the first two requests waits for the other: a plan sending the index first
        // would wait out the 10 seconds.
        counter.hold_for.store(2, Ordering::SeqCst);
        counter.most_in_flight.store(0, Ordering::SeqCst);
        counter.take();
        let all = r.read().unwrap();
        counter.hold_for.store(0, Ordering::SeqCst);
        let (requests, bytes) = counter.take();
        assert!(counter.most_in_flight.load(Ordering::SeqCst) >= 2, "{name}: the index and the shard start were not in flight together");
        for (row, col) in [(0, 0), (side - 1, side - 1), (inner + 3, 2 * inner + 5)] {
            assert_eq!(all.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{name} {row} {col}");
        }
        // The shard once, and its index again (the second request of a shard under 1 MiB); the
        // 2 MiB shard: its first MiB with the index, then the second MiB.
        assert_eq!(requests, whole_requests, "{name}");
        assert_eq!(bytes, shard_size + if name == "s" { index as u64 } else { 0 }, "{name}");
        // A fresh reader's window leaving the last row of inner chunks out: the index, then runs.
        let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/{name}")).unwrap();
        counter.most_in_flight.store(0, Ordering::SeqCst);
        counter.take();
        let w = r.read_window(Window::new(0, 0, side, side - inner), &WindowOptions::default()).unwrap();
        let (requests, bytes) = counter.take();
        // One run after the index (`l` has two, in flight together): never together with the index.
        if name == "s" {
            assert_eq!(counter.most_in_flight.load(Ordering::SeqCst), 1, "{name}: a window of part of the shard asked for the index first");
        }
        assert_eq!(requests, whole_requests, "{name}");
        assert_eq!(bytes, (56 * inner * inner * 2 + index) as u64, "{name}");
        for (row, col) in [(0, 0), (side - inner - 1, side - 1)] {
            assert_eq!(w.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{name} {row} {col}");
        }
        assert_eq!(w.raster.data.to_f64_vec(), all.raster.data.to_f64_vec()[..side * (side - inner)].to_vec(), "{name}");
    }
}

/// Writes `name`, one uncompressed UInt16 shard of `side` x `side` in inner chunks of `inner`,
/// of values row * 1000 + col, in a group `dir`/w.zarr; returns the value function.
fn write_u16_shard(dir: &Path, name: &str, side: usize, inner: usize) -> impl Fn(usize, usize) -> u16 {
    let store = dir.join("w.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let value = |r: usize, c: usize| (r * 1000 + c) as u16;
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [side, side], "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [side, side]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0, "dimension_names": ["y", "x"],
        "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32633"},
        "codecs": [{"name": "sharding_indexed", "configuration": {
            "chunk_shape": [inner, inner],
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
            "index_location": "end"}}]
    });
    write_sharded(&store.join(name), [side, side], [side, side], [inner, inner], meta, |iy, ix| {
        Some(
            (iy * inner..iy * inner + inner)
                .flat_map(|r| (ix * inner..ix * inner + inner).flat_map(move |c| value(r, c).to_le_bytes()))
                .collect(),
        )
    });
    value
}

/// A language binding reads with clones when reads overlap: an index is fetched once for all of them.
#[test]
fn overlapping_reads_share_the_shard_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let value = write_u16_shard(dir.path(), "a", 256, 64);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut raster = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/a")).unwrap();
    let mut clone = raster.try_clone_pinned().expect("a clone of the open store");
    counter.take();
    let read = |r: &mut terrio::LazyRaster, x: usize| {
        let w = r.read_window(Window::new(x, 0, 32, 32), &WindowOptions::default()).unwrap();
        assert_eq!(w.raster.get(0, 5, 9), value(5, x + 9) as f64);
        counter.take().0
    };
    assert_eq!(read(&mut raster, 0), 2, "the index, then the chunk");
    assert_eq!(read(&mut clone, 128), 1, "the chunk alone");
    assert_eq!(read(&mut clone, 32), 0, "the rest of a chunk the raster read a part of");
}

/// The first MiB fetched with a shard's index is used even when a run of inner chunks goes past
/// it (9 inner chunks of 288 KiB: the second run starts inside the first MiB): only the rest of
/// the run is fetched, so the read takes the bytes of the shard once, as without the first MiB.
#[test]
fn whole_shard_reads_use_the_shard_start_for_runs_going_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let value = write_u16_shard(dir.path(), "a", 1152, 384);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/a")).unwrap();
    counter.take();
    let all = r.read().unwrap();
    let (requests, bytes) = counter.take();
    for (row, col) in [(0, 0), (1151, 1151), (700, 7), (3, 800)] {
        assert_eq!(all.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{row} {col}");
    }
    // The shard (3 x 3 inner chunks, its index of 9 entries and a checksum), once: the start and
    // the index, the rest of the second run, then the third.
    assert_eq!(bytes, (1152 * 1152 * 2 + 9 * 16 + 4) as u64);
    assert_eq!(requests, 4);
}

/// A failed request for the start of the shard, which a read does not need, leaves the read as
/// it is without it: the index, then the runs.
#[test]
fn a_failed_shard_start_request_does_not_fail_the_read() {
    let dir = tempfile::tempdir().unwrap();
    let value = write_u16_shard(dir.path(), "a", 256, 32);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/a")).unwrap();
    counter.fail_start_len.store(1 << 20, Ordering::SeqCst);
    counter.take();
    let all = r.read().unwrap();
    counter.fail_start_len.store(0, Ordering::SeqCst);
    let (requests, bytes) = counter.take();
    for (row, col) in [(0, 0), (255, 255), (40, 70)] {
        assert_eq!(all.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{row} {col}");
    }
    // The failed request, the index and one run of all the inner chunks.
    assert_eq!(requests, 3);
    assert_eq!(bytes, (256 * 256 * 2 + 64 * 16 + 4) as u64);
}

/// A store copied to a store of smaller chunks requests each of its chunks once, where strips of
/// 512 rows would request those of 2048 rows several times: for an array that is not a whole
/// number of chunks, of two bands, and the copy holds its pixels and georeferencing. Only the
/// first chunk of a band may be requested twice: the header is read from a pixel of it.
#[test]
fn a_store_copied_to_smaller_chunks_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(5000, 2500, 2);
    write_zarr(dir.path(), "s.zarr", &ds, &[("FORMAT", "ZARR_V3"), ("BLOCKSIZE", "1,2048,2048")]);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("{url}/s.zarr")).unwrap();
    counter.take_paths();
    let copy = dir.path().join("copy.zarr");
    let options = RasterWriteOptions { creation_options: vec![("BLOCKSIZE".into(), "1,512,512".into())], ..Default::default() };
    r.write(copy.to_str().unwrap(), &options).unwrap();
    let (first, mut others): (Vec<_>, Vec<_>) =
        counter.take_paths().into_iter().filter(|p| p.contains("/c/")).partition(|p| p.ends_with("/0/0"));
    assert!((2..=4).contains(&first.len()), "{first:?}");
    let requests = others.len();
    others.sort();
    others.dedup();
    assert_eq!((others.len(), requests), (10, 10));
    let copied = terrio::open_raster(copy.to_str().unwrap()).unwrap();
    assert!(copied.raster.data.to_f64_vec() == ds.raster.data.to_f64_vec(), "the copy differs");
    assert_eq!(copied.geo_transform(), ds.geo_transform());
    assert_eq!(copied.raster.crs.epsg, ds.raster.crs.epsg);
}

/// A server that ignores `Range` and answers 200 with the whole object, asked for the first MiB
/// of a shard smaller than that, still serves the read: the answer is not a part of the shard
/// that can be cut, so the read goes on without it, with the index and the runs.
#[test]
fn a_server_ignoring_ranges_still_serves_a_whole_shard_read() {
    let dir = tempfile::tempdir().unwrap();
    let value = write_u16_shard(dir.path(), "a", 256, 32);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/a")).unwrap();
    counter.ignore_ranges.store(true, Ordering::SeqCst);
    let all = r.read().unwrap();
    counter.ignore_ranges.store(false, Ordering::SeqCst);
    for (row, col) in [(0, 0), (255, 255), (40, 70)] {
        assert_eq!(all.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{row} {col}");
    }
}

/// The same server, a shard of one inner chunk of 2 MiB: the first MiB it answered with is not
/// the start of a run that a range can finish, so the run is asked for whole, as without it.
#[test]
fn a_server_ignoring_ranges_still_serves_an_inner_chunk_past_the_shard_start() {
    let dir = tempfile::tempdir().unwrap();
    let value = write_u16_shard(dir.path(), "a", 1024, 1024);
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut r = terrio::open_raster_lazy(&format!("ZARR:\"{url}/w.zarr\":/a")).unwrap();
    counter.ignore_ranges.store(true, Ordering::SeqCst);
    let all = r.read().unwrap();
    counter.ignore_ranges.store(false, Ordering::SeqCst);
    for (row, col) in [(0, 0), (1023, 1023), (500, 70)] {
        assert_eq!(all.raster.get(0, row as isize, col as isize), value(row, col) as f64, "{row} {col}");
    }
}

#[test]
fn float16_and_value_codecs() {
    let dir = tempfile::tempdir().unwrap();
    // Zarr v2 float16, as NOAA's HRRR stores are: read as Float32.
    let a = dir.path().join("h.zarr/t");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::write(dir.path().join("h.zarr/.zgroup"), r#"{"zarr_format": 2}"#).unwrap();
    std::fs::write(
        a.join(".zarray"),
        r#"{"zarr_format": 2, "shape": [3, 4], "chunks": [2, 4], "dtype": "<f2", "compressor": null, "fill_value": -10000.0, "filters": null, "order": "C"}"#,
    )
    .unwrap();
    std::fs::write(a.join(".zattrs"), r#"{"_ARRAY_DIMENSIONS": ["y", "x"]}"#).unwrap();
    let halves: Vec<f32> = vec![292.75, -1.5, 0.0, 65504.0, 1.0, 2.0, 3.0, 4.0];
    let bytes: Vec<u8> = halves.iter().flat_map(|v| half::f16::from_f32(*v).to_le_bytes()).collect();
    std::fs::write(a.join("0.0"), bytes).unwrap();
    // The second chunk is missing: fill value.
    let ds = terrio::open_raster(a.to_str().unwrap()).unwrap();
    assert_eq!(ds.raster.data_type, DataType::F32);
    assert_eq!(&ds.raster.data_f32().unwrap()[..9], &[292.75, -1.5, 0.0, 65504.0, 1.0, 2.0, 3.0, 4.0, -10000.0]);

    // Zarr v3 scale_offset and cast_value, as the EOPF GeoZarr samples store reflectances.
    let b = dir.path().join("g.zarr/b");
    std::fs::create_dir_all(b.join("c/0")).unwrap();
    std::fs::write(dir.path().join("g.zarr/zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [1, 4], "data_type": "float32",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [1, 4]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": "NaN", "dimension_names": ["y", "x"],
        "codecs": [
            {"name": "scale_offset", "configuration": {"offset": -0.1, "scale": 10000.0}},
            {"name": "cast_value", "configuration": {"data_type": "uint16", "scalar_map": {"encode": [["NaN", 0]], "decode": [[0, "NaN"]]}}},
            {"name": "bytes", "configuration": {"endian": "little"}}]
    });
    std::fs::write(b.join("zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    let stored: Vec<u8> = [0u16, 1000, 4279, 65535].iter().flat_map(|v| v.to_le_bytes()).collect();
    std::fs::write(b.join("c/0/0"), stored).unwrap();
    let ds = terrio::open_raster(b.to_str().unwrap()).unwrap();
    let v = ds.raster.data_f32().unwrap();
    // Decoded in float32 as zarr-python decodes them: stored / scale + offset.
    assert!(v[0].is_nan());
    let expected = |s: u16| (s as f32) / 10000.0f32 + (-0.1f32);
    assert_eq!(&v[1..], &[expected(1000), expected(4279), expected(65535)]);
}

#[test]
#[ignore = "reads NOAA's HRRR Zarr store on AWS S3"]
fn hrrr_on_s3_as_gdal_reads_it() {
    // SAFETY: set before any thread reads the environment in this test binary's other tests; the
    // value only turns request signing off.
    unsafe { std::env::set_var("AWS_NO_SIGN_REQUEST", "YES") };
    let name = "ZARR:\"/vsis3/hrrrzarr/sfc/20240101/20240101_00z_anl.zarr/2m_above_ground/TMP/2m_above_ground/TMP\"";
    let mut r = terrio::open_raster_lazy(name).unwrap();
    assert_eq!((r.width(), r.height()), (1799, 1059));
    // GDAL: origin (-2699020.1425, -1588806.1526), pixel size (3000, 3000): south up.
    let gt = r.geo_transform();
    assert!((gt[0] + 2_699_020.142_521_93).abs() < 1e-6 && (gt[3] - 1588193.847443336).abs() < 1e-6, "{gt:?}");
    assert_eq!(r.nodata(), Some(-10000.0));
    // gdallocationinfo -valonly ... 900 500 → 272; 0 0 → 292.75 (rows counted from the south).
    let w = r.read_window(Window::new(900, 1058 - 500, 1, 1), &WindowOptions::default()).unwrap();
    assert_eq!(w.raster.get(0, 0, 0), 272.0);
    let w = r.read_window(Window::new(0, 1058, 1, 1), &WindowOptions::default()).unwrap();
    assert_eq!(w.raster.get(0, 0, 0), 292.75);
}

#[test]
#[ignore = "reads a CMIP6 Zarr store on Google Cloud Storage"]
fn cmip6_on_gcs_as_gdal_reads_it() {
    let name = "ZARR:\"gs://cmip6/CMIP6/CMIP/NOAA-GFDL/GFDL-CM4/historical/r1i1p1f1/Amon/tas/gr1/v20180701\":/tas";
    let mut r = terrio::open_raster_lazy(name).unwrap();
    assert_eq!((r.width(), r.height(), r.band_count()), (288, 180, 1980));
    assert_eq!(r.geo_transform(), [0.0, 1.25, 0.0, 90.0, 0.0, -1.0]);
    // gdallocationinfo -valonly -b 1980 ... 100 50 → 286.898071289062 (rows from the south).
    let w = r.read_window(Window::new(100, 179 - 50, 1, 1), &WindowOptions { bands: vec![1980], overview: None }).unwrap();
    assert_eq!(w.raster.get(0, 0, 0), 286.898_07_f32 as f64);
}

/// Embeddings stored as TESSERA stores them: every band of a pixel in one chunk. Translating a
/// window of bands that are not the first ones (one year of `(time, band, y, x)`) fetches the
/// chunk once, not once per band.
#[test]
fn translated_bands_sharing_a_chunk_fetch_it_once() {
    // The default size, whatever the environment sets.
    terrio::block_cache::set_max_bytes(64 << 20);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("e.zarr");
    std::fs::create_dir_all(store.join("a/c/0/0")).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [8, 16, 16], "data_type": "int8",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [8, 16, 16]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0, "dimension_names": ["band", "y", "x"],
        "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32630"},
        "codecs": [{"name": "bytes"}]
    });
    std::fs::write(store.join("a/zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    // Band b (from 0) holds b * 10 + row.
    let chunk: Vec<u8> = (0..8).flat_map(|b| (0..16).flat_map(move |r| [(b * 10 + r) as u8; 16])).collect();
    std::fs::write(store.join("a/c/0/0/0"), chunk).unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    let mut src = terrio::open_raster_lazy(&format!("ZARR:\"{url}/e.zarr\":/a")).unwrap();
    counter.take();
    // A v3 store: no v2 document is looked for.
    let opened = counter.take_paths();
    assert!(opened.contains(&"e.zarr/a/zarr.json".to_string()), "{opened:?}");
    assert!(!opened.iter().any(|p| [".zarray", ".zattrs", ".zgroup"].iter().any(|f| p.ends_with(f))), "{opened:?}");
    let o = terrio::ops::translate::TranslateOptions { src_win: Some((2.0, 3.0, 4.0, 5.0)), bands: vec![5, 6, 7, 8], ..Default::default() };
    let out = terrio::ops::translate::translate_lazy(&mut src, &o, terrio::ops::overview::OverviewSelection::Auto).unwrap();
    assert_eq!(counter.take().0, 1);
    assert_eq!(out.raster.bands, 4);
    for k in 0..4 {
        assert_eq!(out.raster.get(k, 0, 0), ((k + 4) * 10 + 3) as f64);
        assert_eq!(out.raster.get(k, 4, 3), ((k + 4) * 10 + 7) as f64);
    }
    // Bands in another order: still the chunk once, the bands in the order asked. The reader
    // keeps the chunk, which the window covers in part, so it is not fetched again.
    let o = terrio::ops::translate::TranslateOptions { bands: vec![8, 5, 8], ..o };
    let kept = terrio::ops::translate::translate_lazy(&mut src, &o, terrio::ops::overview::OverviewSelection::Auto).unwrap();
    assert_eq!(counter.take().0, 0);
    // A reader of its own, with nothing kept: the chunk once for all the bands.
    let mut src = terrio::open_raster_lazy(&format!("ZARR:\"{url}/e.zarr\":/a")).unwrap();
    counter.take();
    let out = terrio::ops::translate::translate_lazy(&mut src, &o, terrio::ops::overview::OverviewSelection::Auto).unwrap();
    assert_eq!(counter.take().0, 1);
    assert_eq!((out.raster.get(0, 0, 0), out.raster.get(1, 0, 0)), ((7 * 10 + 3) as f64, (4 * 10 + 3) as f64));
    assert_eq!(out.raster.get(2, 0, 0), (7 * 10 + 3) as f64);
    assert_eq!(kept.raster.data.to_f64_vec(), out.raster.data.to_f64_vec());
}

#[test]
fn multidimensional_sparse_strides_fetch_only_selected_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sparse.zarr");
    std::fs::create_dir_all(root.join("a")).unwrap();
    let metadata = serde_json::json!({".zgroup":{"zarr_format":2},".zattrs":{},
        "a/.zarray":{"zarr_format":2,"shape":[1001],"chunks":[1],"dtype":"<u2","compressor":null,"fill_value":0,"order":"C","filters":null},
        "a/.zattrs":{"_ARRAY_DIMENSIONS":["x"]}});
    for (name, value) in metadata.as_object().unwrap() {
        std::fs::write(root.join(name), serde_json::to_vec(value).unwrap()).unwrap();
    }
    std::fs::write(
        root.join(".zmetadata"),
        serde_json::to_vec(&serde_json::json!({"zarr_consolidated_format":1,"metadata":metadata})).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("a/0"), 7u16.to_le_bytes()).unwrap();
    std::fs::write(root.join("a/1000"), 9u16.to_le_bytes()).unwrap();
    std::fs::write(root.join("a/500"), [1]).unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    let ds = terrio::multidim::open(&format!("{url}/sparse.zarr")).unwrap();
    counter.take();
    let result = ds.array("a").unwrap().view().slice("x", 0, 2, 1000).unwrap().read().unwrap();
    assert_eq!(result.values().unwrap(), serde_json::json!([7, 9]));
    let (requests, bytes) = counter.take();
    assert_eq!(requests, 2);
    assert_eq!(bytes, 4);
}

/// A Zarr array read with `ZarrArray` (terrio-js/zarr) reads what `LazyRaster` reads; opened
/// without the CRS engine, its CRS is the EPSG code the store names, without WKT.
#[test]
fn zarr_arrays_read_what_lazy_rasters_read() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("s.zarr");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [2, 64, 64], "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [1, 32, 32]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0, "dimension_names": ["band", "y", "x"],
        "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32630"},
        "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]
    });
    std::fs::create_dir_all(store.join("a")).unwrap();
    std::fs::write(store.join("a/zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    let value = |b: usize, r: usize, c: usize| (b * 10000 + r * 100 + c) as u16;
    for (b, cy, cx) in (0..2).flat_map(|b| (0..2).flat_map(move |cy| (0..2).map(move |cx| (b, cy, cx)))) {
        let chunk: Vec<u8> =
            (cy * 32..cy * 32 + 32).flat_map(|r| (cx * 32..cx * 32 + 32).flat_map(move |c| value(b, r, c).to_le_bytes())).collect();
        std::fs::create_dir_all(store.join(format!("a/c/{b}/{cy}"))).unwrap();
        std::fs::write(store.join(format!("a/c/{b}/{cy}/{cx}")), chunk).unwrap();
    }
    /// Runs `f` until it misses no object, fetching them from `store` in between.
    fn until<T>(objects: &SparseObjects, store: &std::path::Path, mut f: impl FnMut() -> terrio::Result<T>) -> T {
        for _ in 0..32 {
            match f() {
                Ok(v) if !objects.has_missing() => return v,
                _ => {}
            }
            for (key, range) in objects.missing() {
                assert_eq!(range, ObjectRange::Whole);
                objects.insert(&key, range, std::fs::read(store.join(&key)).ok());
            }
        }
        panic!("fetch loop did not converge");
    }
    let objects = std::sync::Arc::new(SparseObjects::new());
    let mut lean = until(&objects, &store, || terrio::ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", "a"));
    let crs = &lean.header().raster.crs;
    assert_eq!((crs.epsg, crs.wkt.as_deref()), (Some(32630), None));
    assert_eq!((lean.header().raster.cols, lean.header().raster.rows, lean.header().raster.bands), (64, 64, 2));
    assert!(lean.attributes().contains("\"proj:code\":\"EPSG:32630\""));
    let full = until(&objects, &store, || terrio::ZarrArray::open_objects(objects.clone(), "s.zarr", "a"));
    assert_eq!(full.header().raster.crs.epsg, Some(32630));
    assert!(full.header().raster.crs.wkt.is_some());
    let mut lazy = until(&objects, &store, || terrio::LazyRaster::from_zarr_objects(objects.clone(), "s.zarr", "a"));
    assert_eq!(lean.header().geo_transform(), lazy.geo_transform());
    let window = Window::new(28, 10, 8, 30);
    let got = until(&objects, &store, || lean.read(window, &[2, 1]));
    let want = until(&objects, &store, || Ok(lazy.read_window(window, &WindowOptions { bands: vec![2, 1], overview: None })?.raster.data));
    assert_eq!(got.to_f64_vec(), want.to_f64_vec());
    assert_eq!(got.get_f64(0), value(1, 10, 28) as f64);
    // A band the array lacks, band 0 and a window past its edge are errors, as for LazyRaster.
    assert!(lean.read(window, &[3]).is_err());
    assert!(lean.read(window, &[0]).is_err());
    assert!(lean.read(Window::new(60, 60, 8, 8), &[1]).is_err());
}

/// A node whose name holds `?` and `#`, in a store whose objects the caller fetches: terrio-js
/// percent-encodes each segment of the keys, so they are not refused as URL delimiters.
#[test]
fn caller_fetched_node_names_keep_url_delimiters() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    // The store's objects are held in memory, keyed as the caller sees them: Windows refuses `?`
    // in file names, so they cannot be laid out on disk.
    let meta = r#"{"zarr_format": 3, "node_type": "array", "shape": [2, 2], "data_type": "uint8", "fill_value": 0,
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [2, 2]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "codecs": [{"name": "bytes"}], "attributes": {}}"#;
    let store: std::collections::HashMap<&str, Vec<u8>> = [
        ("zarr.json", br#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#.to_vec()),
        ("a#?/zarr.json", meta.as_bytes().to_vec()),
        ("a#?/c/0/0", vec![1u8, 2, 3, 4]),
    ]
    .into_iter()
    .collect();
    let objects = Arc::new(SparseObjects::new());
    let fetch = |objects: &SparseObjects| {
        let missing = objects.missing();
        assert!(!missing.is_empty(), "permanent error without missing objects");
        for (key, range) in missing {
            assert_eq!(range, ObjectRange::Whole);
            objects.insert(&key, range, store.get(key.as_str()).cloned());
        }
    };
    let mut rounds = 0;
    let mut r = loop {
        rounds += 1;
        assert!(rounds <= 8, "fetch loop did not converge");
        match terrio::LazyRaster::from_zarr_objects(objects.clone(), "http://127.0.0.1/s.zarr", "a#?") {
            Ok(r) if !objects.has_missing() => break r,
            _ => fetch(&objects),
        }
    };
    let w = loop {
        rounds += 1;
        assert!(rounds <= 16, "fetch loop did not converge");
        match r.read_window(Window::new(0, 0, 2, 2), &WindowOptions::default()) {
            Ok(w) if !objects.has_missing() => break w,
            _ => fetch(&objects),
        }
    };
    assert_eq!((w.raster.get(0, 0, 0), w.raster.get(0, 1, 1)), (1.0, 4.0));
}

/// A store opened again in one process asks for its chunks only: the metadata documents it
/// found, and those it found missing, come from the process-wide cache that GeoTIFF and other
/// remote files use (GDAL's `/vsicurl/` file cache), until `terrio::http::clear_cache` drops them.
/// So does a v2 store without consolidated metadata, opened at its root or at its array, but for
/// its `.zmetadata`, looked for again in case the store was being written.
#[test]
fn reopened_stores_request_no_metadata_again() {
    // Alone in its process: another test's cache invalidation while a document is in flight
    // keeps that document out of the cache, and it would be requested again.
    if !on_two_threads("reopened_stores_request_no_metadata_again") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(700, 500, 3);
    write_zarr(dir.path(), "v2.zarr", &ds, &[]);
    write_zarr(dir.path(), "v3.zarr", &ds, &[("FORMAT", "ZARR_V3")]);
    let plain = write_zarr(dir.path(), "plain.zarr", &ds, &[]);
    std::fs::remove_file(plain.join(".zmetadata")).unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    let window = Window::new(110, 20, 50, 40);
    let read = |name: &str| {
        counter.take_paths();
        let mut r = terrio::open_raster_lazy(&format!("{url}/{name}")).unwrap();
        let w = r.read_window(window, &WindowOptions { bands: vec![2], overview: None }).unwrap();
        (w.raster.data.to_f64_vec(), counter.take_paths())
    };
    for name in ["v2.zarr", "v3.zarr", "plain.zarr", "plain.zarr/plain"] {
        let (first, first_paths) = read(name);
        assert!(first_paths.iter().any(|p| p.ends_with("zarr.json") || p.ends_with(".zarray")), "{name}: {first_paths:?}");
        let (again, paths) = read(name);
        assert_eq!(again, first, "{name}");
        // The chunk is data, requested again; the metadata and the coordinate arrays are not.
        let metadata: Vec<_> = paths.iter().filter(|p| p.ends_with("zarr.json") || p.contains("/.z")).collect();
        let plain = name.starts_with("plain");
        let expected: &[&str] = if plain { &["plain.zarr/.zmetadata"] } else { &[] };
        assert_eq!(metadata, expected, "{name}: metadata requested again: {paths:?}");
        // One chunk.
        assert_eq!(paths.len(), 1 + usize::from(plain), "{name}: {paths:?}");
        // Dropped by `clear_cache`, as GDAL's `VSICurlClearCache` drops its file properties.
        terrio::http::clear_cache();
        let (_, mut after_clear) = read(name);
        let mut first_paths = first_paths;
        after_clear.sort();
        first_paths.sort();
        assert_eq!(after_clear, first_paths, "{name}");
        terrio::http::clear_cache();
    }
}

/// The X and Y coordinate arrays of a store, which give its geotransform, are fetched together
/// (one round of requests, after the metadata's) and kept in the process-wide cache: opening the
/// store again requests nothing, until `terrio::http::clear_cache`. The raster is the same as the
/// local store's.
#[test]
fn coordinate_arrays_are_fetched_together_and_kept_for_reopens() {
    // Alone in its process, on two threads: other tests' cache invalidations would drop what a
    // slow request is about to store, and the fetches must overlap without a thread each.
    if !on_two_threads("coordinate_arrays_are_fetched_together_and_kept_for_reopens") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(700, 500, 1);
    write_zarr(dir.path(), "v2.zarr", &ds, &[]);
    write_zarr(dir.path(), "v3.zarr", &ds, &[("FORMAT", "ZARR_V3")]);
    let (url, counter) = serve(dir.path().to_path_buf());
    counter.delay_ms.store(250, Ordering::SeqCst);
    let is_coordinate = |p: &String| (p.contains("/X/") || p.contains("/Y/")) && (p.ends_with("/0") || p.ends_with("/c/0"));
    for name in ["v2.zarr", "v3.zarr"] {
        let local = terrio::open_raster_lazy(dir.path().join(name).to_str().unwrap()).unwrap();
        terrio::http::clear_cache();
        counter.take_rounds();
        let cold = terrio::open_raster_lazy(&format!("{url}/{name}")).unwrap();
        let rounds = counter.take_rounds();
        let coordinates: Vec<usize> = rounds.iter().enumerate().filter(|(_, r)| r.iter().any(is_coordinate)).map(|(i, _)| i).collect();
        assert_eq!(coordinates.len(), 1, "{name}: the coordinate arrays' requests span rounds: {rounds:?}");
        let both = rounds[coordinates[0]].iter().filter(|p| is_coordinate(p)).count();
        assert_eq!(both, 2, "{name}: {rounds:?}");
        // They come after the metadata's rounds, and nothing after them.
        assert_eq!(coordinates[0], rounds.len() - 1, "{name}: {rounds:?}");

        let cold_paths = counter.take_paths();
        let warm = terrio::open_raster_lazy(&format!("{url}/{name}")).unwrap();
        assert_eq!(counter.take_paths(), Vec::<String>::new(), "{name}: a reopen requested objects (the first open: {cold_paths:?})");
        for opened in [&cold, &warm] {
            assert_eq!((opened.width(), opened.height()), (local.width(), local.height()), "{name}");
            assert_eq!(opened.geo_transform(), local.geo_transform(), "{name}");
            assert_eq!(opened.crs(), local.crs(), "{name}");
        }
        terrio::http::clear_cache();
        counter.take_paths();
        terrio::open_raster_lazy(&format!("{url}/{name}")).unwrap();
        assert!(counter.take_paths().iter().any(is_coordinate), "{name}: clear_cache kept the coordinate arrays");
        terrio::http::clear_cache();
    }
}

/// A coordinate chunk that is missing, or arrives as something else than a chunk (an error page
/// sent with 200), at one open is requested again by the next: the process-wide cache keeps
/// neither, so that the store is read with its geotransform once the server answers well.
#[test]
fn a_coordinate_chunk_that_was_missing_or_corrupt_is_requested_again() {
    // Alone in its process (see `coordinate_arrays_are_fetched_together_and_kept_for_reopens`).
    if !on_two_threads("a_coordinate_chunk_that_was_missing_or_corrupt_is_requested_again") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(700, 500, 1);
    for name in ["v2.zarr", "v3.zarr"] {
        let store = write_zarr(dir.path(), name, &ds, if name == "v3.zarr" { &[("FORMAT", "ZARR_V3")] } else { &[] });
        let local = terrio::open_raster_lazy(store.to_str().unwrap()).unwrap();
        let chunk = store.join("X").join(if name == "v3.zarr" { "c/0" } else { "0" });
        let good = std::fs::read(&chunk).unwrap();
        let (url, _counter) = serve(dir.path().to_path_buf());
        let remote = format!("{url}/{name}");
        for (what, bad) in [("an error page", Some(b"<html>try later</html>".to_vec())), ("a missing chunk", None)] {
            terrio::http::clear_cache();
            match &bad {
                Some(page) => std::fs::write(&chunk, page).unwrap(),
                None => std::fs::remove_file(&chunk).unwrap(),
            }
            let broken = terrio::open_raster_lazy(&remote).unwrap();
            assert_ne!(broken.geo_transform(), local.geo_transform(), "{name}: {what}");
            std::fs::write(&chunk, &good).unwrap();
            let fixed = terrio::open_raster_lazy(&remote).unwrap();
            assert_eq!(fixed.geo_transform(), local.geo_transform(), "{name}: {what}: not requested again");
        }
        terrio::http::clear_cache();
    }
}

/// A coordinate array stored as one shard with an outer codec (`sharding_indexed`, then `gzip`)
/// is fetched as before, whole each time: only the chunks of unsharded coordinate arrays are kept
/// in the process-wide cache, so a shard rewritten on the server is read as it is by the next open.
#[test]
fn a_sharded_coordinate_array_is_not_kept_for_reopens() {
    // Alone in its process (see `coordinate_arrays_are_fetched_together_and_kept_for_reopens`).
    if !on_two_threads("a_sharded_coordinate_array_is_not_kept_for_reopens") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = write_zarr(dir.path(), "v3.zarr", &raster(700, 500, 1), &[("FORMAT", "ZARR_V3")]);
    let x = store.join("X");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(x.join("zarr.json")).unwrap()).unwrap();
    meta["codecs"] = serde_json::json!([
        {"name": "sharding_indexed", "configuration": {
            "chunk_shape": [700],
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
            "index_location": "end"}},
        {"name": "gzip", "configuration": {"level": 1}}
    ]);
    std::fs::write(x.join("zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    // The coordinates 500005 + 10 i, shifted by `shift`.
    let write_shard = |shift: f64| {
        let values: Vec<u8> = (0..700).flat_map(|i| (500005.0 + shift + 10.0 * i as f64).to_le_bytes()).collect();
        let mut index = Vec::new();
        index.extend(0u64.to_le_bytes());
        index.extend((values.len() as u64).to_le_bytes());
        let crc = crc32c(&index);
        let shard = [values, index, crc.to_vec()].concat();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&shard).unwrap();
        std::fs::write(x.join("c/0"), gz.finish().unwrap()).unwrap();
    };
    write_shard(0.0);
    let (url, counter) = serve(dir.path().to_path_buf());
    let local = terrio::open_raster_lazy(store.to_str().unwrap()).unwrap();
    assert_eq!(local.geo_transform()[0], 500000.0);
    terrio::http::clear_cache();
    let remote = format!("{url}/v3.zarr");
    assert_eq!(terrio::open_raster_lazy(&remote).unwrap().geo_transform(), local.geo_transform());
    counter.take_paths();
    write_shard(1000.0);
    let rewritten = terrio::open_raster_lazy(&remote).unwrap();
    assert_eq!(rewritten.geo_transform()[0], 501000.0, "the old shard was kept: {:?}", counter.take_paths());
    terrio::http::clear_cache();
}

/// A store opened before it exists (a reader polling for a producer's store) is found once it is
/// written: the documents an open found missing are not kept when it found no Zarr metadata.
#[test]
fn a_store_missing_at_first_open_is_found_once_written() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _counter) = serve(dir.path().to_path_buf());
    for (name, options, consolidated) in
        [("later2.zarr", &[][..], true), ("plain2.zarr", &[][..], false), ("later3.zarr", &[("FORMAT", "ZARR_V3")][..], true)]
    {
        let remote = format!("{url}/{name}");
        assert!(terrio::open_raster_lazy(&remote).is_err(), "{name}");
        let store = write_zarr(dir.path(), name, &raster(30, 20, 1), options);
        if !consolidated {
            std::fs::remove_file(store.join(".zmetadata")).unwrap();
        }
        assert_eq!(terrio::open_raster_lazy(&remote).unwrap().width(), 30, "{name}");
    }
}

/// A failed root discovery (one root probe returning 404 while the other returns 401) must not
/// retain provisional root misses: once the failure clears and a store is written, the very next
/// open finds it immediately (even when the v2 array name differs from the store basename).
#[test]
fn failed_root_discovery_does_not_retain_provisional_misses() {
    let dir = tempfile::tempdir().unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());

    // Case 1: `.zmetadata` returns 404 and `zarr.json` returns 401 -> discovery fails.
    counter.fail_paths.lock().unwrap().push("demo.zarr/zarr.json".into());
    let remote_v2 = format!("{url}/demo.zarr");
    assert!(terrio::open_raster_lazy(&remote_v2).is_err());
    counter.fail_paths.lock().unwrap().clear();
    let store_v2 = write_zarr(dir.path(), "demo.zarr", &raster(30, 20, 1), &[]);
    // Rename the data array so plain-HTTP basename fallback cannot discover it without `.zmetadata`.
    std::fs::rename(store_v2.join("demo"), store_v2.join("temperature")).unwrap();
    let meta = std::fs::read_to_string(store_v2.join(".zmetadata")).unwrap().replace("\"demo/", "\"temperature/");
    std::fs::write(store_v2.join(".zmetadata"), meta).unwrap();
    counter.take_paths();
    assert_eq!(terrio::open_raster_lazy(&remote_v2).unwrap().width(), 30);
    let paths_v2 = counter.take_paths();
    assert!(paths_v2.iter().any(|p| p == "demo.zarr/.zmetadata"), "must re-request .zmetadata: {paths_v2:?}");

    // Case 2: `.zmetadata` returns 401 and `zarr.json` returns 404 -> discovery fails.
    counter.fail_paths.lock().unwrap().push("demo3.zarr/.zmetadata".into());
    let remote_v3 = format!("{url}/demo3.zarr");
    assert!(terrio::open_raster_lazy(&remote_v3).is_err());
    counter.fail_paths.lock().unwrap().clear();
    write_zarr(dir.path(), "demo3.zarr", &raster(30, 20, 1), &[("FORMAT", "ZARR_V3")]);
    counter.take_paths();
    assert_eq!(terrio::open_raster_lazy(&remote_v3).unwrap().width(), 30);
    let paths_v3 = counter.take_paths();
    assert!(paths_v3.iter().any(|p| p == "demo3.zarr/zarr.json"), "must re-request zarr.json: {paths_v3:?}");
}

/// Writes a v2 store whose array is not named after the store, so that only its `.zmetadata`
/// names it (a plain-HTTP open without consolidated metadata does not find it).
fn write_renamed_v2(dir: &Path, name: &str) {
    let store = write_zarr(dir, name, &raster(30, 20, 1), &[]);
    let base = name.trim_end_matches(".zarr");
    std::fs::rename(store.join(base), store.join("temperature")).unwrap();
    let meta = std::fs::read_to_string(store.join(".zmetadata")).unwrap().replace(&format!("\"{base}/"), "\"temperature/");
    std::fs::write(store.join(".zmetadata"), meta).unwrap();
}

/// An open whose root documents are missing and whose next probe fails (a server error) keeps
/// none of its misses: a reader polling for a store being written finds it once it is written.
#[test]
fn a_failed_probe_keeps_no_root_miss() {
    let dir = tempfile::tempdir().unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    let remote = format!("{url}/late.zarr");
    counter.fail_paths.lock().unwrap().push("late.zarr/.zarray".into());
    assert!(terrio::open_raster_lazy(&remote).is_err());
    counter.fail_paths.lock().unwrap().clear();
    write_renamed_v2(dir.path(), "late.zarr");
    counter.take_paths();
    assert_eq!(terrio::open_raster_lazy(&remote).unwrap().width(), 30);
    let paths = counter.take_paths();
    assert!(paths.iter().any(|p| p == "late.zarr/.zmetadata"), "must re-request .zmetadata: {paths:?}");
}

/// A v2 store opened while it is written, its `.zgroup` there and its `.zmetadata` not yet, is
/// opened with its consolidated metadata once that is written: the open that fell back to probing
/// its documents does not keep `.zmetadata` missing.
#[test]
fn a_partly_written_v2_store_finds_its_zmetadata_once_written() {
    let dir = tempfile::tempdir().unwrap();
    let (url, counter) = serve(dir.path().to_path_buf());
    let remote = format!("{url}/partial.zarr");
    std::fs::create_dir(dir.path().join("partial.zarr")).unwrap();
    std::fs::write(dir.path().join("partial.zarr/.zgroup"), br#"{"zarr_format": 2}"#).unwrap();
    assert!(terrio::open_raster_lazy(&remote).is_err());
    std::fs::remove_dir_all(dir.path().join("partial.zarr")).unwrap();
    write_renamed_v2(dir.path(), "partial.zarr");
    counter.take_paths();
    assert_eq!(terrio::open_raster_lazy(&remote).unwrap().width(), 30);
    let paths = counter.take_paths();
    assert!(paths.iter().any(|p| p == "partial.zarr/.zmetadata"), "must re-request .zmetadata: {paths:?}");
}
