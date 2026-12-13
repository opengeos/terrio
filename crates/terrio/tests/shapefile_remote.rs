// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! Shapefiles read over HTTP by range requests: a bbox read uses the `.shx` for record offsets and
//! the `.qix` for the records in the box, and fetches those records and their `.dbf` rows rather
//! than the files. GDAL 3.13.3 reads a shapefile through `/vsicurl/` the same way.

#![cfg(all(feature = "remote", not(target_family = "wasm")))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorOpenOptions};

const POINTS: usize = 30_000;
const WGS84_PRJ: &str = "GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]]";

#[derive(Clone, Default)]
struct Counter {
    requests: Arc<AtomicU64>,
    bytes: Arc<AtomicU64>,
    paths: Arc<std::sync::Mutex<Vec<String>>>,
    /// Files answered with this status instead of their bytes.
    failing: Arc<std::sync::Mutex<Vec<(String, u16)>>>,
    /// Files whose requests for bytes from an offset on (those of a read by range, not of a
    /// download's first and following requests) are answered with this status: `(file, status,
    /// offset)`.
    failing_ranges: Arc<std::sync::Mutex<Vec<(String, u16, u64)>>>,
    /// Files whose responses of more than this many bytes stop after them, the connection closed
    /// short of the length they announce.
    cut: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
}

impl Counter {
    /// The requests and body bytes sent, and the paths requested, since the last call.
    fn take(&self) -> (u64, u64, Vec<String>) {
        (self.requests.swap(0, Ordering::SeqCst), self.bytes.swap(0, Ordering::SeqCst), std::mem::take(&mut *self.paths.lock().unwrap()))
    }
}

/// Reads `rel_path` beneath `root` only if every path component matches the on-disk filename
/// case-sensitively, so the test HTTP server behaves like a case-sensitive remote host on macOS
/// APFS and Windows NTFS as well as Linux.
fn read_exact_case(root: &Path, rel_path: &str) -> std::io::Result<Vec<u8>> {
    let mut current = root.to_path_buf();
    for part in rel_path.split('/').filter(|s| !s.is_empty()) {
        let target = std::ffi::OsStr::new(part);
        let found = std::fs::read_dir(&current)?
            .filter_map(std::result::Result::ok)
            .find(|entry| entry.file_name() == target)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        current = found.path();
    }
    std::fs::read(current)
}

/// Serves the files of `root` with range requests, answering 404 for files that are not there.
fn serve(root: PathBuf) -> (String, Counter) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let counter = Counter::default();
    let seen = counter.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (root, seen) = (root.clone(), seen.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    return;
                }
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse::<u64>().ok(), b.parse::<u64>().ok()));
                    }
                }
                seen.requests.fetch_add(1, Ordering::SeqCst);
                let path = first.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap().trim_start_matches('/').to_string();
                seen.paths.lock().unwrap().push(path.clone());
                let failing = seen.failing.lock().unwrap().iter().find(|(p, _)| *p == path).map(|(_, status)| *status);
                let start = range.and_then(|(start, _)| start).unwrap_or(0);
                let failing = failing.or_else(|| {
                    let ranges = seen.failing_ranges.lock().unwrap();
                    ranges.iter().find(|(p, _, from)| *p == path && start >= *from && start > 0).map(|(_, status, _)| *status)
                });
                if let Some(status) = failing {
                    let _ =
                        stream.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
                    return;
                }
                let Ok(data) = read_exact_case(&root, &path) else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                };
                let len = data.len() as u64;
                let (status, a, b) = match range {
                    Some((Some(a), b)) if a < len => ("206 Partial Content", a, b.unwrap_or(len - 1).min(len - 1)),
                    _ => ("200 OK", 0, len.saturating_sub(1)),
                };
                let mut body = if len == 0 { Vec::new() } else { data[a as usize..=b as usize].to_vec() };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{len}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if let Some(&(_, keep)) = seen.cut.lock().unwrap().iter().find(|(p, _)| *p == path) {
                    body.truncate(keep);
                }
                seen.bytes.fetch_add(body.len() as u64, Ordering::SeqCst);
                let _ = stream.write_all(&[head.into_bytes(), body].concat());
            });
        }
    });
    (url, counter)
}

/// One node of a `.qix`: the ids it holds and its children, with the bounds of its shapes.
fn qix_node(bounds: &[[f64; 4]], lo: usize, hi: usize) -> Vec<u8> {
    let union = bounds[lo..hi]
        .iter()
        .fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |u, b| [u[0].min(b[0]), u[1].min(b[1]), u[2].max(b[2]), u[3].max(b[3])]);
    let (ids, children): (Vec<i32>, Vec<Vec<u8>>) = if hi - lo <= 256 {
        ((lo as i32..hi as i32).collect(), Vec::new())
    } else {
        let step = (hi - lo).div_ceil(16);
        (Vec::new(), (lo..hi).step_by(step).map(|a| qix_node(bounds, a, (a + step).min(hi))).collect())
    };
    let child_bytes: Vec<u8> = children.concat();
    let mut out = (child_bytes.len() as i32).to_le_bytes().to_vec();
    union.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
    out.extend_from_slice(&(ids.len() as i32).to_le_bytes());
    ids.iter().for_each(|id| out.extend_from_slice(&id.to_le_bytes()));
    out.extend_from_slice(&(children.len() as i32).to_le_bytes());
    out.extend_from_slice(&child_bytes);
    out
}

/// A `.qix` quadtree (little-endian) of points whose ids run along x.
fn qix(points: &[(f64, f64)]) -> Vec<u8> {
    let bounds: Vec<[f64; 4]> = points.iter().map(|&(x, y)| [x, y, x, y]).collect();
    let mut out = vec![b'S', b'Q', b'T', 1, 1, 0, 0, 0];
    out.extend_from_slice(&(points.len() as u32).to_le_bytes());
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&qix_node(&bounds, 0, points.len()));
    out
}

/// Writes `points.shp` and its sidecars (a `.qix` too, when asked) in a new directory: `POINTS`
/// points along x, an integer and a text field, a `.prj`, and slot 5050 deleted.
fn fixture(with_qix: bool) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("points.shp");
    let mut layer = Layer::new("points");
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    layer.add_field(FieldDef::new("name", FieldType::Text));
    let points: Vec<(f64, f64)> = (0..POINTS).map(|i| (i as f64 / 100.0, (i % 50) as f64)).collect();
    for (i, &(x, y)) in points.iter().enumerate() {
        layer.push(Feature {
            fid: i as u64,
            geometry: Some(Geometry::point(x, y)),
            attributes: vec![FieldValue::Integer(i as i64), FieldValue::Text(format!("point {i}"))],
        });
    }
    terrio::write_vector(&[layer], path.to_str().unwrap(), &Default::default()).unwrap();
    std::fs::write(directory.path().join("points.prj"), WGS84_PRJ).unwrap();
    let dbf = directory.path().join("points.dbf");
    let mut bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    bytes[header + 5050 * record] = b'*';
    std::fs::write(dbf, bytes).unwrap();
    if with_qix {
        std::fs::write(directory.path().join("points.qix"), qix(&points)).unwrap();
    }
    directory
}

fn size(directory: &Path, ext: &str) -> u64 {
    std::fs::metadata(directory.join(format!("points.{ext}"))).map_or(0, |m| m.len())
}

type Key = (u64, Option<Geometry>, Vec<FieldValue>);

fn keys(layer: &Layer) -> Vec<Key> {
    layer.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect()
}

const BOXES: [(f64, f64, f64, f64); 4] = [
    (50.0, 0.0, 51.0, 49.0),    // 101 points, one of them deleted
    (50.5, 10.0, 52.0, 20.0),   // a part of the strips it touches
    (-5.0, -5.0, 400.0, 99.0),  // every point
    (1000.0, 0.0, 1001.0, 1.0), // none
];

/// The remote read of `bbox` with `skip` and `max` equals the local one, eagerly and as a stream.
fn assert_same_as_local(directory: &Path, url: &str, label: &str) {
    for bbox in BOXES {
        for (skip, max) in [(0, None), (3, Some(10)), (0, Some(0)), (90, Some(50))] {
            let options = VectorOpenOptions { spatial_filter: Some(bbox), skip_features: skip, max_features: max, ..Default::default() };
            let local = terrio::open_vector(directory.join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
            let remote = terrio::open_vector(url, &options).unwrap().layers.remove(0);
            let context = format!("{label} {bbox:?} {skip}/{max:?}");
            assert_eq!(keys(&remote), keys(&local), "{context}");
            assert_eq!(remote.name, local.name, "{context}");
            assert_eq!(remote.crs_epsg(), local.crs_epsg(), "{context}");
            assert_eq!(remote.schema.fields().len(), local.schema.fields().len(), "{context}");
            let streamed = terrio::stream::open_layers(url, &options, 64).unwrap().remove(0).read_all().unwrap();
            assert_eq!(keys(&streamed), keys(&local), "{context} streamed");
        }
    }
}

#[test]
fn a_remote_bbox_read_fetches_the_records_it_finds_and_not_the_files() {
    let directory = fixture(true);
    let (base, counter) = serve(directory.path().to_path_buf());
    let url = format!("{base}/points.shp");
    let (shp, dbf) = (size(directory.path(), "shp"), size(directory.path(), "dbf"));
    assert!(shp + dbf > 1_500_000, "{shp} {dbf}");

    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let layer = terrio::open_vector(&url, &options).unwrap().layers.remove(0);
    // 101 points in the box, one of them deleted.
    assert_eq!(layer.features.len(), 100);
    let (requests, bytes, paths) = counter.take();
    for ext in ["shp", "shx", "dbf", "qix", "prj", "cpg"] {
        assert!(paths.contains(&format!("points.{ext}")), "points.{ext} not requested: {paths:?}");
    }
    assert!(bytes * 10 < shp + dbf, "{bytes} bytes for a read of 101 of {POINTS} points ({} in the files)", shp + dbf);
    assert!(requests < 40, "{requests} requests: {paths:?}");

    // A box that holds every point costs more in requests than the files do: the `.shp` and `.dbf`
    // are streamed whole, on top of the `.qix` that was read to find that out, and not the `.shx`
    // entries too: a cold read (a server of its own) sends the stream's requests and its bytes,
    // the first bytes of each file and the `.qix` once more.
    let (base, counter) = serve(directory.path().to_path_buf());
    let everything = VectorOpenOptions { spatial_filter: Some(BOXES[2]), ..Default::default() };
    let layer = terrio::open_vector(&format!("{base}/points.shp"), &everything).unwrap().layers.remove(0);
    assert_eq!(layer.features.len(), POINTS - 1);
    let (requests, bytes, _) = counter.take();
    let files = shp + dbf;
    assert!(bytes >= files, "{bytes} bytes");
    assert!(bytes < files + size(directory.path(), "qix") + 64 * 1024, "{bytes} bytes for files of {files}");
    assert!(requests < 25, "{requests} requests");

    assert_same_as_local(directory.path(), &url, "qix");
}

#[test]
fn a_remote_bbox_read_without_a_usable_qix_or_shx_is_the_local_read() {
    let without = fixture(false);
    let no_shx = fixture(true);
    std::fs::remove_file(no_shx.path().join("points.shx")).unwrap();
    let stale = fixture(true);
    // A `.qix` for another number of shapes is not used.
    std::fs::write(stale.path().join("points.qix"), qix(&(0..POINTS - 1).map(|i| (i as f64 / 100.0, (i % 50) as f64)).collect::<Vec<_>>()))
        .unwrap();
    for (label, directory) in [("no qix", &without), ("no shx", &no_shx), ("stale qix", &stale)] {
        let (base, _) = serve(directory.path().to_path_buf());
        assert_same_as_local(directory.path(), &format!("{base}/points.shp"), label);
    }
}

#[test]
fn listing_the_layers_of_a_remote_shapefile_requests_its_first_bytes() {
    let directory = fixture(true);
    let (base, counter) = serve(directory.path().to_path_buf());
    assert_eq!(terrio::list_layers(&format!("{base}/points.shp")).unwrap(), ["points"]);
    let (requests, bytes, paths) = counter.take();
    assert_eq!((requests, paths), (1, vec!["points.shp".to_string()]));
    assert!(bytes <= 16 << 10, "{bytes} bytes");
}

#[test]
fn a_spat_rectangle_is_given_to_the_read_of_a_shapefile_at_a_url_only() {
    let options = terrio::ops::vector_filter::VectorTranslateOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    assert_eq!(options.read_filter("https://example.test/data/points.shp?token=1"), Some(BOXES[0]));
    assert_eq!(options.read_filter("s3://bucket/points.shp"), Some(BOXES[0]));
    assert_eq!(options.read_filter("points.shp"), None);
    assert_eq!(options.read_filter("/vsizip//vsicurl/https://example.test/points.zip/points.shp"), None);
}

#[test]
fn a_remote_bbox_read_without_a_qix_costs_the_download_and_one_probe() {
    let directory = fixture(false);
    // The whole read, on a server of its own (the files are cached by URL): the download alone.
    let (base, counter) = serve(directory.path().to_path_buf());
    terrio::open_vector(&format!("{base}/points.shp"), &VectorOpenOptions::default()).unwrap();
    let (downloaded, bytes, _) = counter.take();
    let (base, counter) = serve(directory.path().to_path_buf());
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let layer = terrio::open_vector(&format!("{base}/points.shp"), &options).unwrap().layers.remove(0);
    assert_eq!(layer.features.len(), 100);
    let (requests, probed_bytes, paths) = counter.take();
    // The `.qix` is asked for first, alone, and no other file is opened for the read it ends.
    assert_eq!(paths[0], "points.qix", "{paths:?}");
    assert_eq!(requests, downloaded + 1, "{paths:?}");
    assert!(probed_bytes <= bytes, "{probed_bytes} against {bytes}");
}

/// The read of `BOXES[0]` of the fixture's files, those of `directory` less `without`: what the
/// download of the files gives (and main with it) when `without` is missing or failed.
fn read_without(without: &str) -> Layer {
    let directory = fixture(true);
    std::fs::remove_file(directory.path().join(format!("points.{without}"))).unwrap();
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    terrio::open_vector(directory.path().join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0)
}

#[test]
fn a_sidecar_that_fails_or_is_missing_gives_the_download_s_result() {
    let directory = fixture(true);
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let sidecars = ["shx", "dbf", "prj", "cpg", "qix"];
    let expected: Vec<Layer> = sidecars.iter().map(|ext| read_without(ext)).collect();
    // The files of one server fail one by one, with each status a server may answer. The ranged
    // read gives up on any failure, and the files are downloaded as for any shapefile: a file
    // that failed is read without it, as main reads it (a 503 for the `.dbf` too).
    std::thread::scope(|scope| {
        for (k, ext) in sidecars.iter().enumerate() {
            for status in [404, 403, 410, 503] {
                let (directory, options, expected) = (directory.path(), &options, &expected[k]);
                scope.spawn(move || {
                    let (base, counter) = serve(directory.to_path_buf());
                    counter.failing.lock().unwrap().push((format!("points.{ext}"), status));
                    let url = format!("{base}/points.shp");
                    let layer = terrio::open_vector(&url, options).unwrap().layers.remove(0);
                    assert_eq!(keys(&layer), keys(expected), "{ext} {status}");
                    assert_eq!(layer.crs_epsg(), expected.crs_epsg(), "{ext} {status}");
                    // Read by range where the failed file is one a read does without: a `.prj` or a
                    // `.cpg` that is missing (404, or 403 as S3 says it).
                    let ranged = matches!((*ext, status), ("prj" | "cpg", 404 | 403));
                    let (_, bytes, _) = counter.take();
                    assert_eq!(bytes < 400_000, ranged, "{ext} {status}: {bytes} bytes");
                    // A read of the whole shapefile is the download's, whatever failed.
                    if *ext == "dbf" {
                        let whole = terrio::open_vector(&url, &VectorOpenOptions::default()).unwrap().layers.remove(0);
                        assert_eq!(whole.features.len(), POINTS, "{ext} {status}");
                        assert!(whole.features[0].attributes.iter().all(|v| matches!(v, FieldValue::Null)), "{ext} {status}");
                    }
                });
            }
        }
    });
}

#[test]
fn a_failure_of_a_request_for_bytes_of_a_read_by_range_gives_the_download_s_result() {
    let directory = fixture(true);
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let local = terrio::open_vector(directory.path().join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
    let shp_and_dbf = size(directory.path(), "shp") + size(directory.path(), "dbf");
    // The `.qix` nodes, the `.shx` entries, the `.shp` records, the `.dbf` rows.
    for ext in ["qix", "shx", "shp", "dbf"] {
        let (base, counter) = serve(directory.path().to_path_buf());
        // The `.qix` is not downloaded: its nodes fail from the second block; the others from 32 KiB
        // (the download's own requests start at 16 KiB).
        let from = if ext == "qix" { 1 } else { 32768 };
        counter.failing_ranges.lock().unwrap().push((format!("points.{ext}"), 403, from));
        let layer = terrio::open_vector(&format!("{base}/points.shp"), &options).unwrap().layers.remove(0);
        assert_eq!(keys(&layer), keys(&local), "{ext}");
        let (_, bytes, _) = counter.take();
        assert!(bytes >= shp_and_dbf, "{ext}: {bytes} bytes");
    }
}

#[test]
fn the_sidecars_of_an_upper_case_shapefile_are_upper_case() {
    let directory = fixture(true);
    for ext in ["shp", "shx", "dbf", "prj", "qix"] {
        std::fs::rename(directory.path().join(format!("points.{ext}")), directory.path().join(format!("POINTS.{}", ext.to_uppercase())))
            .unwrap();
    }
    let (base, counter) = serve(directory.path().to_path_buf());
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let local = terrio::open_vector(directory.path().join("POINTS.SHP").to_str().unwrap(), &options).unwrap().layers.remove(0);
    assert_eq!(local.features.len(), 100);
    let remote = terrio::open_vector(&format!("{base}/POINTS.SHP"), &options).unwrap().layers.remove(0);
    // Attributes and CRS are those of the files, not nulls and none, and the `.qix` was used.
    assert_eq!(keys(&remote), keys(&local));
    assert_eq!(remote.crs_epsg(), local.crs_epsg());
    assert!(remote.crs_epsg().is_some());
    let (_, bytes, paths) = counter.take();
    assert!(paths.contains(&"POINTS.QIX".to_string()), "{paths:?}");
    assert!(bytes < 400_000, "{bytes} bytes");
}

#[test]
fn an_upper_case_shp_with_lower_case_sidecars_is_downloaded_as_main_downloads_it() {
    let directory = fixture(true);
    for ext in ["shp", "shx", "dbf", "prj", "qix"] {
        let name = if ext == "shp" { "POINTS.SHP".to_string() } else { format!("POINTS.{ext}") };
        std::fs::rename(directory.path().join(format!("points.{ext}")), directory.path().join(name)).unwrap();
    }
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let local = terrio::open_vector(directory.path().join("POINTS.SHP").to_str().unwrap(), &options).unwrap().layers.remove(0);
    let (base, counter) = serve(directory.path().to_path_buf());
    let remote = terrio::open_vector(&format!("{base}/POINTS.SHP"), &options).unwrap().layers.remove(0);
    assert_eq!(keys(&remote), keys(&local));
    assert_eq!(remote.crs_epsg(), local.crs_epsg());
    // The `.QIX` is not there: the files are downloaded, the sidecars by their lower case names.
    let (_, bytes, paths) = counter.take();
    assert!(paths.contains(&"POINTS.QIX".to_string()) && paths.contains(&"POINTS.dbf".to_string()), "{paths:?}");
    assert!(bytes >= 3_500_000, "{bytes}");
}

#[test]
fn errors_name_the_dataset_without_its_query() {
    let directory = fixture(true);
    std::fs::write(directory.path().join("fake.shp"), vec![b'x'; 5000]).unwrap();
    std::fs::write(directory.path().join("short.shp"), std::fs::read(directory.path().join("points.shp")).unwrap()).unwrap();
    std::fs::write(directory.path().join("short.qix"), std::fs::read(directory.path().join("points.qix")).unwrap()).unwrap();
    std::fs::write(directory.path().join("short.shx"), std::fs::read(directory.path().join("points.shx")).unwrap()).unwrap();
    std::fs::write(directory.path().join("short.dbf"), vec![0u8; 10]).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    for name in ["fake", "short"] {
        let error = terrio::open_vector(&format!("{base}/{name}.shp?sig=secret"), &options).unwrap_err().to_string();
        assert!(error.contains(&format!("{name}.shp")) && !error.contains("secret"), "{name}: {error}");
    }
}

/// Replaces the text of the first record's `name` with a byte that means `é` in Latin-1 only.
fn latin1_name(directory: &Path) {
    let dbf = directory.join("points.dbf");
    let mut bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    let at = bytes[header..header + record].windows(5).position(|w| w == b"point").unwrap() + header;
    bytes[at] = 0xE9;
    std::fs::write(dbf, bytes).unwrap();
}

#[test]
fn a_remote_bbox_read_decodes_text_as_the_cpg_or_the_language_driver_says() {
    for (label, cpg, ldid) in [("cpg", Some("LATIN1"), 0u8), ("language driver", None, 3u8), ("none", None, 0)] {
        let directory = fixture(true);
        latin1_name(directory.path());
        // The writer always writes a `.cpg` (UTF-8): a case without one must not have it.
        std::fs::remove_file(directory.path().join("points.cpg")).ok();
        if let Some(cpg) = cpg {
            std::fs::write(directory.path().join("points.cpg"), cpg).unwrap();
        }
        let dbf = directory.path().join("points.dbf");
        let mut bytes = std::fs::read(&dbf).unwrap();
        bytes[29] = ldid;
        std::fs::write(dbf, bytes).unwrap();
        let (base, _) = serve(directory.path().to_path_buf());
        let url = format!("{base}/points.shp");
        let options = VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 1.0, 100.0)), max_features: Some(3), ..Default::default() };
        let local = terrio::open_vector(directory.path().join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
        let remote = terrio::open_vector(&url, &options).unwrap().layers.remove(0);
        assert_eq!(keys(&remote), keys(&local), "{label}");
        let FieldValue::Text(name) = &remote.features[0].attributes[1] else { panic!("{label}: no name") };
        assert!(name.starts_with('\u{e9}'), "{label}: {name:?}");
    }
}

#[test]
fn a_remote_bbox_read_respects_encoding_override_and_bom_cpg() {
    let directory = fixture(true);
    // Replace the first record's `point` prefix with CP1252 `€uro` (`0x80 75 72 6F 20`) and leave
    // the writer's conflicting UTF-8 `.cpg` in place.
    let dbf = directory.path().join("points.dbf");
    let mut bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    let at = bytes[header..header + record].windows(5).position(|w| w == b"point").unwrap() + header;
    bytes[at..at + 5].copy_from_slice(b"\x80uro ");
    bytes[29] = 0;
    std::fs::write(&dbf, &bytes).unwrap();

    let (base, counter) = serve(directory.path().to_path_buf());
    let url = format!("{base}/points.shp");

    // Explicit ENCODING=CP1252 overrides the conflicting UTF-8 `.cpg` and still reads by range.
    let mut options = VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 1.0, 100.0)), max_features: Some(3), ..Default::default() };
    assert!(options.set("ENCODING", "CP1252").unwrap());
    let (res, encodings) = terrio::vector::with_declared_encodings(|| terrio::open_vector(&url, &options));
    let remote = res.unwrap().layers.remove(0);
    let (_, transferred, _) = counter.take();
    assert!(transferred < 400_000, "{transferred} bytes: expected range read");
    assert_eq!(encodings, vec![("points".to_string(), "UTF-8")]);
    let FieldValue::Text(name) = &remote.features[0].attributes[1] else { panic!("no name") };
    assert!(name.starts_with("€uro"), "{name:?}");

    // Invalid explicit encoding override fails immediately without transferring the remote files.
    let mut bad = VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 1.0, 100.0)), max_features: Some(3), ..Default::default() };
    bad.shapefile.encoding = Some("NO_SUCH_ENCODING".into());
    assert!(terrio::open_vector(&url, &bad).is_err());
    let (requests, _, _) = counter.take();
    assert_eq!(requests, 0, "invalid encoding should fail before network requests");

    // UTF-8 BOM + `65001` `.cpg` decodes UTF-8 over HTTP range read, and absent `.cpg` with ldid=0
    // reports `ISO-8859-1` via `with_declared_encodings`.
    let utf8_dir = fixture(true);
    let utf8_dbf = utf8_dir.path().join("points.dbf");
    let mut utf8_bytes = std::fs::read(&utf8_dbf).unwrap();
    let (h, r) =
        (u16::from_le_bytes([utf8_bytes[8], utf8_bytes[9]]) as usize, u16::from_le_bytes([utf8_bytes[10], utf8_bytes[11]]) as usize);
    let pos = utf8_bytes[h..h + r].windows(5).position(|w| w == b"point").unwrap() + h;
    utf8_bytes[pos..pos + 5].copy_from_slice("café".as_bytes());
    utf8_bytes[29] = 0;
    std::fs::write(&utf8_dbf, &utf8_bytes).unwrap();
    std::fs::write(utf8_dir.path().join("points.cpg"), b"\xEF\xBB\xBF65001\r\n").unwrap();
    let (utf8_base, utf8_counter) = serve(utf8_dir.path().to_path_buf());
    let plain = VectorOpenOptions { spatial_filter: Some((-1.0, -1.0, 1.0, 100.0)), max_features: Some(3), ..Default::default() };
    let (res, encodings) = terrio::vector::with_declared_encodings(|| terrio::open_vector(&format!("{utf8_base}/points.shp"), &plain));
    let layer = res.unwrap().layers.remove(0);
    let (_, transferred, _) = utf8_counter.take();
    assert!(transferred < 400_000, "{transferred} bytes: expected range read");
    assert_eq!(encodings, vec![("points".to_string(), "UTF-8")]);
    let FieldValue::Text(name) = &layer.features[0].attributes[1] else { panic!("no name") };
    assert!(name.starts_with("café"), "{name:?}");

    std::fs::remove_file(utf8_dir.path().join("points.cpg")).unwrap();
    let (raw_base, _) = serve(utf8_dir.path().to_path_buf());
    let (res, encodings) = terrio::vector::with_declared_encodings(|| terrio::open_vector(&format!("{raw_base}/points.shp"), &plain));
    assert!(res.is_ok());
    assert_eq!(encodings, vec![("points".to_string(), "ISO-8859-1")]);
}

#[test]
fn a_remote_shapefile_that_is_not_one_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("fake.shp"), vec![b'x'; 5000]).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    let options = VectorOpenOptions { spatial_filter: Some((0.0, 0.0, 1.0, 1.0)), ..Default::default() };
    let error = terrio::open_vector(&format!("{base}/fake.shp"), &options).unwrap_err().to_string();
    assert!(error.contains("not recognized") || error.contains("not a shapefile"), "{error}");
}

#[test]
fn a_prj_too_large_to_fetch_whole_gives_the_download_s_result() {
    let directory = fixture(true);
    // A `.prj` of more than the 16 MiB a read by range fetches whole: the WKT, then blanks.
    let mut prj = WGS84_PRJ.as_bytes().to_vec();
    prj.resize(prj.len() + (17 << 20), b' ');
    std::fs::write(directory.path().join("points.prj"), &prj).unwrap();
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    let local = terrio::open_vector(directory.path().join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
    assert!(local.crs_epsg().is_some(), "the local read has a CRS");
    let (base, counter) = serve(directory.path().to_path_buf());
    let remote = terrio::open_vector(&format!("{base}/points.shp"), &options).unwrap().layers.remove(0);
    assert_eq!(keys(&remote), keys(&local));
    assert_eq!(remote.crs_epsg(), local.crs_epsg());
    let (_, bytes, _) = counter.take();
    assert!(bytes > prj.len() as u64, "{bytes} bytes: the files are downloaded");
}

#[test]
fn a_remote_bbox_read_names_the_layer_without_the_url_query() {
    let directory = fixture(true);
    // Also copy the shapefile as `layer.shp` to cover `fix_layer`'s fallback when `layer.name == "layer"`.
    for ext in ["shp", "shx", "dbf", "prj", "qix"] {
        std::fs::copy(directory.path().join(format!("points.{ext}")), directory.path().join(format!("layer.{ext}"))).unwrap();
    }
    let (base, counter) = serve(directory.path().to_path_buf());
    let options = VectorOpenOptions { spatial_filter: Some(BOXES[0]), ..Default::default() };
    for stem in ["points", "layer"] {
        let url = format!("{base}/{stem}.shp?token=a.b");
        let layer = terrio::open_vector(&url, &options).unwrap().layers.remove(0);
        let (_, bytes, _) = counter.take();
        assert!(bytes < 400_000, "{stem}: {bytes} bytes: read by range");
        assert_eq!(layer.name, stem);
        assert_eq!(terrio::list_layers(&url).unwrap(), vec![stem.to_string()]);
    }
}

#[test]
fn a_remote_bbox_read_of_a_multipatch_shapefile_reads_by_range() {
    let dir = tempfile::tempdir().unwrap();
    let count = 2_000usize;
    let mut shp_records = Vec::new();
    let mut shx_entries = Vec::new();
    let mut bounds = Vec::with_capacity(count);
    let mut offset_words = 50u32;

    for i in 0..count {
        let x0 = (i * 10) as f64;
        let y0 = 0.0;
        let x1 = x0 + 2.0;
        let y1 = 2.0;
        bounds.push([x0, y0, x1, y1]);

        let pts = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)];
        let zs: [f64; 4] = [1.0, 2.0, 3.0, 4.0];
        let mut rec = Vec::with_capacity(156);
        rec.extend_from_slice(&31i32.to_le_bytes());
        for v in [x0, y0, x1, y1] {
            rec.extend_from_slice(&v.to_le_bytes());
        }
        rec.extend_from_slice(&1i32.to_le_bytes()); // num_parts
        rec.extend_from_slice(&4i32.to_le_bytes()); // num_points
        rec.extend_from_slice(&0i32.to_le_bytes()); // parts[0]
        rec.extend_from_slice(&0i32.to_le_bytes()); // part_types[0] = TriangleStrip
        for (x, y) in pts {
            rec.extend_from_slice(&x.to_le_bytes());
            rec.extend_from_slice(&y.to_le_bytes());
        }
        rec.extend_from_slice(&1.0f64.to_le_bytes());
        rec.extend_from_slice(&4.0f64.to_le_bytes());
        for z in zs {
            rec.extend_from_slice(&z.to_le_bytes());
        }

        let words = (rec.len() / 2) as u32;
        shp_records.extend_from_slice(&((i + 1) as u32).to_be_bytes());
        shp_records.extend_from_slice(&words.to_be_bytes());
        shp_records.extend_from_slice(&rec);
        shx_entries.extend_from_slice(&offset_words.to_be_bytes());
        shx_entries.extend_from_slice(&words.to_be_bytes());
        offset_words += 4 + words;
    }

    let shp_header = |words: u32| {
        let mut h = Vec::with_capacity(100);
        h.extend_from_slice(&9994u32.to_be_bytes());
        h.extend_from_slice(&[0u8; 20]);
        h.extend_from_slice(&words.to_be_bytes());
        h.extend_from_slice(&1000u32.to_le_bytes());
        h.extend_from_slice(&31i32.to_le_bytes());
        for v in [0.0f64, 0.0, ((count - 1) * 10 + 2) as f64, 2.0, 1.0, 4.0, 0.0, 0.0] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h
    };
    let shp_bytes = [shp_header(50 + (shp_records.len() / 2) as u32), shp_records].concat();
    let shp_len = shp_bytes.len() as u64;
    std::fs::write(dir.path().join("patches.shp"), &shp_bytes).unwrap();
    std::fs::write(dir.path().join("patches.shx"), [shp_header(50 + (shx_entries.len() / 2) as u32), shx_entries].concat()).unwrap();

    // Minimal DBF with integer field `id`.
    let mut dbf = Vec::new();
    dbf.extend_from_slice(&[3, 126, 1, 1]);
    dbf.extend_from_slice(&(count as u32).to_le_bytes());
    dbf.extend_from_slice(&65u16.to_le_bytes());
    dbf.extend_from_slice(&6u16.to_le_bytes());
    dbf.extend_from_slice(&[0u8; 20]);
    let mut field = [0u8; 11];
    field[..2].copy_from_slice(b"id");
    dbf.extend_from_slice(&field);
    dbf.push(b'N');
    dbf.extend_from_slice(&[0u8; 4]);
    dbf.extend_from_slice(&[5, 0]);
    dbf.extend_from_slice(&[0u8; 14]);
    dbf.push(0x0d);
    for i in 1..=count {
        dbf.push(b' ');
        dbf.extend_from_slice(format!("{i:>5}").as_bytes());
    }
    dbf.push(0x1a);
    std::fs::write(dir.path().join("patches.dbf"), &dbf).unwrap();

    let mut qix = Vec::new();
    qix.extend_from_slice(b"SQT\x01\x01\x00\x00\x00");
    qix.extend_from_slice(&(count as u32).to_le_bytes());
    qix.extend_from_slice(&12u32.to_le_bytes());
    qix.extend_from_slice(&qix_node(&bounds, 0, count));
    std::fs::write(dir.path().join("patches.qix"), &qix).unwrap();

    let options = VectorOpenOptions { spatial_filter: Some((5000.0, 0.0, 5022.0, 2.0)), ..Default::default() };
    let local = terrio::open_vector(dir.path().join("patches.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
    assert_eq!(local.features.len(), 3);
    assert_eq!(terrio::vector::geometry_type_name(&local), "MultiPolygon Z");

    let (base, counter) = serve(dir.path().to_path_buf());
    let remote = terrio::open_vector(&format!("{base}/patches.shp"), &options).unwrap().layers.remove(0);
    let (_, bytes, _) = counter.take();
    assert!(bytes < shp_len / 2, "remote MultiPatch bbox read transferred {bytes} bytes of {shp_len}");
    assert_eq!(keys(&remote), keys(&local));
    assert_eq!(terrio::vector::geometry_type_name(&remote), "MultiPolygon Z");
}

fn vector_info(path: &str) -> terrio::info::VectorInfo {
    match terrio::info::info_path(path, &Default::default()).unwrap() {
        terrio::info::Info::Vector(v) => v,
        _ => panic!("{path} is not summarized as a vector"),
    }
}

#[test]
fn info_of_a_shapefile_reads_the_headers_of_its_files_as_ogrinfo_so_does() {
    let directory = fixture(false);
    let local = directory.path().join("points.shp");
    let read = terrio::info::vector_info(&terrio::open_vector(local.to_str().unwrap(), &Default::default()).unwrap());
    let summarized = vector_info(local.to_str().unwrap());
    let (base, counter) = serve(directory.path().to_path_buf());
    let remote = vector_info(&format!("{base}/points.shp"));
    let (requests, bytes, paths) = counter.take();
    // The headers, the `.prj` and the `.cpg` that is not there: no file downloaded.
    assert!(bytes < 64 << 10, "{bytes} bytes: {paths:?}");
    assert!(requests <= 6, "{requests} requests: {paths:?}");
    assert!(!paths.contains(&"points.qix".to_string()), "{paths:?}");
    let (a, b, c) = (&read.layers[0], &summarized.layers[0], &remote.layers[0]);
    for l in [b, c] {
        assert_eq!((&l.name, &l.geometry_type, l.crs.epsg, l.extent), (&a.name, &a.geometry_type, a.crs.epsg, a.extent));
        assert_eq!(
            l.fields.iter().map(|f| (&f.name, &f.field_type)).collect::<Vec<_>>(),
            a.fields.iter().map(|f| (&f.name, &f.field_type)).collect::<Vec<_>>()
        );
        // The `.shx`'s records, slot 5050 deleted in the `.dbf` counted, as GDAL counts it; the
        // features read leave it out.
        assert_eq!(l.feature_count, POINTS);
    }
    assert_eq!(a.feature_count, POINTS - 1);
    // A URL with a query, as a signed one has, is summarized too.
    assert_eq!(vector_info(&format!("{base}/points.shp?token=a.b")).layers[0].feature_count, POINTS);
    assert_eq!(summarized.driver, read.driver);
    assert_eq!(remote.driver, read.driver);

    // An `.shx` without its file code is not taken for one: the features are read.
    let shx = directory.path().join("points.shx");
    let good = std::fs::read(&shx).unwrap();
    std::fs::write(&shx, [&[0u8; 4][..], &good[4..]].concat()).unwrap();
    assert_eq!(vector_info(local.to_str().unwrap()).layers[0].feature_count, POINTS - 1);
    std::fs::write(&shx, good).unwrap();

    // Without an `.shx`, the features are read, here and at a URL: the deleted record left out.
    std::fs::remove_file(directory.path().join("points.shx")).unwrap();
    assert_eq!(vector_info(local.to_str().unwrap()).layers[0].feature_count, POINTS - 1);
    // A new server, so a new URL: the process's HTTP cache still holds the `.shx` fetched above
    // from the first server's URL, which would hide that the file is gone.
    let (base, _) = serve(directory.path().to_path_buf());
    assert_eq!(vector_info(&format!("{base}/points.shp")).layers[0].feature_count, POINTS - 1);
}

#[test]
fn info_of_a_shapefile_with_z_values_names_the_type_as_a_read_does() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("points.shp");
    let mut layer = Layer::new("points");
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    for i in 0..300 {
        // Null geometries first, so that the first 100 geometries come from further records.
        let geometry = (i >= 150).then(|| Geometry::point_z(i as f64, 1.0, 2.0));
        layer.push(Feature { fid: i as u64, geometry, attributes: vec![FieldValue::Integer(i as i64)] });
    }
    terrio::write_vector(&[layer], path.to_str().unwrap(), &Default::default()).unwrap();
    // A deleted slot among the first geometries: left out of them, counted as a record.
    let dbf = directory.path().join("points.dbf");
    let mut bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    bytes[header + 200 * record] = b'*';
    std::fs::write(dbf, bytes).unwrap();
    let path = path.to_str().unwrap();
    let read = terrio::info::vector_info(&terrio::open_vector(path, &Default::default()).unwrap());
    let (base, counter) = serve(directory.path().to_path_buf());
    let remote = vector_info(&format!("{base}/points.shp"));
    // The headers, then the first `.shx` entries and `.shp` records: a few blocks.
    let (requests, _, paths) = counter.take();
    assert!(requests <= 8, "{requests} requests: {paths:?}");
    for summarized in [vector_info(path), remote] {
        let (a, b) = (&read.layers[0], &summarized.layers[0]);
        assert!(a.geometry_type.ends_with(" Z") || a.geometry_type.ends_with(" ZM"), "{}", a.geometry_type);
        assert_eq!((&b.geometry_type, b.extent), (&a.geometry_type, a.extent));
        assert_eq!((b.feature_count, a.feature_count), (300, 299));
    }
}

#[test]
fn info_of_a_shapefile_with_large_z_records_samples_a_bounded_number_of_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lines.shp");
    let mut layer = Layer::new("lines");
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    for i in 0..200 {
        let line = (0..4000).map(|j| terrio::vector::Coord::xyz(j as f64, i as f64, 1.0)).collect();
        layer.push(Feature { fid: i as u64, geometry: Some(Geometry::LineString(line)), attributes: vec![FieldValue::Integer(i as i64)] });
    }
    terrio::write_vector(&[layer], path.to_str().unwrap(), &Default::default()).unwrap();
    let (base, counter) = serve(directory.path().to_path_buf());
    let remote = vector_info(&format!("{base}/lines.shp"));
    let (requests, bytes, _) = counter.take();
    // Records of 96 KB: the files are downloaded, with no record fetched before.
    let files: u64 = ["shp", "shx", "dbf"].iter().map(|e| std::fs::metadata(path.with_extension(e)).unwrap().len()).sum();
    assert!(requests <= 16 && bytes <= files + 64 * 1024, "{requests} requests, {bytes} bytes for {files}");
    let read = terrio::info::vector_info(&terrio::open_vector(path.to_str().unwrap(), &Default::default()).unwrap());
    assert_eq!(remote.layers[0].geometry_type, read.layers[0].geometry_type);
    assert_eq!(remote.layers[0].geometry_type, "LineString Z");
}

#[test]
fn info_of_a_shapefile_whose_shp_record_is_larger_than_its_shx_says_is_read_whole() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("points.shp");
    let mut layer = Layer::new("points");
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    for i in 0..100_000 {
        layer.push(Feature {
            fid: i as u64,
            geometry: Some(Geometry::point_z(i as f64, 1.0, 2.0)),
            attributes: vec![FieldValue::Integer(i)],
        });
    }
    terrio::write_vector(&[layer], path.to_str().unwrap(), &Default::default()).unwrap();
    // The first record's own header claims 2 MiB where the `.shx` says 36 bytes: past the sample's
    // budget, so the summary gives way to the read of the features (which leaves out the deleted
    // row) rather than fetch it.
    let mut shp = std::fs::read(&path).unwrap();
    shp[104..108].copy_from_slice(&(1u32 << 20).to_be_bytes());
    std::fs::write(&path, shp).unwrap();
    let dbf = directory.path().join("points.dbf");
    let mut bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    bytes[header + 5 * record] = b'*';
    std::fs::write(dbf, bytes).unwrap();
    let local = vector_info(path.to_str().unwrap());
    let (base, _) = serve(directory.path().to_path_buf());
    let remote = vector_info(&format!("{base}/points.shp"));
    assert_ne!(local.layers[0].feature_count, 100_000);
    assert_ne!(remote.layers[0].feature_count, 100_000);
}

/// The layer of the fixture's files read whole, eagerly and as a stream.
fn whole_reads(url: &str, options: &VectorOpenOptions) -> terrio::Result<(Layer, Layer)> {
    let eager = terrio::open_vector(url, options)?.layers.remove(0);
    let streamed = terrio::stream::open_layers(url, options, 64)?.remove(0).read_all()?;
    Ok((eager, streamed))
}

#[test]
fn a_remote_read_without_a_box_streams_the_shp_and_dbf_and_not_the_shx() {
    let directory = fixture(false);
    let local = directory.path().join("points.shp");
    let options = VectorOpenOptions::default();
    let expected = terrio::open_vector(local.to_str().unwrap(), &options).unwrap().layers.remove(0);
    let (shp, dbf, shx) = (size(directory.path(), "shp"), size(directory.path(), "dbf"), size(directory.path(), "shx"));
    for stream in [false, true] {
        // A server of its own: the files are cached by URL.
        let (base, counter) = serve(directory.path().to_path_buf());
        let url = format!("{base}/points.shp");
        let layer = if stream {
            terrio::stream::open_layers(&url, &options, 64).unwrap().remove(0).read_all().unwrap()
        } else {
            terrio::open_vector(&url, &options).unwrap().layers.remove(0)
        };
        assert_eq!(keys(&layer), keys(&expected), "stream {stream}");
        assert_eq!((layer.name.as_str(), layer.crs_epsg()), (expected.name.as_str(), expected.crs_epsg()), "stream {stream}");
        assert_eq!(format!("{:?}", layer.schema.fields()), format!("{:?}", expected.schema.fields()), "stream {stream}");
        let (_, bytes, paths) = counter.take();
        // The first bytes of each file, then the rest of the `.shp` and `.dbf` in one request each.
        let count = |name: &str| paths.iter().filter(|p| *p == name).count();
        assert_eq!((count("points.shp"), count("points.dbf"), count("points.shx")), (2, 2, 1), "stream {stream}: {paths:?}");
        assert!(bytes < shp + dbf + 64 * 1024 && shx > 64 * 1024, "stream {stream}: {bytes} bytes for {shp} + {dbf}");
    }
}

#[test]
fn a_remote_read_types_its_fields_as_the_read_of_its_local_files_does() {
    let directory = fixture(false);
    let (base, _) = serve(directory.path().to_path_buf());
    let local = terrio::stream::open_layers(directory.path().join("points.shp").to_str().unwrap(), &VectorOpenOptions::default(), 64)
        .unwrap()
        .remove(0);
    let remote = terrio::stream::open_layers(&format!("{base}/points.shp"), &VectorOpenOptions::default(), 64).unwrap().remove(0);
    for i in 0..local.layer().schema.len() {
        assert_eq!(remote.ogr_type(i), local.ogr_type(i), "field {i}");
    }
}

#[test]
fn a_remote_read_without_a_box_reads_a_range_of_features_and_a_padded_dbf_header() {
    let directory = fixture(false);
    // 40 bytes more of header before the first row, as some writers leave.
    let dbf = directory.path().join("points.dbf");
    let bytes = std::fs::read(&dbf).unwrap();
    let header = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
    let mut padded = bytes[..header].to_vec();
    padded.extend_from_slice(&[0u8; 40]);
    padded.extend_from_slice(&bytes[header..]);
    padded[8..10].copy_from_slice(&((header + 40) as u16).to_le_bytes());
    std::fs::write(&dbf, padded).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    let url = format!("{base}/points.shp");
    for (skip, max) in [(0, None), (3, Some(10)), (0, Some(0)), (29_990, Some(50))] {
        let options = VectorOpenOptions { skip_features: skip, max_features: max, ..Default::default() };
        let local = terrio::open_vector(directory.path().join("points.shp").to_str().unwrap(), &options).unwrap().layers.remove(0);
        let (eager, streamed) = whole_reads(&url, &options).unwrap();
        assert_eq!(keys(&eager), keys(&local), "{skip}/{max:?}");
        assert_eq!(keys(&streamed), keys(&local), "{skip}/{max:?} streamed");
    }
}

#[test]
fn a_remote_read_whose_response_is_cut_short_fails_rather_than_ending_early() {
    let directory = fixture(false);
    for (ext, bbox) in [("shp", None), ("dbf", None), ("shp", Some(BOXES[2])), ("dbf", Some(BOXES[2]))] {
        let (base, counter) = serve(directory.path().to_path_buf());
        // Past the first request, which reads 16 KiB.
        counter.cut.lock().unwrap().push((format!("points.{ext}"), 100_000));
        let options = VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
        let read = whole_reads(&format!("{base}/points.shp"), &options);
        assert!(read.is_err(), "{ext} {bbox:?}: {:?}", read.map(|(l, _)| l.features.len()));
    }
}

/// The read of `url` without a box, and with one, is the read of `local`, eagerly and as a stream:
/// features, type, extent, CRS and fields, or the same failure.
fn assert_whole_read_is_local(local: &Path, url: &str, label: &str) {
    assert_read_is_local(local, url, &VectorOpenOptions::default(), label);
    let options = VectorOpenOptions { spatial_filter: Some((0.0, 0.0, 5_000.0, 2.0)), ..Default::default() };
    assert_read_is_local(local, url, &options, &format!("{label} in a box"));
}

fn assert_read_is_local(local: &Path, url: &str, options: &VectorOpenOptions, label: &str) {
    let expected = terrio::open_vector(local.to_str().unwrap(), options).map(|mut d| d.layers.remove(0));
    let (eager, streamed) = match whole_reads(url, options) {
        Ok(read) => read,
        Err(error) => {
            assert!(expected.is_err(), "{label}: {error}");
            return;
        }
    };
    let expected = expected.unwrap_or_else(|e| panic!("{label}: the remote read succeeds, the local one fails: {e}"));
    for (layer, how) in [(&eager, "eager"), (&streamed, "streamed")] {
        assert_eq!(keys(layer), keys(&expected), "{label} {how}");
        assert_eq!(layer.geom_type, expected.geom_type, "{label} {how}");
        assert_eq!(layer.crs_wkt(), expected.crs_wkt(), "{label} {how}");
        assert_eq!(format!("{:?}", layer.schema.fields()), format!("{:?}", expected.schema.fields()), "{label} {how}");
    }
    assert_eq!(format!("{:?}", eager.extent), format!("{:?}", expected.extent), "{label}");
}

#[test]
fn a_remote_read_without_a_box_of_awkward_files_is_the_local_read() {
    let directory = tempfile::tempdir().unwrap();
    let ring = |x: f64, z: f64| {
        vec![
            terrio::vector::Coord::xyz(x, 0.0, z),
            terrio::vector::Coord::xyz(x + 4.0, 0.0, z),
            terrio::vector::Coord::xyz(x + 4.0, 4.0, z),
            terrio::vector::Coord::xyz(x, 0.0, z),
        ]
    };
    let hole = |x: f64| {
        vec![
            terrio::vector::Coord::xyz(x + 1.0, 0.5, 1.0),
            terrio::vector::Coord::xyz(x + 2.0, 0.5, 1.0),
            terrio::vector::Coord::xyz(x + 2.0, 1.5, 1.0),
            terrio::vector::Coord::xyz(x + 1.0, 0.5, 1.0),
        ]
    };
    let mut layer = Layer::new("shapes");
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    layer.add_field(FieldDef::new("v", FieldType::Float));
    for i in 0..3000 {
        let x = i as f64 * 5.0;
        let geometry = match i % 3 {
            0 => None,
            1 => Some(Geometry::multi_polygon(vec![(ring(x, i as f64), vec![hole(x)]), (ring(x + 100_000.0, 2.0), vec![])])),
            _ => Some(Geometry::multi_polygon(vec![(ring(x, 3.0), vec![])])),
        };
        layer.push(Feature { fid: i, geometry, attributes: vec![FieldValue::Integer(i as i64), FieldValue::Float(i as f64 / 7.0)] });
    }
    let shp = directory.path().join("shapes.shp");
    terrio::write_vector(&[layer], shp.to_str().unwrap(), &Default::default()).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    let url = format!("{base}/shapes.shp");
    assert_whole_read_is_local(&shp, &url, "z polygons and null shapes");

    // A `.dbf` with fewer rows than the `.shp` has shapes, then one too short for its header.
    let dbf = directory.path().join("shapes.dbf");
    let bytes = std::fs::read(&dbf).unwrap();
    let (header, record) = (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, u16::from_le_bytes([bytes[10], bytes[11]]) as usize);
    let mut fewer = bytes[..header + 1000 * record].to_vec();
    fewer[4..8].copy_from_slice(&1000u32.to_le_bytes());
    std::fs::write(&dbf, &fewer).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    assert_whole_read_is_local(&shp, &format!("{base}/shapes.shp"), "fewer rows");
    std::fs::write(&dbf, &bytes[..header + 1000 * record]).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    assert_whole_read_is_local(&shp, &format!("{base}/shapes.shp"), "rows cut short");
    std::fs::write(&dbf, vec![0u8; 10]).unwrap();
    let (base, _) = serve(directory.path().to_path_buf());
    assert_whole_read_is_local(&shp, &format!("{base}/shapes.shp"), "short dbf");
}

#[test]
fn a_shapefile_encoding_option_does_not_fail_the_open_of_another_format() {
    let directory = fixture(false);
    let geojson = directory.path().join("points.geojson");
    std::fs::write(&geojson, r#"{"type":"FeatureCollection","features":[]}"#).unwrap();
    let mut options = VectorOpenOptions::default();
    options.shapefile.encoding = Some("no-such-encoding".into());
    assert!(terrio::open_vector(geojson.to_str().unwrap(), &options).is_ok());
}

#[test]
fn a_remote_read_that_fails_part_way_does_not_show_the_query_of_any_file() {
    let directory = fixture(false);
    for ext in ["shp", "dbf"] {
        let (base, counter) = serve(directory.path().to_path_buf());
        // Past the first bytes of each file: the transfer of the rest fails.
        counter.failing_ranges.lock().unwrap().push((format!("points.{ext}"), 403, 1));
        let url = format!("{base}/points.shp?sig=SECRET");
        for options in [VectorOpenOptions::default(), VectorOpenOptions { spatial_filter: Some(BOXES[2]), ..Default::default() }] {
            let error = whole_reads(&url, &options).map(|_| ()).unwrap_err();
            // An HTTP error, as the download gave: not one a GDAL fallback reads again.
            assert!(matches!(error, terrio::Error::Http(_)), "{ext}: {error:?}");
            let error = error.to_string();
            assert!(!error.contains("SECRET"), "{ext}: {error}");
            assert!(error.contains("points."), "{ext}: {error}");
        }
    }
}
