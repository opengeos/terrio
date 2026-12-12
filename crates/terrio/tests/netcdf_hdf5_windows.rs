// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A netCDF variable or an HDF5 dataset opened to be read by window decodes the chunks (or the
//! rows of a contiguous variable) a window covers, not the whole variable, and gives the values,
//! nodata, type, georeferencing and metadata that reading it whole gives.

use std::path::{Path, PathBuf};
use terrio::formats::RasterDriver;
use terrio::raster::RasterData;
use terrio::{DataType, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The tests share the allocator's measure.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const COLS: usize = 37;
const ROWS: usize = 29;
const BANDS: usize = 3;

fn dataset(data_type: DataType, bands: usize) -> RasterDataset {
    let cfg = RasterConfig {
        cols: COLS,
        rows: ROWS,
        bands,
        x_min: 500_000.0,
        y_min: 4_000_000.0,
        cell_size: 30.0,
        nodata: 7.0,
        data_type,
        crs: terrio::crs::SpatialRef::from_epsg(32631).unwrap().to_crs_info(),
        ..Default::default()
    };
    let values = (0..COLS * ROWS * bands).map(|i| ((i * 31 + i / COLS) % 120) as f64).collect();
    RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::from_f64_vec(data_type, values)).unwrap(), true)
}

fn write(dir: &Path, name: &str, ds: &RasterDataset, options: &[(&str, &str)], compression: Option<&str>) -> String {
    let path = dir.join(name).to_str().unwrap().to_string();
    let options = RasterWriteOptions {
        driver: Some(RasterDriver::NetCDF),
        compression: compression.map(Into::into),
        creation_options: options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    terrio::write_raster_dataset(ds, &path, &options).unwrap();
    path
}

/// The files written by terrio: classic, 64-bit offset, netCDF-4, netCDF-4 deflated (chunked), as
/// netCDF files and, for the netCDF-4 ones, as HDF5 files.
fn files(dir: &Path, data_type: DataType, bands: usize) -> Vec<String> {
    let ds = dataset(data_type, bands);
    let mut out = vec![
        write(dir, &format!("classic-{data_type:?}-{bands}.nc"), &ds, &[], None),
        write(dir, &format!("offset-{data_type:?}-{bands}.nc"), &ds, &[("FORMAT", "NC2")], None),
        write(dir, &format!("nc4-{data_type:?}-{bands}.nc"), &ds, &[("FORMAT", "NC4")], None),
        write(dir, &format!("deflate-{data_type:?}-{bands}.nc"), &ds, &[("FORMAT", "NC4C")], Some("DEFLATE")),
    ];
    for name in ["nc4", "deflate"] {
        let source = PathBuf::from(&out[if name == "nc4" { 2 } else { 3 }]);
        let h5 = dir.join(format!("{name}-{data_type:?}-{bands}.h5"));
        std::fs::copy(source, &h5).unwrap();
        out.push(h5.to_str().unwrap().to_string());
    }
    out
}

/// A netCDF-4 file written with the multidimensional writer: a float variable `b` of `leading`
/// dimensions, then 7 rows and 5 columns on coordinates that increase (as GDAL writes them, so
/// that the rows are stored south-up), a fill value, and a valid range that masks some values.
fn grid_variable(dir: &Path, name: &str, leading: &[usize], deflate: Option<u8>) -> String {
    use serde_json::json;
    use terrio::multidim::{Array, ArrayInfo, Buffer, Dataset, Dimension, Group, NetcdfOptions, NetcdfWriter};
    let dim = |name: &str, size: usize, coordinate: bool| Dimension {
        name: name.into(),
        path: format!("/{name}"),
        size,
        unlimited: false,
        indexing_variable: coordinate.then(|| format!("/{name}")),
    };
    let declare = |name: &str, dimensions: Vec<Dimension>, chunks: Option<Vec<usize>>, attributes: serde_json::Value| {
        Array::declare(ArrayInfo {
            name: name.into(),
            path: format!("/{name}"),
            data_type: DataType::F32,
            dimensions,
            chunks,
            attributes,
            coordinates: vec![],
        })
        .unwrap()
    };
    let (rows, cols) = (7, 5);
    let (y, x) = (dim("y", rows, true), dim("x", cols, true));
    let mut dims: Vec<Dimension> = leading.iter().enumerate().map(|(i, n)| dim(&format!("lead{i}"), *n, false)).collect();
    dims.push(y.clone());
    dims.push(x.clone());
    let mut chunks = vec![1; leading.len()];
    chunks.extend([3, 3]);
    let mut root = Group::new("/");
    root.dimensions = dims.clone();
    root.arrays = vec![
        declare("y", vec![y.clone()], Some(vec![rows]), json!({"units": "m", "standard_name": "projection_y_coordinate"})),
        declare("x", vec![x.clone()], Some(vec![cols]), json!({"units": "m", "standard_name": "projection_x_coordinate"})),
        declare("b", dims, Some(chunks), json!({"_FillValue": -9999.0, "valid_range": [5.0, 150.0]})),
    ];
    root.arrays[2].set_attribute_type("_FillValue", DataType::F32).unwrap();
    root.arrays[2].set_attribute_type("valid_range", DataType::F32).unwrap();
    let path = dir.join(name);
    let floats = |values: Vec<f32>, shape: Vec<usize>| Buffer {
        data_type: DataType::F32,
        shape,
        bytes: values.iter().flat_map(|v| v.to_le_bytes()).collect(),
    };
    let mut writer =
        NetcdfWriter::create_with_options(&path, &Dataset { driver: "Memory".into(), root }, NetcdfOptions { deflate }).unwrap();
    writer.write_window("y", &[0], &floats((0..rows).map(|i| 1000.0 + 30.0 * i as f32).collect(), vec![rows])).unwrap();
    writer.write_window("x", &[0], &floats((0..cols).map(|i| 500.0 + 30.0 * i as f32).collect(), vec![cols])).unwrap();
    let n: usize = leading.iter().product::<usize>() * rows * cols;
    let mut shape = leading.to_vec();
    shape.extend([rows, cols]);
    let values = (0..n).map(|i| ((i * 7) % 200) as f32).collect();
    writer.write_window("b", &vec![0; shape.len()], &floats(values, shape)).unwrap();
    writer.close().unwrap();
    path.to_str().unwrap().to_string()
}

/// The fixtures of the repository that are rasters.
fn repository_files() -> Vec<String> {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out = Vec::new();
    for dir in ["netcdf_bands", "netcdf_filters", "float_reads", "hecras", ""] {
        let Ok(entries) = std::fs::read_dir(data.join(dir)) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if matches!(p.extension().and_then(|e| e.to_str()), Some("nc" | "h5")) {
                out.push(p.to_str().unwrap().to_string());
            }
        }
    }
    out.sort();
    out
}

/// Everything about a dataset but its pixels. The nodata value of each band is the one `band_nodata`
/// reports, and default band properties are left out, as a window source gives them for every band
/// where the whole read gives none.
fn description(ds: &RasterDataset) -> String {
    let mut d = ds.clone();
    d.raster.data = RasterData::new_filled(d.raster.data_type, 0, 0.0);
    d.band_nodata = (1..=d.raster.bands).map(|b| ds.band_nodata(b)).collect();
    d.band_metadata.clear();
    format!("{d:?}")
}

/// The values of a window of some bands of the whole dataset, band after band.
fn cut(ds: &RasterDataset, w: Window, bands: &[usize]) -> Vec<f64> {
    let all = ds.raster.data.to_f64_vec();
    let (cols, rows) = (ds.raster.cols, ds.raster.rows);
    let mut out = Vec::new();
    for &b in bands {
        for y in w.y..w.y + w.height {
            out.extend_from_slice(&all[(b - 1) * cols * rows + y * cols + w.x..][..w.width]);
        }
    }
    out
}

fn same(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Every name a file is opened by: the file's, and each of its subdatasets.
fn names(path: &str) -> Vec<String> {
    let mut out = vec![path.to_string()];
    if let Ok(ds) = terrio::open_raster(path) {
        for (k, v) in &ds.raster.metadata {
            if k.starts_with("SUBDATASET_") && k.ends_with("_NAME") {
                out.push(v.clone());
            }
        }
    }
    out
}

#[test]
fn a_variable_opened_by_window_reads_as_it_reads_whole() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mut paths = repository_files();
    for (t, b) in [(DataType::F32, BANDS), (DataType::I16, 1), (DataType::U8, BANDS), (DataType::F64, 2)] {
        paths.extend(files(dir.path(), t, b));
    }
    // South-up rows (increasing y), with one, two and three leading dimensions (the bands are
    // their product, the last varying fastest), chunked and not.
    for (i, (leading, deflate)) in
        [(vec![3], Some(1)), (vec![3], None), (vec![2, 3], Some(1)), (vec![2, 2, 2], None)].into_iter().enumerate()
    {
        paths.push(grid_variable(dir.path(), &format!("grid{i}.nc"), &leading, deflate));
    }
    let mut by_window = 0;
    for name in paths.iter().flat_map(|p| names(p)) {
        let Ok(eager) = terrio::open_raster(&name) else { continue };
        if eager.raster.cols * eager.raster.rows == 0 {
            continue;
        }
        let mut lazy = LazyRaster::open(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
        let whole = lazy.read().unwrap_or_else(|e| panic!("{name}: {e}"));
        // A variable read whole at open (complex, pixel-interleaved) is a raster in memory, whose
        // windows carry no dataset metadata, as before.
        if lazy.is_lazy() {
            assert_eq!(description(&whole), description(&eager), "{name}");
        }
        assert_eq!(whole.raster.data.data_type(), eager.raster.data.data_type(), "{name}");
        assert!(same(&whole.raster.data.to_f64_vec(), &eager.raster.data.to_f64_vec()), "{name}: the whole variable");
        by_window += usize::from(lazy.is_lazy());
        let (cols, rows, bands) = (eager.raster.cols, eager.raster.rows, eager.raster.bands);
        let mut windows = vec![
            Window { x: 0, y: 0, width: cols, height: rows },
            Window { x: cols - 1, y: rows - 1, width: 1, height: 1 },
            Window { x: 0, y: rows - 1, width: cols, height: 1 },
        ];
        if cols > 3 && rows > 3 {
            windows.push(Window { x: 1, y: 1, width: cols - 2, height: rows - 2 });
            windows.push(Window { x: cols - 3, y: 2, width: 3, height: rows - 3 });
        }
        let mut band_lists = vec![(1..=bands).collect::<Vec<_>>(), vec![bands], vec![bands, 1], vec![1, 1]];
        if bands > 2 {
            band_lists.push(vec![2, 3]);
        }
        for w in windows {
            for list in &band_lists {
                let read = lazy.read_window(w, &WindowOptions { bands: list.clone(), overview: None }).unwrap();
                assert!(same(&read.raster.data.to_f64_vec(), &cut(&eager, w, list)), "{name}: window {w:?} of bands {list:?}");
                assert_eq!(read.raster.data.data_type(), eager.raster.data.data_type(), "{name}");
            }
        }
    }
    assert!(by_window >= 14, "{by_window} of the variables were opened to be read by window");
}

/// The largest allocation made while `f` runs, on any thread.
fn largest_allocation_during(f: impl FnOnce()) -> usize {
    LARGEST.store(0, Ordering::SeqCst);
    f();
    LARGEST.load(Ordering::SeqCst)
}

static LARGEST: AtomicUsize = AtomicUsize::new(0);
/// The bytes allocated and not yet freed, and the most there were since the last reset.
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

/// The most bytes that were allocated at once while `f` runs, on any thread, above what was live
/// when it started.
fn peak_allocation_during(f: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    f();
    PEAK.load(Ordering::SeqCst) - before
}

struct Counting;

// SAFETY: every call is forwarded to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        grow(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LARGEST.fetch_max(new_size, Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        grow(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A window is read from the chunks or rows it covers alone: opening a 4 MB variable and reading a
/// few rows of it asks for no allocation of the variable's size.
#[test]
fn a_window_reads_only_what_it_covers() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let size = 1024;
    let cfg = RasterConfig {
        cols: size,
        rows: size,
        bands: 1,
        x_min: 0.0,
        y_min: 0.0,
        cell_size: 1.0,
        nodata: -9999.0,
        data_type: DataType::F32,
        crs: terrio::crs::SpatialRef::from_epsg(32631).unwrap().to_crs_info(),
        ..Default::default()
    };
    let values = (0..size * size).map(|i| (i % 1000) as f64).collect();
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::F32, values)).unwrap(), false);
    let mut paths = vec![
        write(dir.path(), "classic.nc", &ds, &[], None),
        write(dir.path(), "nc4.nc", &ds, &[("FORMAT", "NC4")], None),
        write(dir.path(), "deflate.nc", &ds, &[("FORMAT", "NC4C")], Some("DEFLATE")),
    ];
    for (from, to) in [(1, "nc4.h5"), (2, "deflate.h5")] {
        let h5 = dir.path().join(to);
        std::fs::copy(&paths[from], &h5).unwrap();
        paths.push(h5.to_str().unwrap().to_string());
    }
    let whole_bytes = size * size * 4;
    for path in &paths {
        let window = Window { x: 100, y: 500, width: 200, height: 4 };
        let eager = terrio::open_raster(path).unwrap();
        let mut values = Vec::new();
        let largest = largest_allocation_during(|| {
            let mut lazy = LazyRaster::open(path).unwrap();
            values = lazy.read_window(window, &WindowOptions::default()).unwrap().raster.data.to_f64_vec();
        });
        assert!(largest < whole_bytes / 2, "{path}: a window of 800 samples asked for {largest} bytes at once");
        assert!(same(&values, &cut(&eager, window, &[1])), "{path}");
        // One slice: no reservation of the window's size comes before the reader decodes it, so
        // the peak is what the reader holds (a classic variable's values are read in place; a
        // netCDF-4 one's raw bytes and decoded values coexist, a deflated one's chunk besides),
        // which a reservation would have raised by the window's size.
        let wide = Window { x: 0, y: 100, width: size, height: 64 };
        let bytes = wide.width * wide.height * 4;
        let mut lazy = LazyRaster::open(path).unwrap();
        let peak = peak_allocation_during(|| {
            lazy.read_window(wide, &WindowOptions::default()).unwrap();
        });
        let most = if path.ends_with("classic.nc") {
            bytes + bytes / 4
        } else if path.contains("deflate") {
            2 * bytes + bytes / 2
        } else {
            3 * bytes + bytes / 4
        };
        assert!(peak <= most, "{path}: a window of {bytes} bytes held {peak} bytes at once");
        // Reading the whole variable allocates it: the measure sees what it is meant to.
        let largest = largest_allocation_during(|| {
            terrio::open_raster(path).unwrap();
        });
        assert!(largest >= whole_bytes, "{path}: the whole variable asked for {largest} bytes at once");
    }
}

/// The rows of a variable on increasing y are stored bottom first and read top first, with values
/// outside the valid range masked, as a whole read gives them: the lazy read does the same for
/// each window and for the bands of several leading dimensions.
#[test]
fn south_up_rows_and_leading_dimensions_are_read_in_order() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = grid_variable(dir.path(), "grid.nc", &[2, 3], Some(1));
    let mut lazy = LazyRaster::open(&path).unwrap();
    assert!(lazy.is_lazy());
    assert_eq!((lazy.width(), lazy.height(), lazy.band_count()), (5, 7, 6));
    // The file's value at (band, row, column), masked by the valid range.
    let stored = |band: usize, row: usize, col: usize| {
        let v = (((band * 7 + row) * 5 + col) * 7 % 200) as f64;
        if (5.0..=150.0).contains(&v) { v } else { -9999.0 }
    };
    for (w, bands) in [
        (Window { x: 0, y: 0, width: 5, height: 7 }, vec![1, 2, 3, 4, 5, 6]),
        (Window { x: 1, y: 0, width: 3, height: 2 }, vec![5, 2]),
        (Window { x: 4, y: 5, width: 1, height: 2 }, vec![6]),
        (Window { x: 0, y: 3, width: 5, height: 1 }, vec![4, 4, 1]),
    ] {
        let read = lazy.read_window(w, &WindowOptions { bands: bands.clone(), overview: None }).unwrap().raster.data.to_f64_vec();
        let mut expected = Vec::new();
        for &b in &bands {
            for y in w.y..w.y + w.height {
                // Raster row `y` from the top is the file's row `6 - y`.
                expected.extend((w.x..w.x + w.width).map(|x| stored(b - 1, 6 - y, x)));
            }
        }
        assert!(same(&read, &expected), "window {w:?} of bands {bands:?}: {read:?} against {expected:?}");
    }
}

/// A file the window reader cannot open is left to the whole read: `LazyRaster::open` gives what
/// `open_raster` gives, here its refusal.
#[test]
fn a_file_the_window_reader_refuses_is_left_to_the_whole_read() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["not.nc", "not.h5", "NETCDF:\"missing.nc\":b"] {
        let path = if name.contains(':') { name.to_string() } else { dir.path().join(name).to_str().unwrap().to_string() };
        if !name.contains(':') {
            std::fs::write(&path, b"this is not a scientific data file").unwrap();
        }
        let whole = terrio::open_raster(&path).err().map(|e| e.to_string());
        let lazy = LazyRaster::open(&path).err().map(|e| e.to_string());
        assert!(whole.is_some(), "{name}");
        assert_eq!(lazy, whole, "{name}");
    }
}

/// A GeoTIFF named `.h5` or `.nc` is opened by its content, as before: the window reader's refusal
/// leaves it to the readers that sniff.
#[test]
fn a_geotiff_with_a_netcdf_or_hdf5_name_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let tif = write_geotiff(dir.path());
    for name in ["x.h5", "x.nc"] {
        let path = dir.path().join(name);
        std::fs::copy(&tif, &path).unwrap();
        let lazy = LazyRaster::open(path.to_str().unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((lazy.width(), lazy.height(), lazy.band_count()), (COLS, ROWS, 1), "{name}");
    }
}

fn write_geotiff(dir: &Path) -> String {
    let path = dir.join("a.tif").to_str().unwrap().to_string();
    let options = RasterWriteOptions { driver: Some(RasterDriver::GTiff), ..Default::default() };
    terrio::write_raster_dataset(&dataset(DataType::U8, 1), &path, &options).unwrap();
    path
}

/// Big-endian HDF5 datasets (written by h5py as `>f4`, `>i2` and `>u2`, contiguous and chunked) read
/// by window as they read whole, which GDAL 3.13.3 checked to give the same values.
#[test]
fn big_endian_windows_equal_the_whole_read() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf5_big_endian.h5");
    let expected: Vec<f64> = (0..3 * 8 * 10).map(|i| ((i * 37 + 3) % 1000) as f64).collect();
    for name in ["f4", "i2", "u2"] {
        for layout in ["contiguous", "chunked"] {
            let subdataset = format!("HDF5:\"{}\"://{name}_{layout}", file.display());
            let whole = terrio::open_raster(&subdataset).unwrap();
            assert!(same(&whole.raster.data.to_f64_vec(), &expected), "{subdataset}");
            let mut lazy = LazyRaster::open(&subdataset).unwrap();
            assert!(lazy.is_lazy(), "{subdataset}");
            for (w, bands) in [
                (Window { x: 0, y: 0, width: 10, height: 8 }, vec![1, 2, 3]),
                (Window { x: 3, y: 2, width: 5, height: 4 }, vec![3, 1]),
                (Window { x: 9, y: 7, width: 1, height: 1 }, vec![2]),
            ] {
                let read = lazy.read_window(w, &WindowOptions { bands: bands.clone(), overview: None }).unwrap();
                assert!(same(&read.raster.data.to_f64_vec(), &cut(&whole, w, &bands)), "{subdataset}: {w:?} of {bands:?}");
            }
        }
    }
}

/// Serves `file` at `/<name>` and counts the body bytes it sends.
#[cfg(all(feature = "remote", not(target_family = "wasm")))]
fn serve(file: PathBuf) -> (String, std::sync::Arc<AtomicUsize>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let sent = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = sent.clone();
    let name = file.file_name().unwrap().to_str().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (file, counter, name) = (file.clone(), counter.clone(), name.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap_or(0);
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse::<usize>().unwrap_or(0), b.parse::<usize>().ok()));
                    }
                }
                let head_only = first.starts_with("HEAD");
                if !first.contains(&format!("/{name}")) {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                let data = std::fs::read(&file).unwrap();
                let len = data.len();
                let (status, a, b) = match range {
                    Some((a, b)) if a < len => ("206 Partial Content", a, b.unwrap_or(len - 1).min(len - 1)),
                    _ => ("200 OK", 0, len - 1),
                };
                let body = if head_only { Vec::new() } else { data[a..=b].to_vec() };
                counter.fetch_add(body.len(), Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{len}\r\nConnection: close\r\n\r\n",
                    if head_only { len } else { body.len() }
                );
                let _ = stream.write_all(&[head.into_bytes(), body].concat());
            });
        }
    });
    (url, sent)
}

/// A remote file named by `NETCDF:"url":variable` is downloaded once, whether it is opened by
/// window, or refused for a variable it has not: the failure is not a second download.
#[cfg(all(feature = "remote", not(target_family = "wasm")))]
#[test]
fn a_remote_file_is_downloaded_once_when_it_fails_to_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // Without the block cache, which would answer a second download of this small file.
    let cache = terrio::block_cache::max_bytes();
    terrio::block_cache::set_max_bytes(0);
    let dir = tempfile::tempdir().unwrap();
    let big = {
        let cfg = RasterConfig { cols: 700, rows: 700, bands: 1, nodata: -1.0, data_type: DataType::F32, ..Default::default() };
        let values = (0..700 * 700).map(|i| (i % 997) as f64).collect();
        RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::F32, values)).unwrap(), false)
    };
    let path = write(dir.path(), "remote.nc", &big, &[("FORMAT", "NC4")], None);
    let size = std::fs::metadata(&path).unwrap().len() as usize;
    let h5 = dir.path().join("remote.h5");
    std::fs::copy(&path, &h5).unwrap();
    for (file, prefix, variable, ok) in [
        ("remote.nc", "NETCDF", "Band1", true),
        ("remote.nc", "NETCDF", "nosuchvariable", false),
        ("remote.h5", "HDF5", "//nosuchdataset", false),
    ] {
        let (url, sent) = serve(dir.path().join(file));
        let name = format!("{prefix}:\"{url}/{file}\":{variable}");
        let result = LazyRaster::open(&name);
        assert_eq!(result.is_ok(), ok, "{name}: {:?}", result.as_ref().err());
        assert!(sent.load(Ordering::SeqCst) <= size + size / 2, "{name}: {} bytes sent for a file of {size}", sent.load(Ordering::SeqCst));
    }
    terrio::block_cache::set_max_bytes(cache);
}

/// A character variable of a netCDF-4 file (an HDF5 fixed-length string, written by h5py) is refused
/// when the file is opened, as the whole read refuses it, not at the first window.
#[test]
fn a_netcdf4_character_variable_is_refused_at_open() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_char_in_hdf5.nc");
    for name in [format!("NETCDF:\"{}\":c", file.display()), file.display().to_string()] {
        let whole = terrio::open_raster(&name).err().map(|e| e.to_string());
        assert!(whole.is_some(), "{name}");
        assert_eq!(LazyRaster::open(&name).err().map(|e| e.to_string()), whole, "{name}");
    }
}

/// An HDF5 file with a user block (512 bytes before the superblock, written by h5py) is read whole
/// at open, its copy in memory dropped, as before; its values are the whole read's.
#[test]
fn a_file_with_a_user_block_is_read_whole() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf5_user_block.h5");
    for name in ["d", "chunked"] {
        let subdataset = format!("HDF5:\"{}\"://{name}", file.display());
        let eager = terrio::open_raster(&subdataset).unwrap();
        let mut lazy = LazyRaster::open(&subdataset).unwrap();
        assert!(!lazy.is_lazy(), "{subdataset}");
        assert!(same(&lazy.read().unwrap().raster.data.to_f64_vec(), &eager.raster.data.to_f64_vec()), "{subdataset}");
        let expected: Vec<f64> = (0..2 * 6 * 8).map(|i| ((i * 13 + 1) % 100) as f64).collect();
        assert!(same(&eager.raster.data.to_f64_vec(), &expected), "{subdataset}");
    }
}
