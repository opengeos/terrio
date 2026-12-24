// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Arrow C Data Stream (`FFI_ArrowArrayStream`) and Arrow IPC bridge over `terrio::arrow`.

use arrow_array::cast::AsArray;
use arrow_array::ffi::FFI_ArrowSchema;
use arrow_array::ffi_stream::{ArrayStreamReader, FFI_ArrowArrayStream};
use arrow_array::{Array, ArrayReader, ArrayRef, BooleanArray, RecordBatch, RecordBatchOptions, make_array};
use savvy::{OwnedRawSexp, RawSexp, Sexp, savvy};
use std::sync::Arc;
use terrio::arrow::arrow_schema::{DataType, Field, Schema};
use terrio::arrow::{
    ArrowWriteOptions, CoordinateLayout, EXTENSION_NAME, GeometryEncoding, LayerDecoder, from_ipc, layer_arrow_schema,
    layer_to_arrow_batches, to_ipc_stream,
};
use terrio::formats::VectorDriver;
use terrio::{Feature, FieldValue, GeometryType};

use crate::adapter::{parse_srs_opt, to_err};
use crate::vect::TrVect;
use crate::{EXTPTRSXP_TAG, R_ExternalPtrAddr, Rf_inherits, TYPEOF};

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
fn check_stream_ptr(stream_xptr: Sexp) -> savvy::Result<*mut FFI_ArrowArrayStream> {
    let ptr = unsafe {
        if TYPEOF(stream_xptr.0) != EXTPTRSXP_TAG || Rf_inherits(stream_xptr.0, c"nanoarrow_array_stream".as_ptr()) == 0 {
            return Err(savvy::Error::new("expected a `nanoarrow_array_stream` external pointer"));
        }
        R_ExternalPtrAddr(stream_xptr.0)
    };
    if ptr.is_null() {
        return Err(savvy::Error::new("Arrow array stream pointer is NULL"));
    }
    if !(ptr as usize).is_multiple_of(std::mem::align_of::<FFI_ArrowArrayStream>()) {
        return Err(savvy::Error::new("Arrow array stream pointer is misaligned"));
    }
    Ok(ptr.cast::<FFI_ArrowArrayStream>())
}

fn check_schema_ptr(schema_xptr: Sexp) -> savvy::Result<*mut FFI_ArrowSchema> {
    let ptr = unsafe {
        if TYPEOF(schema_xptr.0) != EXTPTRSXP_TAG || Rf_inherits(schema_xptr.0, c"nanoarrow_schema".as_ptr()) == 0 {
            return Err(savvy::Error::new("expected a `nanoarrow_schema` external pointer"));
        }
        R_ExternalPtrAddr(schema_xptr.0)
    };
    if ptr.is_null() {
        return Err(savvy::Error::new("Arrow schema pointer is NULL"));
    }
    if !(ptr as usize).is_multiple_of(std::mem::align_of::<FFI_ArrowSchema>()) {
        return Err(savvy::Error::new("Arrow schema pointer is misaligned"));
    }
    Ok(ptr.cast::<FFI_ArrowSchema>())
}

#[savvy]
pub fn tr_vect_arrow_schema_impl(
    v: &TrVect,
    schema_xptr: Sexp,
    geometry_encoding: &str,
    coordinates: &str,
    geometry_column: &str,
    fid_column: &str,
) -> savvy::Result<()> {
    let ptr = check_schema_ptr(schema_xptr)?;
    // SAFETY: `check_schema_ptr` verified `ptr` is non-null, properly aligned, and points to a
    // `nanoarrow_schema`; refuse to overwrite an active unreleased schema.
    if unsafe { (*ptr).release().is_some() } {
        return Err(savvy::Error::new("target Arrow schema is still active; allocate a fresh schema or release it before exporting"));
    }
    let opts = build_arrow_write_options(geometry_encoding, coordinates, geometry_column, fid_column)?;
    let schema = layer_arrow_schema(v.active_layer()?, &opts).map_err(to_err)?;
    let ffi = FFI_ArrowSchema::try_from(schema.as_ref()).map_err(to_err)?;
    // SAFETY: `ptr` is non-null, aligned, and has `release == None`, so writing via `ptr::write`
    // initializes the slot without dropping uninitialized or active prior schema state.
    unsafe {
        std::ptr::write(ptr, ffi);
    }
    Ok(())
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
    // SAFETY: `check_stream_ptr` verified `ptr` is non-null, properly aligned, and points to a
    // `nanoarrow_array_stream`; refuse to overwrite an active unreleased stream.
    if unsafe { (*ptr).release().is_some() } {
        return Err(savvy::Error::new("target Arrow array stream is still active; allocate a fresh stream or release it before exporting"));
    }
    let opts = build_arrow_write_options(geometry_encoding, coordinates, geometry_column, fid_column)?;
    let layer = Arc::new(v.active_layer()?.clone());
    let reader = layer_to_arrow_batches(layer, &opts).map_err(to_err)?;
    let stream = FFI_ArrowArrayStream::new(Box::new(reader));
    // SAFETY: `ptr` is non-null, aligned, and has `release == None`, so writing via `ptr::write`
    // initializes the slot without dropping uninitialized or active prior stream state.
    unsafe {
        std::ptr::write(ptr, stream);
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

fn mask_child_with_root_nulls(col: &ArrayRef, struct_arr: &arrow_array::StructArray) -> Option<ArrayRef> {
    if matches!(col.data_type(), DataType::Null) {
        return Some(col.clone());
    }
    let len = struct_arr.len();
    let combined = BooleanArray::from_iter((0..len).map(|r| (!struct_arr.is_null(r) && !col.is_null(r)).then_some(true))).nulls().cloned();
    let data = col.to_data().into_builder().nulls(combined).build().ok()?;
    Some(make_array(data))
}

fn is_native_geoarrow_schema(schema: &Schema) -> bool {
    schema.fields().iter().any(|f| {
        f.metadata().get(EXTENSION_NAME).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "geoarrow.point"
                    | "geoarrow.linestring"
                    | "geoarrow.polygon"
                    | "geoarrow.multipoint"
                    | "geoarrow.multilinestring"
                    | "geoarrow.multipolygon"
            )
        })
    })
}

fn declared_geom_type(features: &[Feature]) -> Option<GeometryType> {
    let mut types: Vec<GeometryType> = features.iter().filter_map(|f| f.geometry.as_ref().map(|g| g.geom_type())).collect();
    types.sort_by_key(|t| t.wkb_type());
    types.dedup();
    use GeometryType as T;
    match types.as_slice() {
        [t] => Some(*t),
        [T::Point, T::MultiPoint] => Some(T::MultiPoint),
        [T::LineString, T::MultiLineString] => Some(T::MultiLineString),
        [T::Polygon, T::MultiPolygon] => Some(T::MultiPolygon),
        [T::LineString | T::CircularString | T::CompoundCurve, T::MultiCurve] => Some(T::MultiCurve),
        [T::Polygon | T::CurvePolygon, T::MultiSurface] => Some(T::MultiSurface),
        _ => None,
    }
}

#[savvy]
pub fn tr_vect_from_arrow_stream_impl(stream_xptr: Sexp, layer_name: &str, crs: &str) -> savvy::Result<TrVect> {
    let srs_opt = parse_srs_opt(crs)?;
    let ptr = check_stream_ptr(stream_xptr)?;
    // SAFETY: `ptr` points to an `FFI_ArrowArrayStream`; verify release and reader callbacks are
    // present before `ArrayStreamReader::from_raw` takes ownership and marks the source stream released.
    let raw_ref = unsafe { &*ptr };
    if raw_ref.release().is_none() || raw_ref.get_schema().is_none() || raw_ref.get_next().is_none() {
        return Err(savvy::Error::new("Arrow array stream has already been released or is invalid"));
    }
    let reader = unsafe { ArrayStreamReader::from_raw(ptr) }.map_err(to_err)?;
    let top_field = reader.field().clone();
    let DataType::Struct(fields) = top_field.data_type() else {
        return Err(savvy::Error::new("Arrow stream top-level type must be a Struct"));
    };
    let schema_fields: Vec<Arc<Field>> = if top_field.is_nullable() {
        fields.iter().map(|f| if f.is_nullable() { f.clone() } else { Arc::new(f.as_ref().clone().with_nullable(true)) }).collect()
    } else {
        fields.iter().cloned().collect()
    };
    let schema = Arc::new(Schema::new(schema_fields).with_metadata(top_field.metadata().clone()));
    let name = if layer_name.is_empty() { "layer" } else { layer_name };
    let mut decoder = LayerDecoder::new(&schema, name).map_err(to_err)?;
    let mut root_null_rows = Vec::new();
    let mut row_offset = 0usize;
    for item in reader {
        let arr = item.map_err(to_err)?;
        let len = arr.len();
        let struct_arr = arr.as_struct().clone();
        let has_root_nulls = struct_arr.null_count() > 0;
        let (_, mut columns, _) = struct_arr.clone().into_parts();
        if has_root_nulls {
            let mut needs_fallback = false;
            for col in &mut columns {
                match mask_child_with_root_nulls(col, &struct_arr) {
                    Some(masked) => *col = masked,
                    None => needs_fallback = true,
                }
            }
            if needs_fallback {
                for r in 0..len {
                    if struct_arr.is_null(r) {
                        root_null_rows.push(row_offset + r);
                    }
                }
            }
        }
        let batch = RecordBatch::try_new_with_options(schema.clone(), columns, &RecordBatchOptions::new().with_row_count(Some(len)))
            .map_err(to_err)?;
        decoder.push_batch(&batch).map_err(to_err)?;
        row_offset += len;
    }
    let mut layer = decoder.finish();
    if !root_null_rows.is_empty() {
        for idx in root_null_rows {
            if let Some(feat) = layer.features.get_mut(idx) {
                feat.geometry = None;
                feat.attributes.fill(FieldValue::Null);
            }
        }
        if !is_native_geoarrow_schema(&schema) {
            layer.geom_type = declared_geom_type(&layer.features);
        }
    }
    if let Some(srs) = srs_opt {
        srs.apply_to_layer(&mut layer);
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}

#[savvy]
pub fn tr_vect_from_arrow_ipc_impl(ipc_bytes: RawSexp, layer_name: &str, crs: &str) -> savvy::Result<TrVect> {
    let srs_opt = parse_srs_opt(crs)?;
    let name = if layer_name.is_empty() { "layer" } else { layer_name };
    let mut layer = from_ipc(ipc_bytes.as_slice(), name).map_err(to_err)?;
    if let Some(srs) = srs_opt {
        srs.apply_to_layer(&mut layer);
    }
    Ok(TrVect::from_layer(layer, VectorDriver::GeoJSON))
}
