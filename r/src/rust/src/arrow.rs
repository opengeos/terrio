// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Arrow C Data Stream (`FFI_ArrowArrayStream`) and Arrow IPC bridge over `terrio::arrow`.

use arrow_array::RecordBatchIterator;
use arrow_array::ffi_stream::{FFI_ArrowArrayStream, RecordBatchStreamReader};
use savvy::{OwnedRawSexp, RawSexp, Sexp, savvy};
use terrio::arrow::{ArrowWriteOptions, CoordinateLayout, GeometryEncoding, from_ipc, layer_from_arrow, layer_to_arrow, to_ipc_stream};
use terrio::formats::VectorDriver;

use terrio::crs::SpatialRef;

use crate::adapter::to_err;
use crate::vect::TrVect;
use crate::{EXTPTRSXP_TAG, R_ExternalPtrAddr, Rf_inherits, TYPEOF};

fn parse_literal_srs_opt(crs: &str) -> savvy::Result<Option<SpatialRef>> {
    let trimmed = crs.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    SpatialRef::parse_literal(trimmed).map(Some).map_err(to_err)
}

fn build_arrow_write_options(
    geometry_encoding: &str,
    coordinates: &str,
    geometry_column: &str,
    fid_column: &str,
) -> savvy::Result<ArrowWriteOptions> {
    Ok(ArrowWriteOptions {
        geometry_encoding: GeometryEncoding::parse(geometry_encoding).map_err(to_err)?,
        coordinates: CoordinateLayout::parse(coordinates).map_err(to_err)?,
        geometry_column: if geometry_column.is_empty() { "geometry".to_string() } else { geometry_column.to_string() },
        fid_column: if fid_column.is_empty() { None } else { Some(fid_column.to_string()) },
        ..Default::default()
    })
}

// Trust boundary: R entry points always allocate streams with `nanoarrow::nanoarrow_allocate_array_stream()`
// or verify incoming streams with `nanoarrow::nanoarrow_pointer_is_valid()` before calling `.Call`.
fn check_stream_ptr(stream_xptr: Sexp) -> savvy::Result<*mut std::ffi::c_void> {
    let ptr = unsafe {
        if TYPEOF(stream_xptr.0) != EXTPTRSXP_TAG || Rf_inherits(stream_xptr.0, c"nanoarrow_array_stream".as_ptr()) == 0 {
            return Err(savvy::Error::new("expected a `nanoarrow_array_stream` external pointer"));
        }
        R_ExternalPtrAddr(stream_xptr.0)
    };
    if ptr.is_null() {
        return Err(savvy::Error::new("Arrow array stream pointer is NULL"));
    }
    Ok(ptr)
}

#[savvy]
pub fn tr_vect_to_arrow_stream_impl(
    v: &TrVect,
    stream_xptr: Sexp,
    geometry_encoding: &str,
    coordinates: &str,
    geometry_column: &str,
    fid_column: &str,
) -> savvy::Result<()> {
    let ptr = check_stream_ptr(stream_xptr)?;
    let opts = build_arrow_write_options(geometry_encoding, coordinates, geometry_column, fid_column)?;
    let table = layer_to_arrow(v.active_layer()?, &opts).map_err(to_err)?;
    let reader = RecordBatchIterator::new(table.batches.into_iter().map(Ok), table.schema);
    let stream = FFI_ArrowArrayStream::new(Box::new(reader));
    // SAFETY: `stream_xptr` is a verified non-null `nanoarrow_array_stream` external pointer;
    // assigning through `*mut FFI_ArrowArrayStream` runs `Drop` on any prior stream before storing `stream`.
    unsafe {
        *ptr.cast::<FFI_ArrowArrayStream>() = stream;
    }
    Ok(())
}

#[savvy]
pub fn tr_vect_to_arrow_ipc_impl(
    v: &TrVect,
    geometry_encoding: &str,
    coordinates: &str,
    geometry_column: &str,
    fid_column: &str,
) -> savvy::Result<Sexp> {
    let opts = build_arrow_write_options(geometry_encoding, coordinates, geometry_column, fid_column)?;
    let bytes = to_ipc_stream(v.active_layer()?, &opts).map_err(to_err)?;
    let mut out = OwnedRawSexp::new(bytes.len())?;
    out.as_mut_slice().copy_from_slice(&bytes);
    Ok(out.into())
}

#[savvy]
pub fn tr_vect_from_arrow_stream_impl(stream_xptr: Sexp, layer_name: &str, crs: &str) -> savvy::Result<TrVect> {
    let srs_opt = parse_literal_srs_opt(crs)?;
    let ptr = check_stream_ptr(stream_xptr)?;
    // SAFETY: `ptr` points to a valid `FFI_ArrowArrayStream`; `from_raw` takes ownership and marks the source released.
    let reader = unsafe { RecordBatchStreamReader::from_raw(ptr.cast::<FFI_ArrowArrayStream>()) }.map_err(to_err)?;
    let schema = arrow_array::RecordBatchReader::schema(&reader);
    let batches = reader.collect::<Result<Vec<_>, _>>().map_err(to_err)?;
    let name = if layer_name.is_empty() { "layer" } else { layer_name };
    let mut layer = layer_from_arrow(&schema, &batches, name).map_err(to_err)?;
    if let Some(srs) = srs_opt {
        srs.apply_to_layer(&mut layer);
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}

#[savvy]
pub fn tr_vect_from_arrow_ipc_impl(ipc_bytes: RawSexp, layer_name: &str, crs: &str) -> savvy::Result<TrVect> {
    let srs_opt = parse_literal_srs_opt(crs)?;
    let name = if layer_name.is_empty() { "layer" } else { layer_name };
    let mut layer = from_ipc(ipc_bytes.as_slice(), name).map_err(to_err)?;
    if let Some(srs) = srs_opt {
        srs.apply_to_layer(&mut layer);
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}
