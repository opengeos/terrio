// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The requests and bytes that remote reads take, from a local port, against the table in
//! `tests/data/remote_budget.txt`: COGs, Zarr stores, a GeoParquet file, FlatGeobuf files and a
//! GeoPackage opened by URL. Any change in requests or bytes fails the test (and any change in
//! round trips on Linux, with ±1 allowed where requests overlap), so a pull request that changes
//! them updates the table on Linux, and its diff shows what it saves or costs. Write the table
//! again on Linux with
//! `TERRIO_UPDATE_REMOTE_BUDGET=1 cargo test -p terrio --features remote --test remote_budget`.
//!
//! Each case has its own server, so caches start cold, and runs on one thread, so the counts are
//! exact. The server answers each request after `LATENCY`, as a cloud store sends its first byte
//! after its latency, and the table also has each read's round trips: its longest chain of requests
//! each sent after an earlier one's answer. On a store, a read takes about its round trips times the
//! store's latency, plus its bytes over its bandwidth.

// Without `gdal`: GDAL builds may send reads through GDAL, and the table is of terrio's own readers.
#![cfg(all(
    not(target_family = "wasm"),
    feature = "remote",
    feature = "geotiff",
    feature = "zarr",
    feature = "parquet",
    feature = "flatgeobuf",
    feature = "sqlite",
    not(feature = "gdal")
))]

#[path = "common/serve.rs"]
mod serve;
use std::path::Path;
use std::sync::atomic::Ordering;
use terrio::vector::Coord;
use terrio::{
    DataType, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, Raster, RasterConfig, RasterDataset, VectorOpenOptions, Window,
    WindowOptions,
};

const SIDE: usize = 2048;
/// Well above the time a case's own work between two requests takes, so that a request sent
/// without waiting for another's answer is never counted as waiting for it.
const LATENCY: std::time::Duration = std::time::Duration::from_millis(100);
const BUDGET: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/remote_budget.txt");

/// A `side` × `side` UInt16 raster of noise.
fn noise(side: usize, bands: usize) -> RasterDataset {
    let values: Vec<f64> = (0..(side * side * bands) as u64).map(|i| ((i.wrapping_mul(2_654_435_761) >> 9) % 4000) as f64).collect();
    let cfg = RasterConfig { cols: side, rows: side, bands, data_type: DataType::U16, ..Default::default() };
    let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
    ds.set_geo_transform([0.0, 1.0, 0.0, side as f64, 0.0, -1.0]);
    ds
}

fn write_raster(ds: &RasterDataset, path: &Path, options: terrio::RasterWriteOptions) {
    terrio::write_raster_dataset(ds, path.to_str().unwrap(), &options).unwrap();
}

/// [`squares`] with a date field, whose Arrow schema is chosen from the values.
fn dated_squares() -> Layer {
    let mut layer = squares();
    layer.add_field(FieldDef::new("day", FieldType::Date));
    for f in &mut layer.features {
        f.attributes.push(FieldValue::Date(format!("2026-{:02}-{:02}", f.fid % 12 + 1, f.fid % 28 + 1)));
    }
    layer
}

/// 2,000 lines of 1,250 points, rows of about 20 KB, written in order: each row runs over several
/// pages of a GeoPackage.
fn long_lines() -> Layer {
    let mut layer = Layer::new("lines").with_crs_epsg(32631);
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    for k in 0..2000u64 {
        let coords = (0..1250).map(|i| Coord::xy(i as f64, (k * 1250 + i) as f64 % 997.0)).collect();
        layer.features.push(Feature {
            fid: k,
            geometry: Some(Geometry::line_string(coords)),
            attributes: vec![FieldValue::Integer(k as i64)],
        });
    }
    layer
}

/// 65,536 squares on a 256 × 256 grid over the raster, with an integer and a text field.
fn squares() -> Layer {
    let mut layer = Layer::new("squares").with_crs_epsg(32631);
    layer.add_field(FieldDef::new("id", FieldType::Integer));
    layer.add_field(FieldDef::new("name", FieldType::Text));
    let cell = SIDE as f64 / 256.0;
    for k in 0..256 * 256 {
        let (x, y) = ((k % 256) as f64 * cell, (k / 256) as f64 * cell);
        let ring = vec![Coord::xy(x, y), Coord::xy(x + cell, y), Coord::xy(x + cell, y + cell), Coord::xy(x, y + cell), Coord::xy(x, y)];
        let attributes = vec![FieldValue::Integer(k as i64), FieldValue::Text(format!("square {k}"))];
        layer.features.push(Feature { fid: k as u64, geometry: Some(Geometry::polygon(ring, vec![])), attributes });
    }
    layer
}

fn inputs(dir: &Path) {
    let cog = terrio::RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        tile_size: Some(256),
        compression: Some("DEFLATE".into()),
        ..Default::default()
    };
    let mut band_planes = cog.clone();
    band_planes.creation_options.push(("INTERLEAVE".to_string(), "BAND".to_string()));
    write_raster(&noise(SIDE, 4), &dir.join("cog.tif"), cog);
    write_raster(&noise(1024, 12), &dir.join("bands.tif"), band_planes);
    let zarr = |shard: Option<&str>| {
        let mut o = terrio::RasterWriteOptions::default();
        o.creation_options.extend([("FORMAT".to_string(), "ZARR_V3".to_string()), ("BLOCKSIZE".to_string(), "256,256".to_string())]);
        o.creation_options.extend(shard.map(|s| ("SHARD_SIZE".to_string(), s.to_string())));
        o
    };
    write_raster(&noise(SIDE, 1), &dir.join("chunks.zarr"), zarr(None));
    write_raster(&noise(SIDE, 1), &dir.join("shards.zarr"), zarr(Some("1024,1024")));
    // Shards of 512 KB.
    write_raster(&noise(1024, 1), &dir.join("small_shards.zarr"), zarr(Some("512,512")));
    let mut parquet = terrio::VectorWriteOptions::default();
    parquet.parquet.row_group_size = 1024;
    terrio::write_vector(&[squares()], dir.join("squares.parquet").to_str().unwrap(), &parquet).unwrap();
    terrio::write_vector(&[squares()], dir.join("squares.fgb").to_str().unwrap(), &Default::default()).unwrap();
    terrio::write_vector(&[dated_squares()], dir.join("dated.fgb").to_str().unwrap(), &Default::default()).unwrap();
    terrio::write_vector(&[long_lines()], dir.join("lines.gpkg").to_str().unwrap(), &Default::default()).unwrap();
}

fn window(url: &str, window: Window, bands: Vec<usize>, overview: Option<usize>) {
    let mut raster = terrio::open_raster_lazy(url).unwrap();
    raster.read_window(window, &WindowOptions { bands, overview }).unwrap();
}

/// The features of `url` in the bounding box, or all of them.
fn features(url: &str, bbox: Option<(f64, f64, f64, f64)>) -> usize {
    let options = VectorOpenOptions { spatial_filter: bbox, ..Default::default() };
    terrio::open_vector(url, &options).unwrap().layers[0].features.len()
}

/// The features that `terrio convert` writes from `url` in the bounding box, or all of them, to a
/// local file named `name`.
fn convert(url: &str, name: &str, bbox: Option<(f64, f64, f64, f64)>) -> usize {
    let out = tempfile::tempdir().unwrap();
    let dst = out.path().join(name);
    let options =
        terrio::stream::ConvertOptions { open: VectorOpenOptions { spatial_filter: bbox, ..Default::default() }, ..Default::default() };
    terrio::stream::convert(url, dst.to_str().unwrap(), &options).unwrap();
    features(dst.to_str().unwrap(), None)
}

/// A bounding box over 8 × 8 squares near the centre.
const BBOX: Option<(f64, f64, f64, f64)> = Some((1000.0, 1000.0, 1060.0, 1060.0));

type Case = (&'static str, &'static str, fn(&str));

fn cases() -> Vec<Case> {
    vec![
        ("cog_open", "cog.tif", |u| drop(terrio::open_raster_lazy(u).unwrap())),
        ("cog_tile", "cog.tif", |u| window(u, Window::new(0, 0, 256, 256), vec![1], None)),
        ("cog_tile_4_bands", "cog.tif", |u| window(u, Window::new(0, 0, 256, 256), vec![1, 2, 3, 4], None)),
        ("cog_window_9_tiles", "cog.tif", |u| window(u, Window::new(200, 200, 600, 600), vec![1], None)),
        ("cog_overview_whole", "cog.tif", |u| window(u, Window::new(0, 0, 512, 512), vec![1], Some(1))),
        // One plane per band: a tile of each of 12 bands, 12 separate ranges, more than a fetch's
        // first 8 requests in flight.
        ("cog_band_planes_tile", "bands.tif", |u| window(u, Window::new(0, 0, 256, 256), (1..=12).collect(), None)),
        ("zarr_open", "chunks.zarr", |u| drop(terrio::open_raster_lazy(u).unwrap())),
        ("zarr_chunk", "chunks.zarr", |u| window(u, Window::new(0, 0, 256, 256), vec![1], None)),
        ("zarr_window_9_chunks", "chunks.zarr", |u| window(u, Window::new(200, 200, 600, 600), vec![1], None)),
        ("zarr_sharded_chunk", "shards.zarr", |u| window(u, Window::new(0, 0, 256, 256), vec![1], None)),
        ("zarr_sharded_window_9_chunks", "shards.zarr", |u| window(u, Window::new(200, 200, 600, 600), vec![1], None)),
        ("zarr_sharded_overlapping_windows", "shards.zarr", |u| {
            // Two reads of one open store, in the same shard: its index and chunks are not fetched twice.
            let mut raster = terrio::open_raster_lazy(u).unwrap();
            for x in [0, 128] {
                raster.read_window(Window::new(x, 0, 512, 512), &WindowOptions { bands: vec![1], overview: None }).unwrap();
            }
        }),
        ("zarr_sharded_clone", "shards.zarr", |u| {
            // As the Python and JavaScript bindings read overlapping windows: through a clone of the
            // open store, which shares its shard indexes, or a second open where there is no clone.
            let mut raster = terrio::open_raster_lazy(u).unwrap();
            let mut clone = raster.try_clone_pinned().unwrap_or_else(|| terrio::open_raster_lazy(u).unwrap());
            raster.read_window(Window::new(0, 0, 512, 512), &WindowOptions { bands: vec![1], overview: None }).unwrap();
            clone.read_window(Window::new(128, 0, 512, 512), &WindowOptions { bands: vec![1], overview: None }).unwrap();
        }),
        ("zarr_small_shards_all", "small_shards.zarr", |u| window(u, Window::new(0, 0, 1024, 1024), vec![1], None)),
        ("parquet_layers", "squares.parquet", |u| assert_eq!(terrio::list_layers(u).unwrap().len(), 1)),
        ("parquet_bbox", "squares.parquet", |u| assert!(features(u, BBOX) >= 64)),
        ("parquet_all", "squares.parquet", |u| assert_eq!(features(u, None), 256 * 256)),
        ("fgb_layers", "squares.fgb", |u| assert_eq!(terrio::list_layers(u).unwrap().len(), 1)),
        ("fgb_bbox", "squares.fgb", |u| assert!(features(u, BBOX) >= 64)),
        ("fgb_all", "squares.fgb", |u| assert_eq!(features(u, None), 256 * 256)),
        ("fgb_stream_dated_all", "dated.fgb", |u| {
            let stream = terrio::stream::ArrowStream::open(u, None, &VectorOpenOptions::default(), &Default::default()).unwrap();
            assert_eq!(stream.map(|b| b.unwrap().num_rows()).sum::<usize>(), 256 * 256);
        }),
        ("fgb_convert_bbox", "squares.fgb", |u| assert!(convert(u, "box.fgb", BBOX) >= 64)),
        ("gpkg_long_rows_all", "lines.gpkg", |u| assert_eq!(convert(u, "lines.geojsonl", None), 2000)),
    ]
}

/// The total size of a file, or of a store's files.
fn size(path: &Path) -> u64 {
    if path.is_dir() {
        std::fs::read_dir(path).unwrap().map(|e| size(&e.unwrap().path())).sum()
    } else {
        std::fs::metadata(path).unwrap().len()
    }
}

/// The table's row of case `name`: its requests, every one answered (a "not found" to a probe for
/// a file the store does not have included: it is sent and waited for too), `bytes`, and its round
/// trips. A probe sent alongside the other requests on one run and after their answers on another
/// adds a round trip there: counted, the requests are more than the round trips, which may then
/// differ by one ([`same`]).
fn row(name: &str, bytes: u64, log: &[(std::time::Instant, std::time::Instant)]) -> String {
    format!("{name} {} {bytes} {}\n", log.len(), round_trips(log))
}

/// The longest chain of requests in `log` (arrival, answer) each sent after an earlier one's answer.
fn round_trips(log: &[(std::time::Instant, std::time::Instant)]) -> usize {
    let mut log = log.to_vec();
    log.sort();
    let mut depth = vec![0; log.len()];
    for i in 0..log.len() {
        depth[i] = 1 + (0..i).filter(|&j| log[j].1 <= log[i].0).map(|j| depth[j]).max().unwrap_or(0);
    }
    depth.into_iter().max().unwrap_or(0)
}

#[test]
fn remote_reads_take_the_requests_and_bytes_of_the_table() {
    let update = std::env::var_os("TERRIO_UPDATE_REMOTE_BUDGET").is_some();
    assert!(
        !update || cfg!(target_os = "linux"),
        "TERRIO_UPDATE_REMOTE_BUDGET must run on Linux so the table's round trips match Linux CI"
    );
    terrio::set_max_threads(1).unwrap();
    let dir = tempfile::tempdir().unwrap();
    inputs(dir.path());
    let mut table = String::from("# case requests bytes round_trips: written by tests/remote_budget.rs\n");
    for (name, file, read) in cases() {
        let (url, requests, sent, log) = serve::serve_slow(dir.path().to_path_buf(), LATENCY);
        read(&format!("{url}/{file}"));
        let snapshot = || (requests.load(Ordering::SeqCst), sent.load(Ordering::SeqCst), log.lock().unwrap().len());
        let counts = snapshot();
        // Nothing may still be on its way: a request after the read would make the count vary.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(counts, snapshot(), "{name}: requests after the read");
        let whole = size(&dir.path().join(file));
        // At most one download of the file, whatever the case, and the indexes of a sharded store's
        // small shards again: a whole read asks for each one's index with its first bytes.
        assert!(counts.1 <= whole + whole / 100, "{name}: {} bytes of a {whole}-byte file", counts.1);
        if !name.ends_with("_all") && !name.ends_with("_layers") {
            // A window or a bounding box: the case measures what it skips, not a download.
            // Listing layers is kept as it is, whole downloads included, so that a fix shows.
            assert!(counts.1 * 2 < whole, "{name}: {} of {whole} bytes", counts.1);
        }
        table.push_str(&row(name, counts.1, &log.lock().unwrap()));
    }
    if update {
        std::fs::write(BUDGET, &table).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(BUDGET).unwrap_or_default();
    if !same(&table, &expected) {
        panic!(
            "remote reads changed (requests, bytes and round trips per case):\n--- {BUDGET}\n{expected}+++ now\n{table}\nIf the change is intended, write the table again with TERRIO_UPDATE_REMOTE_BUDGET=1."
        );
    }
}

/// Whether the tables have the same cases, requests and bytes, and round trips. Where a case's
/// requests overlap, its round trips may differ by one: a request sent while answers are still
/// arriving can land just before or just after one of them. The round trips are checked on Linux,
/// where the table is written; elsewhere the threads that send overlapping requests are scheduled
/// less evenly (9 round trips for 7 on Windows), and only the requests and bytes are.
fn same(table: &str, expected: &str) -> bool {
    same_on(table, expected, cfg!(target_os = "linux"))
}

/// [`same`], the round trips checked when `check_trips` is true.
fn same_on(table: &str, expected: &str, check_trips: bool) -> bool {
    let rows = |t: &str| -> Vec<Vec<String>> {
        t.lines().filter(|l| !l.starts_with('#')).map(|l| l.split_whitespace().map(String::from).collect()).collect()
    };
    let (got, want) = (rows(table), rows(expected));
    got.len() == want.len()
        && got.iter().zip(&want).all(|(g, w)| {
            if g.len() != 4 || w.len() != 4 {
                return false;
            }
            let trips = |r: &[String]| r.get(3).and_then(|t| t.parse::<i64>().ok());
            let (Some(gt), Some(wt)) = (trips(g), trips(w)) else { return false };
            let overlapping = w[1].parse::<i64>().is_ok_and(|requests| requests > wt);
            g[..3] == w[..3] && (!check_trips || gt == wt || overlapping && (gt - wt).abs() == 1)
        })
}

#[test]
fn a_row_counts_every_answered_request() {
    let t = std::time::Instant::now();
    let at = |ms: u64| t + std::time::Duration::from_millis(ms);
    // Two requests at once (one a probe answered "not found"), then one after their answers.
    let log = [(at(0), at(100)), (at(0), at(100)), (at(100), at(200))];
    assert_eq!(row("zarr", 7, &log), "zarr 3 7 2\n");
}

#[test]
fn round_trips_may_differ_by_one_only_where_requests_overlap() {
    let table = "# header\nserial 6 100 6\noverlapping 22 100 7\n";
    let same = |a: &str, b: &str| same_on(a, b, true);
    assert!(same(table, table));
    assert!(same("serial 6 100 6\noverlapping 22 100 8\n", table));
    assert!(!same("serial 6 100 7\noverlapping 22 100 7\n", table), "a serial read's extra round trip");
    assert!(!same("serial 6 100 6\noverlapping 22 100 9\n", table), "two more round trips");
    assert!(!same("serial 6 101 6\noverlapping 22 100 7\n", table), "a byte more");
    assert!(!same("serial 6 100 6\n", table), "a case less");
    assert!(!same("serial 6 100\noverlapping 22 100 7\n", table), "a row of the old table");
}

#[test]
fn round_trips_are_not_checked_off_linux() {
    let table = "serial 6 100 6\noverlapping 24 100 7\n";
    // Windows took 9 round trips for 7.
    assert!(same_on("serial 6 100 7\noverlapping 24 100 9\n", table, false));
    assert!(!same_on("serial 6 100 6\noverlapping 24 100 9\n", table, true));
    assert!(!same_on("serial 6 101 6\noverlapping 24 100 7\n", table, false), "a byte more");
    assert!(!same_on("serial 7 100 6\noverlapping 24 100 7\n", table, false), "a request more");
}
