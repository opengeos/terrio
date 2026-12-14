// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Cross-package C-ABI callable vtable (`inst/include/terrio_abi.h`) registered via `R_RegisterCCallable`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::Mutex;

use terrio::{
    DataType, FloatReadOptions, LazyRaster, Raster, RasterConfig, RasterDataset, RasterWriteOptions, Window,
    crs::{SpatialRef, Transformer},
    formats::RasterDriver,
    raster::{CrsInfo, RasterData},
};

#[repr(C)]
pub struct TerrioAbiV1 {
    pub abi_version: u32,
    pub stack_open: unsafe extern "C" fn(*const *const c_char, usize, *mut *mut c_char) -> *mut c_void,
    pub stack_free: unsafe extern "C" fn(*mut c_void),
    pub stack_dims: unsafe extern "C" fn(*const c_void, *mut usize, *mut usize, *mut usize, *mut f64, *mut f64),
    pub stack_read_strip_f32: unsafe extern "C" fn(*mut c_void, usize, usize, *mut f32, *mut *mut c_char) -> c_int,
    pub stack_write_geotiff_f32:
        unsafe extern "C" fn(*const c_char, usize, usize, usize, *const f64, *const c_char, f32, *const f32, *mut *mut c_char) -> c_int,
    pub transform_xy: unsafe extern "C" fn(*const c_char, *const c_char, usize, *mut f64, *mut f64, *mut *mut c_char) -> c_int,
    pub string_free: unsafe extern "C" fn(*mut c_char),
}

// SAFETY: Every function pointer in `TerrioAbiV1` is pure FFI with internal synchronization.
unsafe impl Sync for TerrioAbiV1 {}

struct AbiStack {
    rows: usize,
    cols: usize,
    total_bands: usize,
    gt: [f64; 6],
    nodata: f64,
    sources: Mutex<Vec<LazyRaster>>,
}

unsafe fn write_err(err_out: *mut *mut c_char, msg: &str) {
    if !err_out.is_null() {
        let sanitized = msg.replace('\0', " ");
        if let Ok(cs) = CString::new(sanitized) {
            unsafe {
                *err_out = cs.into_raw();
            }
        }
    }
}

unsafe extern "C" fn abi_string_free(s: *mut c_char) {
    let _ = catch_unwind(|| {
        if !s.is_null() {
            unsafe {
                drop(CString::from_raw(s));
            }
        }
    });
}

unsafe extern "C" fn abi_stack_open(paths: *const *const c_char, n_paths: usize, err_out: *mut *mut c_char) -> *mut c_void {
    catch_unwind(AssertUnwindSafe(|| unsafe { abi_stack_open_inner(paths, n_paths, err_out) })).unwrap_or_else(|_| {
        unsafe {
            write_err(err_out, "Rust panic caught across FFI in stack_open");
        }
        ptr::null_mut()
    })
}

unsafe fn abi_stack_open_inner(paths: *const *const c_char, n_paths: usize, err_out: *mut *mut c_char) -> *mut c_void {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    if paths.is_null() || n_paths == 0 {
        unsafe {
            write_err(err_out, "stack_open requires at least one path");
        }
        return ptr::null_mut();
    }

    let mut sources = Vec::with_capacity(n_paths);
    let mut rows = 0usize;
    let mut cols = 0usize;
    let mut total_bands = 0usize;
    let mut gt = [0.0f64; 6];
    let mut nodata = f64::NAN;

    for i in 0..n_paths {
        let c_p = unsafe { *paths.add(i) };
        if c_p.is_null() {
            unsafe {
                write_err(err_out, "NULL path pointer passed to stack_open");
            }
            return ptr::null_mut();
        }
        let path_str = match unsafe { CStr::from_ptr(c_p) }.to_str() {
            Ok(s) => s,
            Err(_) => {
                unsafe {
                    write_err(err_out, "Invalid UTF-8 path in stack_open");
                }
                return ptr::null_mut();
            }
        };

        let lazy = match LazyRaster::open(path_str) {
            Ok(l) => l,
            Err(e) => {
                unsafe {
                    write_err(err_out, &format!("Failed to open '{path_str}': {e}"));
                }
                return ptr::null_mut();
            }
        };

        if i == 0 {
            rows = lazy.height();
            cols = lazy.width();
            gt = lazy.geo_transform();
            nodata = lazy.nodata().unwrap_or(f64::NAN);
        } else if lazy.height() != rows || lazy.width() != cols {
            unsafe {
                write_err(
                    err_out,
                    &format!("Dimension mismatch in '{path_str}': expected ({rows}x{cols}), got ({}x{})", lazy.height(), lazy.width()),
                );
            }
            return ptr::null_mut();
        }
        total_bands += lazy.band_count();
        sources.push(lazy);
    }

    let stack = Box::new(AbiStack { rows, cols, total_bands, gt, nodata, sources: Mutex::new(sources) });
    Box::into_raw(stack).cast::<c_void>()
}

unsafe extern "C" fn abi_stack_free(handle: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            unsafe {
                drop(Box::from_raw(handle.cast::<AbiStack>()));
            }
        }
    }));
}

unsafe extern "C" fn abi_stack_dims(
    handle: *const c_void,
    rows: *mut usize,
    cols: *mut usize,
    bands: *mut usize,
    gt_out: *mut f64,
    nodata: *mut f64,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return;
        }
        let st = unsafe { &*handle.cast::<AbiStack>() };
        unsafe {
            if !rows.is_null() {
                *rows = st.rows;
            }
            if !cols.is_null() {
                *cols = st.cols;
            }
            if !bands.is_null() {
                *bands = st.total_bands;
            }
            if !gt_out.is_null() {
                ptr::copy_nonoverlapping(st.gt.as_ptr(), gt_out, 6);
            }
            if !nodata.is_null() {
                *nodata = st.nodata;
            }
        }
    }));
}

unsafe extern "C" fn abi_stack_read_strip_f32(
    handle: *mut c_void,
    row_off: usize,
    nrows: usize,
    out_buf: *mut f32,
    err_out: *mut *mut c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| unsafe { abi_stack_read_strip_f32_inner(handle, row_off, nrows, out_buf, err_out) })).unwrap_or_else(
        |_| {
            unsafe {
                write_err(err_out, "Rust panic caught across FFI in stack_read_strip_f32");
            }
            1
        },
    )
}

unsafe fn abi_stack_read_strip_f32_inner(
    handle: *mut c_void,
    row_off: usize,
    nrows: usize,
    out_buf: *mut f32,
    err_out: *mut *mut c_char,
) -> c_int {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    if handle.is_null() || out_buf.is_null() {
        unsafe {
            write_err(err_out, "NULL handle or output buffer in stack_read_strip_f32");
        }
        return 1;
    }
    let st = unsafe { &*handle.cast::<AbiStack>() };
    if nrows == 0 {
        return 0;
    }
    if row_off.saturating_add(nrows) > st.rows {
        unsafe {
            write_err(err_out, "Strip window exceeds raster height");
        }
        return 1;
    }

    let mut guard = match st.sources.lock() {
        Ok(g) => g,
        Err(_) => {
            unsafe {
                write_err(err_out, "Poisoned mutex in AbiStack");
            }
            return 1;
        }
    };

    let win = Window::new(0, row_off, st.cols, nrows);
    let opts = FloatReadOptions { bands: Vec::new(), overview: None, unscale: true };

    let mut out_offset = 0usize;
    for lazy in guard.iter_mut() {
        match lazy.read_window_f32(win, &opts) {
            Ok(vals) => {
                unsafe {
                    ptr::copy_nonoverlapping(vals.as_ptr(), out_buf.add(out_offset), vals.len());
                }
                out_offset += vals.len();
            }
            Err(e) => {
                unsafe {
                    write_err(err_out, &format!("read_window_f32 failed: {e}"));
                }
                return 1;
            }
        }
    }
    0
}

unsafe extern "C" fn abi_stack_write_geotiff_f32(
    path: *const c_char,
    rows: usize,
    cols: usize,
    bands: usize,
    gt: *const f64,
    wkt: *const c_char,
    nodata: f32,
    data: *const f32,
    err_out: *mut *mut c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| unsafe { abi_stack_write_geotiff_f32_inner(path, rows, cols, bands, gt, wkt, nodata, data, err_out) }))
        .unwrap_or_else(|_| {
            unsafe {
                write_err(err_out, "Rust panic caught across FFI in stack_write_geotiff_f32");
            }
            1
        })
}

#[allow(clippy::too_many_arguments)]
unsafe fn abi_stack_write_geotiff_f32_inner(
    path: *const c_char,
    rows: usize,
    cols: usize,
    bands: usize,
    gt: *const f64,
    wkt: *const c_char,
    nodata: f32,
    data: *const f32,
    err_out: *mut *mut c_char,
) -> c_int {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    if path.is_null() || gt.is_null() || data.is_null() || rows == 0 || cols == 0 || bands == 0 {
        unsafe {
            write_err(err_out, "Invalid arguments to stack_write_geotiff_f32");
        }
        return 1;
    }
    let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            unsafe {
                write_err(err_out, "Invalid UTF-8 path");
            }
            return 1;
        }
    };
    let mut gt_arr = [0.0f64; 6];
    unsafe {
        ptr::copy_nonoverlapping(gt, gt_arr.as_mut_ptr(), 6);
    }
    let crs_info = if !wkt.is_null() {
        match unsafe { CStr::from_ptr(wkt) }.to_str() {
            Ok(s) if !s.trim().is_empty() => match SpatialRef::parse(s) {
                Ok(srs) => srs.to_crs_info(),
                Err(_) => CrsInfo::from_wkt(s),
            },
            _ => CrsInfo::new(),
        }
    } else {
        CrsInfo::new()
    };

    let n_elem = rows.saturating_mul(cols).saturating_mul(bands);
    let slice = unsafe { std::slice::from_raw_parts(data, n_elem) };
    let has_nodata = !nodata.is_nan();
    let nd_f64 = if has_nodata { f64::from(nodata) } else { f64::NAN };
    let mut vec_f32 = Vec::with_capacity(n_elem);
    for &v in slice {
        if v.is_nan() && has_nodata {
            vec_f32.push(nodata);
        } else {
            vec_f32.push(v);
        }
    }

    let ext = crate::adapter::gt_to_extent(&gt_arr, cols, rows);
    let res = crate::adapter::gt_to_res(&gt_arr);
    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        x_min: ext[0],
        y_min: ext[2],
        cell_size: res[0],
        cell_size_y: Some(res[1]),
        nodata: nd_f64,
        data_type: DataType::F32,
        crs: crs_info,
        metadata: Vec::new(),
    };
    let raster = match Raster::from_data_native(cfg, RasterData::F32(vec_f32)) {
        Ok(r) => r,
        Err(e) => {
            unsafe {
                write_err(err_out, &format!("Raster construction failed: {e}"));
            }
            return 1;
        }
    };
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::GTiff, has_nodata);
    ds.set_geo_transform(gt_arr);
    ds.band_nodata = vec![if has_nodata { Some(nd_f64) } else { None }; bands];

    let opts = RasterWriteOptions { driver: Some(RasterDriver::GTiff), compression: Some("DEFLATE".to_string()), ..Default::default() };
    if let Err(e) = terrio::write_raster_dataset(&ds, path_str, &opts) {
        unsafe {
            write_err(err_out, &format!("write_raster_dataset failed: {e}"));
        }
        return 1;
    }
    0
}

unsafe extern "C" fn abi_transform_xy(
    src_crs: *const c_char,
    dst_crs: *const c_char,
    n: usize,
    x: *mut f64,
    y: *mut f64,
    err_out: *mut *mut c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| unsafe { abi_transform_xy_inner(src_crs, dst_crs, n, x, y, err_out) })).unwrap_or_else(|_| {
        unsafe {
            write_err(err_out, "Rust panic caught across FFI in transform_xy");
        }
        1
    })
}

unsafe fn abi_transform_xy_inner(
    src_crs: *const c_char,
    dst_crs: *const c_char,
    n: usize,
    x: *mut f64,
    y: *mut f64,
    err_out: *mut *mut c_char,
) -> c_int {
    if !err_out.is_null() {
        unsafe {
            *err_out = ptr::null_mut();
        }
    }
    if src_crs.is_null() || dst_crs.is_null() || (n > 0 && (x.is_null() || y.is_null())) {
        unsafe {
            write_err(err_out, "NULL pointer in transform_xy");
        }
        return 1;
    }
    let src_str = match unsafe { CStr::from_ptr(src_crs) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            unsafe {
                write_err(err_out, "Invalid UTF-8 src_crs");
            }
            return 1;
        }
    };
    let dst_str = match unsafe { CStr::from_ptr(dst_crs) }.to_str() {
        Ok(s) => s,
        Err(_) => {
            unsafe {
                write_err(err_out, "Invalid UTF-8 dst_crs");
            }
            return 1;
        }
    };
    let src_srs = match SpatialRef::parse(src_str) {
        Ok(s) => s,
        Err(e) => {
            unsafe {
                write_err(err_out, &format!("Invalid src_crs: {e}"));
            }
            return 1;
        }
    };
    let dst_srs = match SpatialRef::parse(dst_str) {
        Ok(s) => s,
        Err(e) => {
            unsafe {
                write_err(err_out, &format!("Invalid dst_crs: {e}"));
            }
            return 1;
        }
    };
    let tx = match Transformer::new(&src_srs, &dst_srs) {
        Ok(t) => t,
        Err(e) => {
            unsafe {
                write_err(err_out, &format!("Transformer creation failed: {e}"));
            }
            return 1;
        }
    };
    if n == 0 {
        return 0;
    }
    let xs = unsafe { std::slice::from_raw_parts_mut(x, n) };
    let ys = unsafe { std::slice::from_raw_parts_mut(y, n) };
    let mut pairs: Vec<(f64, f64)> = xs.iter().copied().zip(ys.iter().copied()).collect();
    if let Err(e) = tx.transform_slice_or_nan(&mut pairs) {
        unsafe {
            write_err(err_out, &format!("transform_slice_or_nan failed: {e}"));
        }
        return 1;
    }
    for (i, (nx, ny)) in pairs.into_iter().enumerate() {
        xs[i] = nx;
        ys[i] = ny;
    }
    0
}

static TERRIO_ABI_V1: TerrioAbiV1 = TerrioAbiV1 {
    abi_version: 1,
    stack_open: abi_stack_open,
    stack_free: abi_stack_free,
    stack_dims: abi_stack_dims,
    stack_read_strip_f32: abi_stack_read_strip_f32,
    stack_write_geotiff_f32: abi_stack_write_geotiff_f32,
    transform_xy: abi_transform_xy,
    string_free: abi_string_free,
};

pub unsafe extern "C" fn get_terrio_abi_v1() -> *const TerrioAbiV1 {
    &TERRIO_ABI_V1
}

unsafe extern "C" {
    fn R_RegisterCCallable(package: *const c_char, name: *const c_char, f: Option<unsafe extern "C" fn()>);
    fn R_GetCCallable(package: *const c_char, name: *const c_char) -> Option<unsafe extern "C" fn()>;
}

pub fn register_callables() {
    let fn_ptr: unsafe extern "C" fn() =
        unsafe { std::mem::transmute::<unsafe extern "C" fn() -> *const TerrioAbiV1, unsafe extern "C" fn()>(get_terrio_abi_v1) };
    unsafe {
        R_RegisterCCallable(c"terrio".as_ptr(), c"terrio_abi_v1".as_ptr(), Some(fn_ptr));
        R_RegisterCCallable(c"terrio".as_ptr(), c"rterrio_abi_v1".as_ptr(), Some(fn_ptr));
    }
}

// Non-square multi-band round-trip test verifying dimensions, geotransform, nodata, and all pixels.
pub fn self_test_c_abi(tmp_tif: &str) -> Result<(), String> {
    let raw_fn = unsafe { R_GetCCallable(c"terrio".as_ptr(), c"terrio_abi_v1".as_ptr()) }
        .ok_or_else(|| "R_GetCCallable('terrio', 'terrio_abi_v1') returned NULL".to_string())?;
    let getter: unsafe extern "C" fn() -> *const TerrioAbiV1 = unsafe { std::mem::transmute(raw_fn) };
    let abi_ptr = unsafe { getter() };
    if abi_ptr.is_null() {
        return Err("terrio_abi_v1 getter returned NULL".to_string());
    }
    let abi = unsafe { &*abi_ptr };
    if abi.abi_version != 1 {
        return Err(format!("Unexpected abi_version {}", abi.abi_version));
    }

    let c_path = CString::new(tmp_tif).map_err(|e| e.to_string())?;
    let gt = [-100.0, 0.5, 0.0, 40.0, 0.0, -0.25];
    // Non-square 2 rows x 3 cols x 2 bands = 12 values
    let data: [f32; 12] = [
        1.0, 2.0, 3.0, 4.0, -9999.0, 6.0, // band 1
        10.0, 20.0, 30.0, 40.0, 50.0, -9999.0, // band 2
    ];
    let mut err: *mut c_char = ptr::null_mut();

    let rc = unsafe {
        (abi.stack_write_geotiff_f32)(c_path.as_ptr(), 2, 3, 2, gt.as_ptr(), c"EPSG:4326".as_ptr(), -9999.0, data.as_ptr(), &raw mut err)
    };
    if rc != 0 {
        let msg = if !err.is_null() {
            let s = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
            unsafe { (abi.string_free)(err) };
            s
        } else {
            "unknown write error".to_string()
        };
        return Err(msg);
    }

    let path_ptrs = [c_path.as_ptr()];
    let handle = unsafe { (abi.stack_open)(path_ptrs.as_ptr(), 1, &raw mut err) };
    if handle.is_null() {
        let msg = if !err.is_null() {
            let s = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
            unsafe { (abi.string_free)(err) };
            s
        } else {
            "unknown open error".to_string()
        };
        return Err(msg);
    }

    let (mut rows, mut cols, mut bands) = (0usize, 0usize, 0usize);
    let mut gt_read = [0.0f64; 6];
    let mut nd_read = 0.0f64;
    unsafe {
        (abi.stack_dims)(handle, &raw mut rows, &raw mut cols, &raw mut bands, gt_read.as_mut_ptr(), &raw mut nd_read);
    }
    if (rows, cols, bands) != (2, 3, 2) {
        unsafe { (abi.stack_free)(handle) };
        return Err(format!("Unexpected dims ({rows}, {cols}, {bands})"));
    }
    for k in 0..6 {
        if !gt_read[k].is_finite() || (gt_read[k] - gt[k]).abs() > 1e-12 {
            unsafe { (abi.stack_free)(handle) };
            return Err(format!("Unexpected geotransform: {gt_read:?} vs {gt:?}"));
        }
    }
    if !nd_read.is_finite() || (nd_read - (-9999.0)).abs() > 1e-6 {
        unsafe { (abi.stack_free)(handle) };
        return Err(format!("Unexpected nodata: {nd_read}"));
    }

    let mut strip = [0.0f32; 12];
    let rc_read = unsafe { (abi.stack_read_strip_f32)(handle, 0, 2, strip.as_mut_ptr(), &raw mut err) };
    unsafe { (abi.stack_free)(handle) };
    if rc_read != 0 {
        if !err.is_null() {
            unsafe { (abi.string_free)(err) };
        }
        return Err("stack_read_strip_f32 failed".to_string());
    }
    for (idx, (&actual, &expected)) in strip.iter().zip(&data).enumerate() {
        let ok = if (expected - (-9999.0)).abs() < 1e-6 { actual.is_nan() } else { (actual - expected).abs() <= 1e-6 };
        if !ok {
            return Err(format!("Pixel mismatch at index {idx}: actual={actual}, expected={expected}"));
        }
    }

    let mut xs = [-99.0f64];
    let mut ys = [19.4f64];
    let rc_tx =
        unsafe { (abi.transform_xy)(c"EPSG:4326".as_ptr(), c"EPSG:3857".as_ptr(), 1, xs.as_mut_ptr(), ys.as_mut_ptr(), &raw mut err) };
    if rc_tx != 0 || !xs[0].is_finite() || xs[0].abs() < 1e6 {
        if !err.is_null() {
            unsafe { (abi.string_free)(err) };
        }
        return Err("transform_xy failed".to_string());
    }
    Ok(())
}
