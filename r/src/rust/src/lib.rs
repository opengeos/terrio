// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! R bindings for pure-Rust `terrio` via `savvy`.

mod adapter;
mod arrow_ffi;
mod c_api;
mod cube;
mod ops;
mod rast;
mod sparse;
mod vect;

use std::ffi::{c_int, c_void};

use savvy::{OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedStringSexp, Sexp, ffi::DllInfo, savvy, savvy_init};
use terrio::formats::{RasterDriver, VectorDriver};

pub use arrow_ffi::{
    tr_alloc_arrow_stream_impl, tr_base64_encode_impl, tr_etag_validator_impl, tr_geoparquet_meta_build_impl,
    tr_geoparquet_meta_parse_impl, tr_move_arrow_stream_impl, tr_vect_choose_geom_col_impl, tr_vect_export_arrow_stream_impl,
    tr_vect_import_arrow_stream_impl,
};
pub use cube::{TrCube, TrTiles};
pub use ops::{
    tr_contour_impl, tr_crop_bbox_impl, tr_crop_vect_impl, tr_dem_impl, tr_project_xy_impl, tr_rasterize_impl, tr_sample_impl,
    tr_warp_impl, tr_zonal_impl, tr_zonal_weighted_impl,
};
pub use rast::{TrRast, tr_detect_bytes_kind_impl, tr_parse_crs_impl, tr_validate_cog_bytes_impl, tr_validate_cog_path_impl};
pub use sparse::{TrSparse, TrSparseObjects};
pub use vect::{TrVect, tr_info_path_impl, tr_list_layers_impl};

#[savvy_init]
fn terrio_init_hook(_dll: *mut DllInfo) -> savvy::Result<()> {
    c_api::register_callables();

    #[cfg(not(target_family = "wasm"))]
    {
        let mut cap: Option<usize> = None;
        if let Ok(omp) = std::env::var("OMP_THREAD_LIMIT")
            && let Ok(n) = omp.trim().parse::<usize>()
            && n > 0
        {
            cap = Some(n);
        }
        if let Ok(chk) = std::env::var("_R_CHECK_LIMIT_CORES_") {
            let v = chk.trim().to_ascii_lowercase();
            if !matches!(v.as_str(), "" | "false" | "0") {
                cap = Some(cap.map_or(2, |c| c.min(2)));
            }
        }
        if let Some(target_cap) = cap
            && terrio::max_threads().is_none_or(|cur| cur > target_cap)
        {
            let _ = terrio::set_max_threads(target_cap);
        }
    }
    Ok(())
}

// Upstream `terrio` Rust engine version string.
#[savvy]
pub fn tr_version_impl() -> savvy::Result<Sexp> {
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, terrio::VERSION)?;
    Ok(out.into())
}

// Query or set the `terrio` internal worker thread limit (`n <= 0` queries without modifying).
#[savvy]
#[allow(unused_variables)]
pub fn tr_threads_impl(n: i32) -> savvy::Result<Sexp> {
    #[cfg(not(target_family = "wasm"))]
    let limit = {
        if n > 0 {
            terrio::set_max_threads(n as usize).map_err(adapter::to_err)?;
        }
        terrio::max_threads().unwrap_or(0) as i32
    };

    #[cfg(target_family = "wasm")]
    let limit = {
        if n > 0 {
            return Err(savvy::Error::new("Native worker thread configuration is unavailable on WebAssembly"));
        }
        1
    };

    let mut out = OwnedIntegerSexp::new(1)?;
    out.set_elt(0, limit)?;
    Ok(out.into())
}

const EXTPTRSXP_TAG: c_int = 22;

unsafe extern "C" {
    fn TYPEOF(x: savvy::ffi::SEXP) -> c_int;
    fn R_ExternalPtrAddr(s: savvy::ffi::SEXP) -> *mut c_void;
}

// Fast check whether an external pointer SEXP is NULL (e.g. after `readRDS()`).
#[savvy]
pub fn tr_is_null_xptr_impl(xptr: Sexp) -> savvy::Result<Sexp> {
    let is_null = unsafe { TYPEOF(xptr.0) != EXTPTRSXP_TAG || R_ExternalPtrAddr(xptr.0).is_null() };
    let mut out = OwnedLogicalSexp::new(1)?;
    out.set_elt(0, is_null)?;
    Ok(out.into())
}

// Return a table of raster and vector format drivers.
#[savvy]
pub fn tr_drivers_impl(available_only: bool) -> savvy::Result<Sexp> {
    let mut rows = Vec::new();
    for drv in RasterDriver::ALL {
        let info = drv.info();
        if available_only && !info.read && !info.write {
            continue;
        }
        rows.push((info.name, info.long_name, "raster", info.extensions.join(", "), info.read, info.write));
    }
    for drv in VectorDriver::ALL {
        let info = drv.info();
        if available_only && !info.read && !info.write {
            continue;
        }
        rows.push((info.name, info.long_name, "vector", info.extensions.join(", "), info.read, info.write));
    }

    let total = rows.len();
    let mut names = OwnedStringSexp::new(total)?;
    let mut long_names = OwnedStringSexp::new(total)?;
    let mut kinds = OwnedStringSexp::new(total)?;
    let mut exts = OwnedStringSexp::new(total)?;
    let mut can_read = OwnedLogicalSexp::new(total)?;
    let mut can_write = OwnedLogicalSexp::new(total)?;

    for (idx, (nm, lnm, kd, ex, rd, wr)) in rows.into_iter().enumerate() {
        names.set_elt(idx, nm)?;
        long_names.set_elt(idx, lnm)?;
        kinds.set_elt(idx, kd)?;
        exts.set_elt(idx, &ex)?;
        can_read.set_elt(idx, rd)?;
        can_write.set_elt(idx, wr)?;
    }

    let mut out = OwnedListSexp::new(6, true)?;
    out.set_name_and_value(0, "name", names)?;
    out.set_name_and_value(1, "long_name", long_names)?;
    out.set_name_and_value(2, "kind", kinds)?;
    out.set_name_and_value(3, "extensions", exts)?;
    out.set_name_and_value(4, "read", can_read)?;
    out.set_name_and_value(5, "write", can_write)?;
    Ok(out.into())
}

// Internal C-ABI round-trip self-test (`R_GetCCallable("terrio", "terrio_abi_v1")`).
#[savvy]
pub fn tr_abi_self_test_impl(tmp_tif: &str) -> savvy::Result<Sexp> {
    c_api::self_test_c_abi(tmp_tif).map_err(savvy::Error::new)?;
    let mut out = OwnedLogicalSexp::new(1)?;
    out.set_elt(0, true)?;
    Ok(out.into())
}
