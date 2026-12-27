// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A netCDF variable or an HDF5 dataset opened to be read by window decodes the chunks (or the
//! rows of a contiguous variable) a window covers, not the whole variable, and gives the values,
//! nodata, type, georeferencing and metadata that reading it whole gives.

#![cfg(not(target_family = "wasm"))]

use std::path::{Path, PathBuf};
use terrio::formats::RasterDriver;
use terrio::raster::RasterData;
use terrio::{DataType, LazyRaster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The tests share the allocator's measure, and every test holds this: another test's allocations
/// would otherwise count in a measured one.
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
    for dir in [
        "netcdf_bands",
        "netcdf_filters",
        "netcdf_order",
        "netcdf_unsigned",
        "netcdf_int64_unsigned",
        "netcdf_user_defined",
        "rotated_pole",
        "float_reads",
        "hecras",
        "",
    ] {
        let Ok(entries) = std::fs::read_dir(data.join(dir)) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            // Not the 2.3 GB dataset of `a_variable_larger_than_the_memory...`, which is not read whole.
            let large = p.file_name().is_some_and(|n| n == "hdf5_sparse_large.h5");
            if !large && matches!(p.extension().and_then(|e| e.to_str()), Some("nc" | "h5")) {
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
    if let Some(int_nd) = ds.integer_nodata() {
        d.set_integer_nodata(Some(int_nd));
    }
    d.band_nodata = (1..=d.raster.bands).map(|b| ds.band_nodata(b)).collect();
    d.band_metadata.clear();
    format!("{d:?}")
}

/// The values of a window of some bands of the whole dataset, band after band, in native storage.
fn cut_data(ds: &RasterDataset, w: Window, bands: &[usize]) -> RasterData {
    let (cols, rows) = (ds.raster.cols, ds.raster.rows);
    macro_rules! slice_buf {
        ($variant:ident, $src:expr) => {{
            let mut out = Vec::with_capacity(bands.len() * w.width * w.height);
            for &b in bands {
                for y in w.y..w.y + w.height {
                    out.extend_from_slice(&$src[(b - 1) * cols * rows + y * cols + w.x..][..w.width]);
                }
            }
            RasterData::$variant(out)
        }};
    }
    match &ds.raster.data {
        RasterData::U8(v) => slice_buf!(U8, v),
        RasterData::I8(v) => slice_buf!(I8, v),
        RasterData::U16(v) => slice_buf!(U16, v),
        RasterData::I16(v) => slice_buf!(I16, v),
        RasterData::U32(v) => slice_buf!(U32, v),
        RasterData::I32(v) => slice_buf!(I32, v),
        RasterData::U64(v) => slice_buf!(U64, v),
        RasterData::I64(v) => slice_buf!(I64, v),
        RasterData::F32(v) => slice_buf!(F32, v),
        RasterData::F64(v) => slice_buf!(F64, v),
    }
}

/// Compares integer buffers in their native type and floating-point buffers bitwise.
fn same_data(a: &RasterData, b: &RasterData) -> bool {
    match (a, b) {
        (RasterData::U8(x), RasterData::U8(y)) => x == y,
        (RasterData::I8(x), RasterData::I8(y)) => x == y,
        (RasterData::U16(x), RasterData::U16(y)) => x == y,
        (RasterData::I16(x), RasterData::I16(y)) => x == y,
        (RasterData::U32(x), RasterData::U32(y)) => x == y,
        (RasterData::I32(x), RasterData::I32(y)) => x == y,
        (RasterData::U64(x), RasterData::U64(y)) => x == y,
        (RasterData::I64(x), RasterData::I64(y)) => x == y,
        (RasterData::F32(x), RasterData::F32(y)) => x.len() == y.len() && x.iter().zip(y).all(|(u, v)| u.to_bits() == v.to_bits()),
        (RasterData::F64(x), RasterData::F64(y)) => x.len() == y.len() && x.iter().zip(y).all(|(u, v)| u.to_bits() == v.to_bits()),
        _ => false,
    }
}

/// The values of a window of some bands of the whole dataset, band after band.
fn cut(ds: &RasterDataset, w: Window, bands: &[usize]) -> Vec<f64> {
    cut_data(ds, w, bands).to_f64_vec()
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
    // their product, the last varying fastest), deflated and uncompressed (chunked by NetcdfWriter).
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
            let whole_int: Vec<Option<i128>> = (1..=eager.raster.bands).map(|b| whole.band_integer_nodata(b)).collect();
            let eager_int: Vec<Option<i128>> = (1..=eager.raster.bands).map(|b| eager.band_integer_nodata(b)).collect();
            assert_eq!(whole_int, eager_int, "{name}: band_integer_nodata");
        }
        assert_eq!(whole.raster.data.data_type(), eager.raster.data.data_type(), "{name}");
        assert!(same_data(&whole.raster.data, &eager.raster.data), "{name}: the whole variable");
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
                assert!(same_data(&read.raster.data, &cut_data(&eager, w, list)), "{name}: window {w:?} of bands {list:?}");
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
/// The bytes allocated since the start, freed or not, except those of an allocation freed straight
/// away, before any other: the reservation that checks a large allocation can be made is no buffer.
static TOTAL: AtomicUsize = AtomicUsize::new(0);
/// The latest allocation (address) while no other has been made since, else 0.
static LATEST: AtomicUsize = AtomicUsize::new(0);

fn grow(bytes: usize) {
    TOTAL.fetch_add(bytes, Ordering::Relaxed);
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
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LATEST.store(ptr as usize, Ordering::Relaxed);
            LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
            grow(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if LATEST.compare_exchange(ptr as usize, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            TOTAL.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        LATEST.store(0, Ordering::Relaxed);
        if !new_ptr.is_null() {
            LARGEST.fetch_max(new_size, Ordering::Relaxed);
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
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
        // the peak is what the reader holds (both positional-storage classic and netCDF-4 hold the
        // window's raw bytes and decoded values together; a deflated one's chunk besides),
        // which a reservation would have raised by the window's size.
        let wide = Window { x: 0, y: 100, width: size, height: 64 };
        let bytes = wide.width * wide.height * 4;
        let mut lazy = LazyRaster::open(path).unwrap();
        let peak = peak_allocation_during(|| {
            lazy.read_window(wide, &WindowOptions::default()).unwrap();
        });
        let most = if path.ends_with("classic.nc") {
            2 * bytes + bytes / 4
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

/// The whole of a contiguous HDF5 dataset of a host-order type is read once into its pixels: the
/// file's bytes are read into one buffer and copied into the result, with no third buffer for a
/// raw copy that is then decoded, and the values are the whole read's.
#[test]
fn a_whole_contiguous_hdf5_dataset_is_read_into_its_pixels() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let (cols, rows) = (512, 256);
    for data_type in [DataType::F32, DataType::I16, DataType::U8] {
        let cfg = RasterConfig { cols, rows, bands: 2, data_type, nodata: 7.0, cell_size: 1.0, ..Default::default() };
        let values = (0..cols * rows * 2).map(|i| ((i * 31 + i / cols) % 120) as f64).collect();
        let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::from_f64_vec(data_type, values)).unwrap(), true);
        let nc = write(dir.path(), &format!("{data_type:?}.nc"), &ds, &[("FORMAT", "NC4")], None);
        let h5 = dir.path().join(format!("{data_type:?}.h5"));
        std::fs::copy(&nc, &h5).unwrap();
        let path = h5.to_str().unwrap();
        let eager = terrio::open_raster(path).unwrap();
        let mut lazy = LazyRaster::open(path).unwrap();
        assert!(lazy.is_lazy(), "{path}");
        let bytes = cols * rows * 2 * data_type.size_bytes();
        let all = Window { x: 0, y: 0, width: cols, height: rows };
        TOTAL.store(0, Ordering::SeqCst);
        let read = lazy.read_window(all, &WindowOptions::default()).unwrap();
        let total = TOTAL.load(Ordering::SeqCst);
        assert!(same_data(&read.raster.data, &eager.raster.data), "{path}");
        assert!(total < 2 * bytes + bytes / 4, "{path}: reading {bytes} bytes allocated {total}");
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
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let missing_subdataset = format!("NETCDF:\"{}\":b", dir.path().join("missing.nc").display());
    for (label, path, create) in [
        ("not.nc", dir.path().join("not.nc").to_str().unwrap().to_string(), true),
        ("not.h5", dir.path().join("not.h5").to_str().unwrap().to_string(), true),
        ("NETCDF missing", missing_subdataset, false),
    ] {
        if create {
            std::fs::write(&path, b"this is not a scientific data file").unwrap();
        }
        let whole = terrio::open_raster(&path).err().map(|e| e.to_string());
        let lazy = LazyRaster::open(&path).err().map(|e| e.to_string());
        assert!(whole.is_some(), "{label}");
        assert_eq!(lazy, whole, "{label}");
    }
}

/// A GeoTIFF named `.h5` or `.nc` is opened by its content, as before: the window reader's refusal
/// leaves it to the readers that sniff.
#[test]
fn a_geotiff_with_a_netcdf_or_hdf5_name_still_opens() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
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

/// Running local HTTP range server that stops accepting connections and joins its threads on drop.
#[cfg(all(feature = "remote", not(target_family = "wasm")))]
struct TestServer {
    addr: std::net::SocketAddr,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(all(feature = "remote", not(target_family = "wasm")))]
impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Serves `file` at `/<name>` and counts the body bytes it sends.
#[cfg(all(feature = "remote", not(target_family = "wasm")))]
fn serve(file: PathBuf) -> (String, std::sync::Arc<AtomicUsize>, TestServer) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let sent = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = sent.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop.clone();
    let name = file.file_name().unwrap().to_str().unwrap().to_string();
    let handle = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for stream in listener.incoming() {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { continue };
            let (file, counter, name) = (file.clone(), counter.clone(), name.clone());
            workers.push(std::thread::spawn(move || {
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
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });
    (url, sent, TestServer { addr, stop, handle: Some(handle) })
}

/// A remote file named by `NETCDF:"url":variable` that opens by window is read in place, by range;
/// one refused for a variable it has not is downloaded once: the failure is not a second download.
#[cfg(all(feature = "remote", not(target_family = "wasm")))]
#[test]
fn a_remote_file_is_downloaded_once_when_it_fails_to_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // Without the block cache, which would answer a second download of this small file.
    struct RestoreCache(u64);
    impl Drop for RestoreCache {
        fn drop(&mut self) {
            terrio::block_cache::set_max_bytes(self.0);
        }
    }
    let _restore = RestoreCache(terrio::block_cache::max_bytes());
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
        let (url, sent, _server) = serve(dir.path().join(file));
        let name = format!("{prefix}:\"{url}/{file}\":{variable}");
        let result = LazyRaster::open(&name);
        assert_eq!(result.is_ok(), ok, "{name}: {:?}", result.as_ref().err());
        if let Ok(lazy) = &result {
            // The file as it was named, not the copy downloaded for it.
            assert_eq!(lazy.file_list().unwrap(), vec![format!("{url}/{file}")], "{name}");
        } else {
            let msg = result.as_ref().err().unwrap().to_string();
            let target = variable.trim_start_matches('/');
            assert!(msg.contains(target), "{name}: expected error mentioning '{target}', got: {msg}");
        }
        // With GDAL built in, a name the pure readers refuse is handed to GDAL by its URL (as
        // `open_raster` does, so that the names of a geolocated raster's arrays stay valid), which
        // reads the file again: the count holds for the refusals without it.
        if cfg!(not(feature = "gdal")) || ok {
            let transferred = sent.load(Ordering::SeqCst);
            if ok {
                assert!(transferred < size / 2, "{name}: expected ranges of the file ({transferred} of {size} bytes)");
            } else {
                assert!(transferred >= size, "{name}: expected file to be fetched ({transferred} < {size} bytes)");
                assert!(transferred <= size + size / 2, "{name}: {transferred} bytes sent for a file of {size}");
            }
        }
    }
}

/// A character variable of a netCDF-4 file (an HDF5 fixed-length string, written by h5py) is refused
/// when the file is opened, as the whole read refuses it, not at the first window.
#[test]
fn a_netcdf4_character_variable_is_refused_at_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_char_in_hdf5.nc");
    for name in [format!("NETCDF:\"{}\":c", file.display()), file.display().to_string()] {
        let whole = terrio::open_raster(&name).err().map(|e| e.to_string());
        assert!(whole.is_some(), "{name}");
        assert_eq!(LazyRaster::open(&name).err().map(|e| e.to_string()), whole, "{name}");
    }
}

/// An HDF5 file with a user block (512 bytes before the superblock, written by h5py) opens by
/// window through `hdf5-reader`'s offset-aware file handle without copying the file; its values
/// and sub-window reads match the whole read's.
#[test]
fn a_file_with_a_user_block_is_read_by_window() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf5_user_block.h5");
    for name in ["d", "chunked"] {
        let subdataset = format!("HDF5:\"{}\"://{name}", file.display());
        let eager = terrio::open_raster(&subdataset).unwrap();
        let mut lazy = LazyRaster::open(&subdataset).unwrap();
        assert_eq!(lazy.is_lazy(), cfg!(any(unix, windows)), "{subdataset}");
        let sub = lazy.read_window(terrio::Window { x: 2, y: 1, width: 3, height: 2 }, &Default::default()).unwrap();
        let expected_sub: Vec<f64> = [0usize, 1]
            .into_iter()
            .flat_map(|b| (1..3).flat_map(move |y| (2..5).map(move |x| (((b * 48 + y * 8 + x) * 13 + 1) % 100) as f64)))
            .collect();
        assert!(same(&sub.raster.data.to_f64_vec(), &expected_sub), "{subdataset} window");
        assert!(same(&lazy.read().unwrap().raster.data.to_f64_vec(), &eager.raster.data.to_f64_vec()), "{subdataset}");
        let expected: Vec<f64> = (0..2 * 6 * 8).map(|i| ((i * 13 + 1) % 100) as f64).collect();
        assert!(same(&eager.raster.data.to_f64_vec(), &expected), "{subdataset}");
    }
}

/// A dataset whose chunks use a filter the reader lacks (LZF, written by h5py) is refused when it
/// is opened, as the whole read refuses it, so that the whole read's fallbacks (GDAL's) apply.
#[test]
fn a_dataset_with_an_unsupported_filter_is_refused_at_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // The second also has its first chunk unwritten (its fill value, no decoding): the filter is
    // met by the first chunk that was written.
    for fixture in ["hdf5_unsupported_filter.h5", "hdf5_unsupported_filter_sparse.h5"] {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(fixture);
        for name in [format!("HDF5:\"{}\"://d", file.display()), format!("NETCDF:\"{}\":d", file.display())] {
            let whole = terrio::open_raster(&name).err().map(|e| e.to_string());
            assert!(whole.as_ref().is_some_and(|e| e.contains("unsupported filter")), "{name}: {whole:?}");
            assert_eq!(LazyRaster::open(&name).err().map(|e| e.to_string()), whole, "{name}");
        }
    }
}

/// The files a lazy raster reads are listed as they were named, not as the copy of a remote file.
#[test]
fn a_lazy_raster_lists_the_file_as_it_was_named() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "named.nc", &dataset(DataType::F32, 1), &[("FORMAT", "NC4")], None);
    for name in [path.clone(), format!("NETCDF:\"{path}\":Band1")] {
        let lazy = LazyRaster::open(&name).unwrap();
        assert!(lazy.is_lazy());
        assert_eq!(lazy.file_list().unwrap(), vec![path.clone()], "{name}");
    }
}

/// A dataset (24,000 x 24,000 Float32, 2.3 GB, one chunk written, the rest its fill value, written
/// by h5py) is opened by window and read by window under a 4 GiB and a 2 GiB limit on the address space, which
/// `usable_memory` honours; reading it whole is refused as a `ResourceLimit` before anything is
/// allocated (its raw and decoded buffers would not fit together), not by running out of memory.
/// The limit is set for a child process running this test, as the allocator tests of this file
/// measure the process.
#[cfg(target_os = "linux")]
#[test]
fn a_variable_larger_than_the_memory_opens_by_window_and_is_refused_whole() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf5_sparse_large.h5");
    let parse_as_limits = || -> (Option<u64>, Option<u64>) {
        let text = std::fs::read_to_string("/proc/self/limits").unwrap_or_default();
        let Some(rest) = text.lines().find_map(|l| l.strip_prefix("Max address space")) else {
            return (None, None);
        };
        let mut tokens = rest.split_whitespace();
        let soft = tokens.next().and_then(|v| v.parse::<u64>().ok());
        let hard = tokens.next().and_then(|v| v.parse::<u64>().ok());
        (soft, hard)
    };
    if let Some(expected_kib) = std::env::var("TERRIO_SPARSE_CHILD").ok().and_then(|v| v.parse::<u64>().ok()) {
        let (soft, _) = parse_as_limits();
        assert!(
            soft.is_some_and(|s| s <= expected_kib * 1024),
            "expected effective address-space soft limit <= {} bytes, got {soft:?}",
            expected_kib * 1024
        );
    } else {
        let test = "a_variable_larger_than_the_memory_opens_by_window_and_is_refused_whole";
        let (_, hard) = parse_as_limits();
        // 4 GiB: the raw and decoded buffers of a whole read would not fit together; 2 GiB: even
        // the raw dataset does not fit. Skip any case whose requested limit exceeds an inherited
        // hard address-space limit.
        for limit_kib in [4_194_304u64, 2_097_152] {
            if hard.is_some_and(|h| limit_kib * 1024 > h) {
                continue;
            }
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("ulimit -v {limit_kib} && exec \"$0\" --exact {test}"))
                .arg(std::env::current_exe().unwrap())
                .env("TERRIO_SPARSE_CHILD", limit_kib.to_string())
                .status()
                .unwrap();
            assert!(status.success(), "the child under a {limit_kib} KiB limit failed");
        }
        return;
    }
    // The netCDF reader turns a grid without coordinates north-up, as GDAL does: the written chunk
    // is at the bottom.
    for (name, written_at, rows_reversed) in
        [(format!("HDF5:\"{}\"://d", file.display()), 0, false), (format!("NETCDF:\"{}\":d", file.display()), 23_998, true)]
    {
        let mut lazy = LazyRaster::open(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(lazy.is_lazy(), "{name}");
        let origin = lazy.read_window(Window { x: 0, y: written_at, width: 3, height: 2 }, &WindowOptions::default()).unwrap();
        let expected = if rows_reversed { [128.0, 129.0, 130.0, 0.0, 1.0, 2.0] } else { [0.0, 1.0, 2.0, 128.0, 129.0, 130.0] };
        assert!(same(&origin.raster.data.to_f64_vec(), &expected), "{name}");
        let far = lazy.read_window(Window { x: 20_000, y: 15_000, width: 2, height: 2 }, &WindowOptions::default()).unwrap();
        assert!(same(&far.raster.data.to_f64_vec(), &[-1.0; 4]), "{name}");
        let whole = Window::full(24_000, 24_000);
        assert!(matches!(lazy.read_window(whole, &WindowOptions::default()), Err(terrio::Error::ResourceLimit(_))), "{name}");
        assert!(matches!(lazy.read(), Err(terrio::Error::ResourceLimit(_))), "{name}");
    }
}

/// The same file, named as a netCDF-4 file, is read by the netCDF reader, which locates its
/// superblock after the user block itself: windows, lazy or whole, equal the whole read (and GDAL
/// 3.13.3's values, checked once).
#[test]
fn a_netcdf4_file_with_a_user_block_reads_by_window_as_it_reads_whole() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hdf5_user_block.h5");
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("user_block.nc");
    std::fs::copy(&file, &copy).unwrap();
    for name in ["d", "chunked"] {
        let subdataset = format!("NETCDF:\"{}\":{name}", copy.display());
        let eager = terrio::open_raster(&subdataset).unwrap();
        let mut lazy = LazyRaster::open(&subdataset).unwrap();
        assert_eq!(lazy.is_lazy(), cfg!(any(unix, windows)), "{subdataset}: positional-storage targets read by window");
        assert!(same(&lazy.read().unwrap().raster.data.to_f64_vec(), &eager.raster.data.to_f64_vec()), "{subdataset}");
        for (w, bands) in
            [(Window { x: 0, y: 0, width: 8, height: 6 }, vec![1, 2]), (Window { x: 2, y: 1, width: 5, height: 3 }, vec![2, 1])]
        {
            let read = lazy.read_window(w, &WindowOptions { bands: bands.clone(), overview: None }).unwrap();
            assert!(same(&read.raster.data.to_f64_vec(), &cut(&eager, w, &bands)), "{subdataset}: {w:?}");
        }
        // The values are the file's, rows turned north-up (no coordinates): the file's row r is row 5 - r.
        let at = |band: usize, row: usize, col: usize| (((band * 6 + (5 - row)) * 8 + col) * 13 + 1) as f64 % 100.0;
        let expected: Vec<f64> = (0..2).flat_map(|b| (0..6).flat_map(move |r| (0..8).map(move |c| at(b, r, c)))).collect();
        assert!(same(&eager.raster.data.to_f64_vec(), &expected), "{subdataset}");
    }
}

/// A classic file with a record dimension (10 records of one 6 x 8 Float32 variable, written by
/// hand) and the same cut off inside its last record, as an interrupted download is: the reader
/// refuses the cut file when it is opened, as it does the whole read, not at the last band.
#[test]
fn a_classic_record_variable_cut_inside_its_last_record_is_refused_at_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let name = |s: &str| [&(s.len() as i32).to_be_bytes()[..], s.as_bytes(), &vec![0; (4 - s.len() % 4) % 4]].concat();
    let (records, rows, cols) = (10usize, 6usize, 8usize);
    let mut header = b"CDF\x01".to_vec();
    header.extend((records as i32).to_be_bytes());
    header.extend([0x0A_i32, 3].iter().flat_map(|v| v.to_be_bytes()));
    for (dimension, size) in [("time", 0), ("y", rows as i32), ("x", cols as i32)] {
        header.extend(name(dimension));
        header.extend(size.to_be_bytes());
    }
    header.extend([0_i32, 0].iter().flat_map(|v| v.to_be_bytes()));
    header.extend([0x0B_i32, 1].iter().flat_map(|v| v.to_be_bytes()));
    header.extend(name("b"));
    header.extend([3_i32, 0, 1, 2, 0, 0, 5, (rows * cols * 4) as i32].iter().flat_map(|v| v.to_be_bytes()));
    header.extend(((header.len() + 4) as i32).to_be_bytes());
    let mut file = header;
    file.extend((0..records * rows * cols).flat_map(|i| ((i * 7 % 100) as f32).to_be_bytes()));
    let dir = tempfile::tempdir().unwrap();
    let whole = dir.path().join("records.nc");
    let cut = dir.path().join("cut.nc");
    std::fs::write(&whole, &file).unwrap();
    std::fs::write(&cut, &file[..file.len() - rows * cols * 2]).unwrap();
    let (whole, cut) = (format!("NETCDF:\"{}\":b", whole.display()), format!("NETCDF:\"{}\":b", cut.display()));
    let mut lazy = LazyRaster::open(&whole).unwrap();
    assert_eq!(lazy.band_count(), records);
    let last =
        lazy.read_window(Window { x: 0, y: 0, width: 2, height: 1 }, &WindowOptions { bands: vec![records], overview: None }).unwrap();
    assert_eq!(last.raster.data.len(), 2);
    let refused = terrio::open_raster(&cut).err().map(|e| e.to_string());
    // With GDAL built in, the whole read falls back to it, which opens the cut file (its missing
    // record reads as zeros): both then agree that it opens, as they agree on the refusal.
    if cfg!(not(feature = "gdal")) {
        assert!(refused.as_ref().is_some_and(|e| e.contains("declares 10 records")), "{refused:?}");
    }
    assert_eq!(LazyRaster::open(&cut).err().map(|e| e.to_string()), refused);
}

/// Repeated bands in a netCDF-4 or HDF5 window preserve requested order and duplicates while
/// decoding each distinct band once.
#[test]
fn repeated_bands_in_netcdf_and_hdf5_windows_match_whole_read() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let ds = dataset(DataType::F32, BANDS);
    let nc = write(dir.path(), "cube.nc", &ds, &[("FORMAT", "NC4C")], Some("DEFLATE"));
    let h5 = dir.path().join("cube.h5");
    std::fs::copy(&nc, &h5).unwrap();
    let w = Window { x: 2, y: 1, width: 4, height: 3 };
    let req = vec![3, 1, 2, 3, 1, 1];
    for p in [nc.as_str(), h5.to_str().unwrap()] {
        let eager = terrio::open_raster(p).unwrap();
        let mut lazy = LazyRaster::open(p).unwrap();
        assert!(lazy.is_lazy(), "{p}");
        let got = lazy.read_window(w, &WindowOptions { bands: req.clone(), overview: None }).unwrap();
        assert!(same_data(&got.raster.data, &cut_data(&eager, w, &req)), "{p}");
    }
}

/// A truncated contiguous south-up netCDF-4 file that retains headers and the first sample in its
/// last file row but loses the final sample is refused at open, matching `open_raster`.
#[test]
fn truncated_south_up_contiguous_netcdf4_is_refused_at_open() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    // Uncompressed NC4 writes a contiguous dataset whose 2x2 UInt16 payload sits at the end of
    // the file; without CRS/coordinates its rows are stored south-up.
    let cfg = RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::U16, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U16(vec![10, 20, 30, 40])).unwrap(), false);
    let full = write(dir.path(), "full.nc", &ds, &[("FORMAT", "NC4")], None);
    let intact = LazyRaster::open(&full).unwrap();
    assert!(intact.is_lazy(), "intact contiguous NC4 file opens by window");
    let bytes = std::fs::read(&full).unwrap();
    let trunc = dir.path().join("trunc.nc");
    // Drop only the final 2 bytes (the last sample of the contiguous payload) while keeping all
    // headers and the first 3 samples intact.
    std::fs::write(&trunc, &bytes[..bytes.len() - 2]).unwrap();
    let p = trunc.to_str().unwrap();
    assert!(terrio::open_raster(p).is_err());
    assert!(LazyRaster::open(p).is_err());
}

/// Calling `shared()` on an unmasked netCDF or HDF5 window source keeps the whole-read GeoTIFF
/// write route, opts out of tile-archive streaming, and writes identical pixels.
#[test]
fn shared_netcdf_or_hdf5_writes_geotiff_identically() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let ds = dataset(DataType::F32, 1);
    let nc = write(dir.path(), "src.nc", &ds, &[("FORMAT", "NC4")], None);
    let h5 = dir.path().join("src.h5");
    std::fs::copy(&nc, &h5).unwrap();
    let out_pmtiles = dir.path().join("out.pmtiles");
    for (idx, src) in [nc.as_str(), h5.to_str().unwrap()].into_iter().enumerate() {
        let mut lazy = LazyRaster::open(src).unwrap();
        assert!(lazy.is_lazy(), "{src}");
        assert!(!lazy.can_stream_tile_archive(out_pmtiles.to_str().unwrap(), &RasterWriteOptions::default()), "{src}");
        let mut alias = lazy.shared();
        assert!(!alias.can_stream_tile_archive(out_pmtiles.to_str().unwrap(), &RasterWriteOptions::default()), "{src} shared");
        let out_tif = dir.path().join(format!("out-{idx}.tif"));
        alias.write(out_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        let written = terrio::open_raster(out_tif.to_str().unwrap()).unwrap();
        let orig = terrio::open_raster(src).unwrap();
        assert!(same_data(&written.raster.data, &orig.raster.data), "{src}");
    }
}

/// Truncating a classic netCDF file in place after opening it lazily returns an error on a
/// subsequent window read rather than faulting on a retained memory map.
#[test]
#[cfg(any(unix, windows))]
fn truncating_classic_netcdf_after_open_returns_error() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig { cols: 64, rows: 64, bands: 1, data_type: DataType::F32, ..Default::default() };
    let vals: Vec<f32> = (0..64 * 64).map(|i| i as f32).collect();
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::F32(vals)).unwrap(), false);
    let path = write(dir.path(), "classic_trunc.nc", &ds, &[("FORMAT", "NC")], None);
    let mut lazy = LazyRaster::open(&path).unwrap();
    assert!(lazy.is_lazy());
    // Truncate the backing file in place before reading a window past the truncated end.
    std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(64).unwrap();
    let res = lazy.read_window(terrio::Window { x: 0, y: 32, width: 32, height: 16 }, &Default::default());
    assert!(res.is_err(), "truncated classic netCDF window must return an I/O error");
}

/// A tall narrow window of a classic netCDF file batches row slices so `netcdf-reader`'s span plan
/// stays bounded instead of allocating one span record per row all at once, while returning exact
/// pixels (including repeated bands).
#[test]
#[cfg(any(unix, windows))]
fn tall_narrow_classic_netcdf_window_batches_row_spans() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    // 100,000 non-adjacent 1-byte rows: without batching, `netcdf-reader`'s span Vec alone
    // allocates >= 2.4 MiB (100,000 x 24+ B), exceeding the 1 MiB peak assertion below.
    let rows = 100_000usize;
    let cols = 2usize;
    let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
    let vals: Vec<u8> = (0..rows * cols).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(vals.clone())).unwrap(), false);
    let path = write(dir.path(), "tall.nc", &ds, &[("FORMAT", "NC")], None);
    let mut lazy = LazyRaster::open(&path).unwrap();
    assert!(lazy.is_lazy());
    let opts = terrio::WindowOptions { bands: vec![1, 1], ..Default::default() };
    let mut win_out = None;
    let peak = peak_allocation_during(|| {
        win_out = Some(lazy.read_window(terrio::Window { x: 1, y: 0, width: 1, height: rows }, &opts).unwrap());
    });
    let win = win_out.unwrap();
    let expected_band: Vec<u8> = (0..rows).map(|r| vals[r * cols + 1]).collect();
    let mut expected = expected_band.clone();
    expected.extend_from_slice(&expected_band);
    assert!(same_data(&win.raster.data, &RasterData::U8(expected)));
    assert!(peak < 1 << 20, "peak allocation {peak} bytes exceeded 1 MiB for 100,000-row narrow classic window");
}

/// Overlapping reads of a netCDF variable or HDF5 dataset are given clones that read the file the
/// raster opened; other window sources that can be cloned (an ERDAS Imagine file here) are left to
/// readers reopened by name, which read in parallel.
#[test]
fn only_netcdf_and_hdf5_sources_give_pinned_clones() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    for path in files(dir.path(), DataType::F32, 1) {
        let mut lazy = LazyRaster::open(&path).unwrap();
        let mut clone = lazy.try_clone_pinned().unwrap_or_else(|| panic!("{path}: no pinned clone"));
        let full = Window::new(0, 0, COLS, ROWS);
        let a = lazy.read_window(full, &WindowOptions::default()).unwrap();
        let b = clone.read_window(full, &WindowOptions::default()).unwrap();
        assert!(same_data(&a.raster.data, &b.raster.data), "{path}");
    }
    let img = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hfa_gdal_metadata.img");
    let mut lazy = LazyRaster::open(img.to_str().unwrap()).unwrap();
    assert!(lazy.try_clone_open().is_some(), "the ERDAS Imagine source can be cloned");
    assert!(lazy.try_clone_pinned().is_none(), "but its overlapping reads reopen it by name");
}
