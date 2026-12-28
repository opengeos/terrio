//! The peak memory of commands at two input sizes, against `tests/data/memory_scaling.txt`.
//!
//! Each command runs in this process, through `terrio_cli::run`, on one thread, on an input of
//! `SMALL` and of `LARGE` pixels on a side (16 times the pixels). The peak is the most heap held at
//! once beyond what was held when the command started, counted on every thread. A command that
//! holds its input grows with it; one that works piece by piece would hold about as much at both
//! sizes. A peak that moves by more than 5% (and 0.5 MiB) from the table fails the test, except as
//! [`READ_AHEAD`] allows; a
//! pull request that changes one writes the table again and shows the change in its diff:
//!
//! `TERRIO_UPDATE_MEMORY_SCALING=1 cargo test -p terrio-cli --test memory_scaling`

// Without `gdal`: GDAL builds may run commands through GDAL, and the table is of terrio's own code.
#![cfg(all(not(target_family = "wasm"), not(feature = "gdal")))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use terrio::raster::CrsInfo;
use terrio::vector::Coord;
use terrio::{
    DataType, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, Raster, RasterConfig, RasterDataset, RasterWriteOptions,
};

/// Counts the bytes held by every thread, and the most held at once.
struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(n: usize) {
    let held = HELD.fetch_add(n, Ordering::Relaxed) + n;
    PEAK.fetch_max(held, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        grow(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const SMALL: usize = 1024;
const LARGE: usize = 4096;
const TABLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/memory_scaling.txt");

/// `name`, then the command; `{in}` is a directory of inputs, `{out}` a new output path.
/// Not `zonal-stats`: it reads strips ahead on other threads, and how many it holds at its peak
/// depends on how fast each runs (32 to 48 MiB at the large size). Nor a GeoTIFF translated to a
/// COG, for the same reason (148 to 169 MiB, 169 when only the dependencies are optimized): the
/// daily benchmark measures its heap under Valgrind, which runs one thread at a time.
const CASES: &[(&str, &str)] = &[
    ("warp", "warp -r bilinear --t-srs EPSG:4326 {in}/dem.tif {out}.tif"),
    ("zarr", "translate -f Zarr {in}/dem.tif {out}.zarr"),
    ("calc", "calc -A {in}/dem.tif --calc A*2 {out}.tif"),
    ("contour", "contour --levels 500 {in}/dem.tif {out}.fgb"),
    ("polygonize", "polygonize {in}/classes.tif {out}.fgb"),
    ("geojson_to_fgb", "convert {in}/squares.geojson {out}.fgb"),
    ("concat", "concat {in}/squares.geojson {in}/squares.geojson {out}.fgb"),
    ("set_field_type", "set-field-type {in}/numbered.geojson {out}.fgb --field-name id --dst-field-type Real"),
    ("clean", "clean {in}/numbered.geojson {out}.fgb --snap-grid 1"),
    ("partition", "partition {in}/numbered.geojson {out} --feature-limit 20000 --format FlatGeobuf"),
    // The cells of the benchmark matrix. Last: the Zarr reader keeps up to 3 chunk buffers on its
    // thread once it has run, which the cases after it would start with.
    ("zarr_to_cog", "translate -f COG --compress DEFLATE {in}/dem.zarr {out}.tif"),
];

/// The cases run in a [`terrio::with_thread_limit`] of 1, where the COG writer computes and compresses
/// its rows before taking the next: on the pool, even of one thread, whether a row of tiles (8 MiB) is
/// still held at the peak depends on how fast the threads run (141 to 149 MiB at the large size).
const ON_ONE_THREAD: &[&str] = &["zarr_to_cog"];

/// The cases that read strips ahead on another thread, and the MiB of a strip: at the large size,
/// whether one more is held at the peak depends on how fast the threads run (61 to 66 MiB for
/// `contour`), in a thread limit too. Their peak may move by a strip instead of 5%: less than holding
/// the input (64 MiB) would add.
const READ_AHEAD: (&[&str], f64) = (&["contour"], 8.0);

fn write(ds: &RasterDataset, path: &Path) {
    let tiles = [("TILED", "YES"), ("BLOCKXSIZE", "256"), ("BLOCKYSIZE", "256")];
    let options = RasterWriteOptions {
        compression: Some("DEFLATE".into()),
        creation_options: tiles.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    terrio::write_raster_dataset(ds, path.to_str().unwrap(), &options).unwrap();
}

/// The inputs at `side` pixels on a side, 30 m pixels in UTM zone 31N: a Float32 terrain with
/// noise (also as Zarr, `dem.zarr`), a Byte raster of 4 classes in patches of 8 pixels, and
/// squares of 16 x 16 pixels (`squares.geojson`), with a field in `numbered.geojson`.
fn inputs(dir: &Path, side: usize) {
    let hash = |i: usize| (i.wrapping_mul(2_654_435_761) >> 7) % 1000;
    let grid = |data_type, value: &dyn Fn(usize, usize) -> f64| {
        let values = (0..side * side).map(|i| value(i / side, i % side)).collect();
        let cfg = RasterConfig { cols: side, rows: side, bands: 1, data_type, crs: CrsInfo::from_epsg(32631), ..Default::default() };
        let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
        ds.set_geo_transform([400_000.0, 30.0, 0.0, 5_100_000.0, 0.0, -30.0]);
        ds
    };
    let dem = |r: usize, c: usize| 500.0 + 200.0 * (c as f64 / 97.0).sin() * (r as f64 / 131.0).cos() + hash(r * side + c) as f64 / 20.0;
    let dem = grid(DataType::F32, &dem);
    write(&dem, &dir.join("dem.tif"));
    terrio::write_raster_dataset(&dem, dir.join("dem.zarr").to_str().unwrap(), &Default::default()).unwrap();
    let classes = |r: usize, c: usize| [1.0, 3.0, 5.0, 7.0][hash(c / 8 * 7919 + r / 8) % 4];
    write(&grid(DataType::U8, &classes), &dir.join("classes.tif"));
    let squares = |pixels: usize| {
        let (n, size) = (side / pixels, pixels as f64 * 30.0);
        let mut layer = Layer::new("squares").with_crs_epsg(32631);
        for k in 0..n * n {
            let (x, y) = (400_000.0 + (k % n) as f64 * size, 5_100_000.0 - (k / n + 1) as f64 * size);
            let ring =
                vec![Coord::xy(x, y), Coord::xy(x + size, y), Coord::xy(x + size, y + size), Coord::xy(x, y + size), Coord::xy(x, y)];
            layer.features.push(Feature { fid: k as u64, geometry: Some(Geometry::polygon(ring, vec![])), attributes: vec![] });
        }
        layer
    };
    terrio::write_vector(&[squares(16)], dir.join("squares.geojson").to_str().unwrap(), &Default::default()).unwrap();
    let mut numbered = squares(16);
    numbered.add_field(FieldDef::new("id", FieldType::Integer));
    numbered.features.iter_mut().for_each(|f| f.attributes.push(FieldValue::Integer(f.fid as i64)));
    terrio::write_vector(&[numbered], dir.join("numbered.geojson").to_str().unwrap(), &Default::default()).unwrap();
}

/// The peak, in bytes, of one run of `command`.
fn peak(command: &str, inputs: &Path, out: &Path) -> usize {
    // Split first: a path can hold a space.
    let path = |arg: &str| arg.replace("{in}", inputs.to_str().unwrap()).replace("{out}", out.to_str().unwrap());
    let args: Vec<OsString> = std::iter::once("terrio").chain(command.split_whitespace()).map(|a| path(a).into()).collect();
    // Each run starts with an empty cache, so that a case does not depend on the one before.
    terrio::block_cache::clear();
    let start = HELD.load(Ordering::Relaxed);
    PEAK.store(start, Ordering::Relaxed);
    assert_eq!(terrio_cli::run(args), 0, "{command}");
    PEAK.load(Ordering::Relaxed) - start
}

#[test]
fn commands_take_the_peak_memory_of_the_table() {
    terrio::set_max_threads(1).unwrap();
    // A small block cache, so that the peak is the command's own memory and not up to 64 MiB of
    // cached input tiles, which the default would hold of the large input.
    terrio::block_cache::set_max_bytes(4 << 20);
    let dir = tempfile::tempdir().unwrap();
    let (small, large) = (dir.path().join("small"), dir.path().join("large"));
    for (d, side) in [(&small, SMALL), (&large, LARGE)] {
        std::fs::create_dir(d).unwrap();
        inputs(d, side);
    }
    let mib = |b: usize| b as f64 / (1 << 20) as f64;
    let mut table = String::from("# case peak_small_MiB peak_large_MiB: written by tests/memory_scaling.rs\n");
    for (i, (name, command)) in CASES.iter().enumerate() {
        let peak = |command: &str, inputs: &Path, out: &Path| match ON_ONE_THREAD.contains(name) {
            true => terrio::with_thread_limit(1, || peak(command, inputs, out)),
            false => peak(command, inputs, out),
        };
        // A first run loads the EPSG table and fills the caches the counted runs then find.
        peak(command, &small, &dir.path().join(format!("warm{i}")));
        let s = peak(command, &small, &dir.path().join(format!("small{i}")));
        let l = peak(command, &large, &dir.path().join(format!("large{i}")));
        table.push_str(&format!("{name} {:.1} {:.1}\n", mib(s), mib(l)));
    }
    if std::env::var_os("TERRIO_UPDATE_MEMORY_SCALING").is_some() {
        std::fs::write(TABLE, &table).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(TABLE).unwrap();
    let parse = |t: &str| -> Vec<(String, f64, f64)> {
        t.lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| {
                let v: Vec<&str> = l.split_whitespace().collect();
                (v[0].to_string(), v[1].parse().unwrap(), v[2].parse().unwrap())
            })
            .collect()
    };
    let (got, want) = (parse(&table), parse(&expected));
    let names = |t: &[(String, f64, f64)]| t.iter().map(|c| c.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&got), names(&want), "the cases of the table:\n{table}");
    // 0.5 MiB floor accommodates a single ~0.3 MiB `write_ahead` chunk overlapping between the
    // reader and writer threads on small inputs (e.g. `concat` at 5.3 MiB on macOS vs 5.6 MiB on Linux).
    let moved = |a: f64, b: f64, strip: f64| (a - b).abs() > (0.05 * b).max(0.5).max(strip);
    let changed: Vec<String> = got
        .iter()
        .zip(&want)
        .filter(|(g, w)| {
            let strip = if READ_AHEAD.0.contains(&g.0.as_str()) { READ_AHEAD.1 } else { 0.0 };
            moved(g.1, w.1, 0.0) || moved(g.2, w.2, strip)
        })
        .map(|(g, w)| format!("{}: {} {} MiB, the table has {} {}", g.0, g.1, g.2, w.1, w.2))
        .collect();
    assert!(changed.is_empty(), "peaks moved, write the table again if expected:\n{}\n\n{table}", changed.join("\n"));
}
