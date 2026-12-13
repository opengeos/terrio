//! Readers of one remote Zarr array that ask for the same chunk at once send one request between
//! them, whether they share a dataset or each opened its own.

#![cfg(not(target_family = "wasm"))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use terrio::{Window, WindowOptions};

/// Serves the files of `root` on a local port, and records the paths requested. Returns the base
/// URL and the paths. A chunk is answered once `gate` reaches `need` (the readers have all started
/// their reads, whatever the load of the machine), and `margin` later, so that a reader that is
/// slow to ask is still in time.
fn serve(root: PathBuf, gate: Arc<AtomicU64>, need: u64, margin: std::time::Duration) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = paths.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (root, seen, gate) = (root.clone(), seen.clone(), gate.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    return;
                }
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                seen.lock().unwrap().push(path.clone());
                if path.contains("/c/") {
                    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while gate.load(Ordering::SeqCst) < need && std::time::Instant::now() < until {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    std::thread::sleep(margin);
                }
                let file = root.join(&path);
                let Ok(body) = std::fs::read(&file).map_err(|_| ()).and_then(|d| if file.is_file() { Ok(d) } else { Err(()) }) else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&[head.into_bytes(), body].concat());
            });
        }
    });
    (url, paths)
}

/// 256 x 256 UInt16 values `row * 256 + col` in 64 x 64 chunks stored uncompressed, one object
/// each, under `a` of a group.
fn write_store(dir: &std::path::Path) {
    let store = dir.join("s.zarr");
    std::fs::create_dir_all(store.join("a")).unwrap();
    std::fs::write(store.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
    let meta = serde_json::json!({
        "zarr_format": 3, "node_type": "array", "shape": [256, 256], "data_type": "uint16",
        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [64, 64]}},
        "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
        "fill_value": 0, "dimension_names": ["y", "x"],
        "attributes": {"spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 4600000.0], "proj:code": "EPSG:32633"},
        "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]
    });
    std::fs::write(store.join("a/zarr.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    for iy in 0..4 {
        std::fs::create_dir_all(store.join(format!("a/c/{iy}"))).unwrap();
        for ix in 0..4 {
            let chunk: Vec<u8> = (iy * 64..iy * 64 + 64)
                .flat_map(|r| (ix * 64..ix * 64 + 64).flat_map(move |c| ((r * 256 + c) as u16).to_le_bytes()))
                .collect();
            std::fs::write(store.join(format!("a/c/{iy}/{ix}")), chunk).unwrap();
        }
    }
}

/// Threads that read a window of 100 x 100 elements over four chunks at the same moment, each
/// through a dataset of its own: each chunk is requested once, and every thread reads what a
/// single reader reads.
#[test]
fn threads_reading_the_same_chunks_at_once_request_each_once() {
    let dir = tempfile::tempdir().unwrap();
    write_store(dir.path());
    let threads = 4;
    let started = Arc::new(AtomicU64::new(0));
    let (url, paths) = serve(dir.path().to_path_buf(), started.clone(), threads as u64, std::time::Duration::from_millis(500));
    let name = format!("ZARR:\"{url}/s.zarr\":/a");
    let barrier = Arc::new(Barrier::new(threads));
    let reads = Arc::new(AtomicU64::new(0));
    let results: Vec<Vec<f64>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (name, barrier, reads, started) = (name.clone(), barrier.clone(), reads.clone(), started.clone());
                scope.spawn(move || {
                    let mut r = terrio::open_raster_lazy(&name).unwrap();
                    barrier.wait();
                    started.fetch_add(1, Ordering::SeqCst);
                    let w = r.read_window(Window::new(10, 10, 100, 100), &WindowOptions::default()).unwrap();
                    reads.fetch_add(1, Ordering::SeqCst);
                    (0..100).flat_map(|row| (0..100).map(move |col| (row, col))).map(|(row, col)| w.raster.get(0, row, col)).collect()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(reads.load(Ordering::SeqCst), threads as u64);
    let expected: Vec<f64> = (0..100usize).flat_map(|row| (0..100usize).map(move |col| ((10 + row) * 256 + 10 + col) as f64)).collect();
    for r in &results {
        assert_eq!(r, &expected);
    }
    let mut chunks: Vec<String> = paths.lock().unwrap().iter().filter(|p| p.contains("/c/")).cloned().collect();
    chunks.sort();
    let wanted = ["s.zarr/a/c/0/0", "s.zarr/a/c/0/1", "s.zarr/a/c/1/0", "s.zarr/a/c/1/1"];
    assert_eq!(chunks, wanted, "one request per chunk");
}
