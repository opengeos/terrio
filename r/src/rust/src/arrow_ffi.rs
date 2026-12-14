// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Zero-crate bidirectional Apache Arrow C Data / Stream Interface
//! (`ArrowSchema`, `ArrowArray`, `ArrowArrayStream`), GeoParquet v1.1 metadata
//! builder/parser, and RFC 4648 Base64 encoder.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::Arc;

use savvy::{OwnedListSexp, OwnedStringSexp, RawSexp, RealSexp, Sexp, StringSexp, savvy};
use serde_json::{Value, json};
use terrio::{Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, crs::SpatialRef, formats::VectorDriver, vector::Coord};

use crate::adapter::to_err;
use crate::vect::{TrVect, field_value_to_text};

const ARROW_FLAG_NULLABLE: i64 = 2;
const EXTPTRSXP_TAG: c_int = 22;
const MAX_VAR_BYTES_PER_COL: usize = 256 * 1024 * 1024; // 256 MiB per variable-width column

#[repr(C)]
pub struct ArrowSchema {
    pub format: *const c_char,
    pub name: *const c_char,
    pub metadata: *const c_char,
    pub flags: i64,
    pub n_children: i64,
    pub children: *mut *mut ArrowSchema,
    pub dictionary: *mut ArrowSchema,
    pub release: Option<unsafe extern "C" fn(*mut ArrowSchema)>,
    pub private_data: *mut c_void,
}

impl Default for ArrowSchema {
    fn default() -> Self {
        Self {
            format: ptr::null(),
            name: ptr::null(),
            metadata: ptr::null(),
            flags: 0,
            n_children: 0,
            children: ptr::null_mut(),
            dictionary: ptr::null_mut(),
            release: None,
            private_data: ptr::null_mut(),
        }
    }
}

#[repr(C)]
pub struct ArrowArray {
    pub length: i64,
    pub null_count: i64,
    pub offset: i64,
    pub n_buffers: i64,
    pub n_children: i64,
    pub buffers: *mut *const c_void,
    pub children: *mut *mut ArrowArray,
    pub dictionary: *mut ArrowArray,
    pub release: Option<unsafe extern "C" fn(*mut ArrowArray)>,
    pub private_data: *mut c_void,
}

impl Default for ArrowArray {
    fn default() -> Self {
        Self {
            length: 0,
            null_count: 0,
            offset: 0,
            n_buffers: 0,
            n_children: 0,
            buffers: ptr::null_mut(),
            children: ptr::null_mut(),
            dictionary: ptr::null_mut(),
            release: None,
            private_data: ptr::null_mut(),
        }
    }
}

#[repr(C)]
pub struct ArrowArrayStream {
    pub get_schema: Option<unsafe extern "C" fn(*mut ArrowArrayStream, *mut ArrowSchema) -> c_int>,
    pub get_next: Option<unsafe extern "C" fn(*mut ArrowArrayStream, *mut ArrowArray) -> c_int>,
    pub get_last_error: Option<unsafe extern "C" fn(*mut ArrowArrayStream) -> *const c_char>,
    pub release: Option<unsafe extern "C" fn(*mut ArrowArrayStream)>,
    pub private_data: *mut c_void,
}

impl Default for ArrowArrayStream {
    fn default() -> Self {
        Self { get_schema: None, get_next: None, get_last_error: None, release: None, private_data: ptr::null_mut() }
    }
}

// ── R External Pointer Lifecycle (`terrio_arrow_stream`) ─────────────────────

unsafe extern "C" {
    static R_NilValue: savvy::ffi::SEXP;
    static R_ClassSymbol: savvy::ffi::SEXP;
    fn TYPEOF(x: savvy::ffi::SEXP) -> c_int;
    fn R_MakeExternalPtr(p: *mut c_void, tag: savvy::ffi::SEXP, prot: savvy::ffi::SEXP) -> savvy::ffi::SEXP;
    fn R_ExternalPtrAddr(s: savvy::ffi::SEXP) -> *mut c_void;
    fn R_ClearExternalPtr(s: savvy::ffi::SEXP);
    fn R_RegisterCFinalizerEx(s: savvy::ffi::SEXP, fun: Option<unsafe extern "C" fn(savvy::ffi::SEXP)>, onexit: c_int);
    fn Rf_protect(s: savvy::ffi::SEXP) -> savvy::ffi::SEXP;
    fn Rf_unprotect(n: c_int);
    fn Rf_mkString(s: *const c_char) -> savvy::ffi::SEXP;
    fn Rf_setAttrib(vec: savvy::ffi::SEXP, name: savvy::ffi::SEXP, val: savvy::ffi::SEXP) -> savvy::ffi::SEXP;
}

unsafe extern "C" fn arrow_stream_xptr_finalizer(xptr: savvy::ffi::SEXP) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if TYPEOF(xptr) != EXTPTRSXP_TAG {
            return;
        }
        let raw = R_ExternalPtrAddr(xptr);
        if raw.is_null() {
            return;
        }
        // Clear pointer immediately so a second GC/exit pass is a guaranteed no-op.
        R_ClearExternalPtr(xptr);
        let stream_ptr = raw.cast::<ArrowArrayStream>();
        if let Some(rel) = (*stream_ptr).release {
            rel(stream_ptr);
        }
        drop(Box::from_raw(stream_ptr));
    }));
}

fn extract_stream_mut_ptr(sexp: Sexp, label: &str) -> savvy::Result<*mut ArrowArrayStream> {
    unsafe {
        if TYPEOF(sexp.0) != EXTPTRSXP_TAG {
            return Err(savvy::Error::new(format!("{label} must be an external pointer (`EXTPTRSXP`)")));
        }
        let raw = R_ExternalPtrAddr(sexp.0);
        if raw.is_null() {
            return Err(savvy::Error::new(format!("{label} ArrowArrayStream external pointer is NULL")));
        }
        Ok(raw.cast::<ArrowArrayStream>())
    }
}

// Allocate a `terrio`-owned `ArrowArrayStream` external pointer with idempotent C finalizer.
#[savvy]
pub fn tr_alloc_arrow_stream_impl() -> savvy::Result<Sexp> {
    let boxed = Box::new(ArrowArrayStream::default());
    let raw = Box::into_raw(boxed).cast::<c_void>();
    unsafe {
        let xptr = Rf_protect(R_MakeExternalPtr(raw, R_NilValue, R_NilValue));
        let cls = Rf_protect(Rf_mkString(c"terrio_arrow_stream".as_ptr()));
        Rf_setAttrib(xptr, R_ClassSymbol, cls);
        R_RegisterCFinalizerEx(xptr, Some(arrow_stream_xptr_finalizer), 1);
        Rf_unprotect(2);
        Ok(Sexp(xptr))
    }
}

// Move an `ArrowArrayStream` struct from `src_xptr` into `dst_xptr` (e.g. `nanoarrow_array_stream`).
#[savvy]
pub fn tr_move_arrow_stream_impl(src_xptr: Sexp, dst_xptr: Sexp) -> savvy::Result<()> {
    let src = extract_stream_mut_ptr(src_xptr, "Source")?;
    let dst = extract_stream_mut_ptr(dst_xptr, "Destination")?;
    if ptr::eq(src, dst) {
        return Err(savvy::Error::new("Cannot move ArrowArrayStream onto identical pointer address"));
    }
    unsafe {
        if (*src).release.is_none() {
            return Err(savvy::Error::new("Source ArrowArrayStream has already been moved or released"));
        }
        if let Some(rel) = (*dst).release {
            rel(dst);
        }
        ptr::copy_nonoverlapping(src, dst, 1);
        *src = ArrowArrayStream::default();
    }
    Ok(())
}

// ── RAII Guards for Safe Consumption ─────────────────────────────────────────

struct SchemaGuard(ArrowSchema);
impl Drop for SchemaGuard {
    fn drop(&mut self) {
        if let Some(rel) = self.0.release {
            unsafe {
                rel(&raw mut self.0);
            }
            self.0.release = None;
        }
    }
}

struct ArrayGuard(ArrowArray);
impl Drop for ArrayGuard {
    fn drop(&mut self) {
        if let Some(rel) = self.0.release {
            unsafe {
                rel(&raw mut self.0);
            }
            self.0.release = None;
        }
    }
}

struct StreamGuard(ArrowArrayStream);
impl Drop for StreamGuard {
    fn drop(&mut self) {
        if let Some(rel) = self.0.release {
            unsafe {
                rel(&raw mut self.0);
            }
            self.0.release = None;
        }
    }
}

// ── Chunked Thread-Safe Producer (`Arc<Layer>` -> `ArrowArrayStream`) ────────

struct SchemaPrivate {
    _format: CString,
    _name: CString,
    _metadata: Option<Vec<u8>>,
    children: Vec<*mut ArrowSchema>,
}

#[allow(dead_code)]
enum ArrayBacking {
    Struct,
    I32(Vec<i32>),
    I64(Vec<i64>),
    F64(Vec<f64>),
    Bits(Vec<u8>),
    VarBinary { offsets: Vec<i32>, data: Vec<u8> },
}

struct ArrayPrivate {
    _validity: Option<Vec<u8>>,
    _backing: ArrayBacking,
    buffers: Vec<*const c_void>,
    children: Vec<*mut ArrowArray>,
}

struct ProducerState {
    layer: Arc<Layer>,
    col_fits_i32: Vec<bool>,
    cursor: usize,
    batch_rows: usize,
    include_bbox: bool,
    bbox_col_name: String,
    last_error: Option<CString>,
}

fn encode_arrow_metadata(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&(pairs.len() as i32).to_le_bytes());
    for (k, v) in pairs {
        buf.extend_from_slice(&(k.len() as i32).to_le_bytes());
        buf.extend_from_slice(k.as_bytes());
        buf.extend_from_slice(&(v.len() as i32).to_le_bytes());
        buf.extend_from_slice(v.as_bytes());
    }
    buf
}

fn decode_arrow_metadata(meta_ptr: *const c_char) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if meta_ptr.is_null() {
        return map;
    }
    unsafe {
        let base = meta_ptr.cast::<u8>();
        let mut pos = 0usize;
        let n_pairs = ptr::read_unaligned(base.add(pos).cast::<i32>());
        pos += 4;
        if n_pairs <= 0 || n_pairs > 1024 {
            return map;
        }
        for _ in 0..n_pairs {
            let k_len = ptr::read_unaligned(base.add(pos).cast::<i32>());
            pos += 4;
            if !(0..=1_048_576).contains(&k_len) {
                break;
            }
            let k_slice = std::slice::from_raw_parts(base.add(pos), k_len as usize);
            pos += k_len as usize;

            let v_len = ptr::read_unaligned(base.add(pos).cast::<i32>());
            pos += 4;
            if !(0..=16_777_216).contains(&v_len) {
                break;
            }
            let v_slice = std::slice::from_raw_parts(base.add(pos), v_len as usize);
            pos += v_len as usize;

            if let (Ok(k), Ok(v)) = (std::str::from_utf8(k_slice), std::str::from_utf8(v_slice)) {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    map
}

unsafe extern "C" fn release_schema(schema: *mut ArrowSchema) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if schema.is_null() {
            return;
        }
        let s = unsafe { &mut *schema };
        if s.release.is_none() {
            return;
        }
        if !s.private_data.is_null() {
            let mut priv_box = unsafe { Box::from_raw(s.private_data.cast::<SchemaPrivate>()) };
            for child_ptr in priv_box.children.drain(..) {
                if !child_ptr.is_null() {
                    unsafe {
                        if let Some(rel) = (*child_ptr).release {
                            rel(child_ptr);
                        }
                        drop(Box::from_raw(child_ptr));
                    }
                }
            }
        }
        s.release = None;
        s.private_data = ptr::null_mut();
    }));
}

unsafe extern "C" fn release_array(array: *mut ArrowArray) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if array.is_null() {
            return;
        }
        let a = unsafe { &mut *array };
        if a.release.is_none() {
            return;
        }
        if !a.private_data.is_null() {
            let mut priv_box = unsafe { Box::from_raw(a.private_data.cast::<ArrayPrivate>()) };
            for child_ptr in priv_box.children.drain(..) {
                if !child_ptr.is_null() {
                    unsafe {
                        if let Some(rel) = (*child_ptr).release {
                            rel(child_ptr);
                        }
                        drop(Box::from_raw(child_ptr));
                    }
                }
            }
        }
        a.release = None;
        a.private_data = ptr::null_mut();
    }));
}

fn make_schema_node(format: &str, name: &str, flags: i64, metadata: Option<Vec<u8>>, children: Vec<*mut ArrowSchema>) -> ArrowSchema {
    let c_fmt = CString::new(format).unwrap_or_default();
    let c_name = CString::new(name.replace('\0', "")).unwrap_or_default();
    let fmt_ptr = c_fmt.as_ptr();
    let name_ptr = c_name.as_ptr();
    let meta_ptr = metadata.as_ref().map_or(ptr::null(), |m| m.as_ptr().cast::<c_char>());
    let n_children = children.len() as i64;
    let mut priv_box = Box::new(SchemaPrivate { _format: c_fmt, _name: c_name, _metadata: metadata, children });
    let children_ptr = if n_children == 0 { ptr::null_mut() } else { priv_box.children.as_mut_ptr() };
    ArrowSchema {
        format: fmt_ptr,
        name: name_ptr,
        metadata: meta_ptr,
        flags,
        n_children,
        children: children_ptr,
        dictionary: ptr::null_mut(),
        release: Some(release_schema),
        private_data: Box::into_raw(priv_box).cast::<c_void>(),
    }
}

fn compute_col_fits_i32(layer: &Layer) -> Vec<bool> {
    (0..layer.schema.len())
        .map(|col_idx| {
            layer.features.iter().all(|f| match f.get_by_index(col_idx) {
                Some(FieldValue::Integer(v)) => *v > i64::from(i32::MIN) && *v <= i64::from(i32::MAX),
                _ => true,
            })
        })
        .collect()
}

pub(crate) fn choose_geom_col_name(layer: &Layer) -> String {
    let used: BTreeSet<&str> = layer.schema.fields().iter().map(|f| f.name.as_str()).collect();
    if !used.contains("geometry") {
        return "geometry".to_string();
    }
    if !used.contains("wkb_geometry") {
        return "wkb_geometry".to_string();
    }
    let mut k = 1usize;
    loop {
        let cand = format!("wkb_geometry_{k}");
        if !used.contains(cand.as_str()) {
            return cand;
        }
        k += 1;
    }
}

fn build_producer_schema(st: &ProducerState) -> ArrowSchema {
    let layer = &st.layer;
    let extra = 1 + usize::from(st.include_bbox);
    let mut children: Vec<*mut ArrowSchema> = Vec::with_capacity(layer.schema.len() + extra);

    for (col_idx, fdef) in layer.schema.fields().iter().enumerate() {
        let fmt = match fdef.field_type {
            FieldType::Integer => {
                if st.col_fits_i32[col_idx] {
                    "i"
                } else {
                    "l"
                }
            }
            FieldType::Float => "g",
            FieldType::Boolean => "b",
            FieldType::Blob => "z",
            FieldType::Text | FieldType::Date | FieldType::DateTime | FieldType::Json => "u",
        };
        let meta = if matches!(fdef.field_type, FieldType::Json) {
            Some(encode_arrow_metadata(&[("ARROW:extension:name", "arrow.json")]))
        } else {
            None
        };
        children.push(Box::into_raw(Box::new(make_schema_node(fmt, &fdef.name, ARROW_FLAG_NULLABLE, meta, Vec::new()))));
    }

    let srs = SpatialRef::from_layer(layer);
    let ext_meta_json = if !srs.is_unknown() {
        srs.to_projjson().map_or_else(|_| "{}".to_string(), |pj| format!("{{\"crs\":{pj}}}"))
    } else {
        "{}".to_string()
    };
    let geo_meta = encode_arrow_metadata(&[("ARROW:extension:name", "geoarrow.wkb"), ("ARROW:extension:metadata", &ext_meta_json)]);
    let geom_col_nm = choose_geom_col_name(layer);
    children.push(Box::into_raw(Box::new(make_schema_node("z", &geom_col_nm, ARROW_FLAG_NULLABLE, Some(geo_meta), Vec::new()))));

    if st.include_bbox {
        let bbox_children = ["xmin", "ymin", "xmax", "ymax"]
            .into_iter()
            .map(|nm| {
                // GeoParquet 1.1: covering struct children are non-nullable doubles (`flags = 0`)
                Box::into_raw(Box::new(make_schema_node("g", nm, 0, None, Vec::new())))
            })
            .collect();
        children.push(Box::into_raw(Box::new(make_schema_node("+s", &st.bbox_col_name, ARROW_FLAG_NULLABLE, None, bbox_children))));
    }

    make_schema_node("+s", "", 0, None, children)
}

fn set_bit(buf: &mut [u8], idx: usize) {
    buf[idx >> 3] |= 1u8 << (idx & 7);
}

fn get_bit(buf: *const u8, idx: usize) -> bool {
    if buf.is_null() {
        return true;
    }
    let byte = unsafe { *buf.add(idx >> 3) };
    ((byte >> (idx & 7)) & 1) != 0
}

fn finalize_validity(validity: Vec<u8>, null_count: i64) -> (Option<Vec<u8>>, *const c_void) {
    if null_count == 0 {
        (None, ptr::null())
    } else {
        let ptr = validity.as_ptr().cast::<c_void>();
        (Some(validity), ptr)
    }
}

fn make_f64_leaf_non_null(vals: Vec<f64>) -> ArrowArray {
    let len = vals.len() as i64;
    let dat_ptr = if vals.is_empty() { ptr::NonNull::<f64>::dangling().as_ptr().cast::<c_void>() } else { vals.as_ptr().cast::<c_void>() };
    let mut priv_box = Box::new(ArrayPrivate {
        _validity: None,
        _backing: ArrayBacking::F64(vals),
        buffers: vec![ptr::null(), dat_ptr],
        children: Vec::new(),
    });
    let bufs_ptr = priv_box.buffers.as_mut_ptr();
    ArrowArray {
        length: len,
        null_count: 0,
        offset: 0,
        n_buffers: 2,
        n_children: 0,
        buffers: bufs_ptr,
        children: ptr::null_mut(),
        dictionary: ptr::null_mut(),
        release: Some(release_array),
        private_data: Box::into_raw(priv_box).cast::<c_void>(),
    }
}

fn build_varbinary_slice<F>(n_rows: usize, mut get_bytes: F) -> Result<ArrowArray, String>
where
    F: FnMut(usize) -> Option<Vec<u8>>,
{
    let mut validity = vec![0u8; n_rows.div_ceil(8)];
    let mut offsets = Vec::with_capacity(n_rows + 1);
    let mut data = Vec::new();
    let mut null_count = 0i64;
    offsets.push(0i32);

    for r in 0..n_rows {
        if let Some(bytes) = get_bytes(r) {
            let next_len = data.len().checked_add(bytes.len()).ok_or_else(|| "Variable-width buffer overflow".to_string())?;
            if next_len > (i32::MAX as usize) {
                return Err("Variable-width Arrow column exceeds 2 GiB int32 offset limit".to_string());
            }
            set_bit(&mut validity, r);
            data.extend_from_slice(&bytes);
        } else {
            null_count += 1;
        }
        offsets.push(data.len() as i32);
    }

    let (val_opt, val_ptr) = finalize_validity(validity, null_count);
    let off_ptr = offsets.as_ptr().cast::<c_void>();
    let dat_ptr = if data.is_empty() { ptr::NonNull::<u8>::dangling().as_ptr().cast::<c_void>() } else { data.as_ptr().cast::<c_void>() };
    let mut priv_box = Box::new(ArrayPrivate {
        _validity: val_opt,
        _backing: ArrayBacking::VarBinary { offsets, data },
        buffers: vec![val_ptr, off_ptr, dat_ptr],
        children: Vec::new(),
    });
    let bufs_ptr = priv_box.buffers.as_mut_ptr();
    Ok(ArrowArray {
        length: n_rows as i64,
        null_count,
        offset: 0,
        n_buffers: 3,
        n_children: 0,
        buffers: bufs_ptr,
        children: ptr::null_mut(),
        dictionary: ptr::null_mut(),
        release: Some(release_array),
        private_data: Box::into_raw(priv_box).cast::<c_void>(),
    })
}

// Determine end row for next batch respecting BOTH `batch_rows` AND per-column `256 MiB` byte cap.
fn next_batch_end(st: &ProducerState) -> Result<usize, String> {
    let total_rows = st.layer.features.len();
    let start = st.cursor;
    if start >= total_rows {
        return Ok(total_rows);
    }
    let max_end = total_rows.min(start.saturating_add(st.batch_rows.max(1)));
    let fields = st.layer.schema.fields();
    // Track cumulative bytes per variable-width column + 1 slot for WKB geometry
    let mut col_bytes = vec![0usize; fields.len() + 1];
    let geom_slot = fields.len();

    let mut end = start;
    while end < max_end {
        let feat = &st.layer.features[end];
        let wkb_len = feat.geometry.as_ref().map_or(0, |g| g.to_wkb().len());
        if wkb_len > (i32::MAX as usize) {
            return Err(format!("Feature {} WKB geometry ({wkb_len} bytes) exceeds 2 GiB Arrow Binary offset limit", end + 1));
        }
        let mut would_exceed_cap = col_bytes[geom_slot].saturating_add(wkb_len) > MAX_VAR_BYTES_PER_COL;

        for (c, fdef) in fields.iter().enumerate() {
            let add_len = match fdef.field_type {
                FieldType::Blob => match feat.get_by_index(c) {
                    Some(FieldValue::Blob(b)) => b.len(),
                    _ => 0,
                },
                FieldType::Text | FieldType::Date | FieldType::DateTime | FieldType::Json => {
                    field_value_to_text(feat.get_by_index(c)).map_or(0, |s| s.len())
                }
                _ => 0,
            };
            if add_len > (i32::MAX as usize) {
                return Err(format!("Column '{}' at row {} ({add_len} bytes) exceeds 2 GiB Arrow offset limit", fdef.name, end + 1));
            }
            if col_bytes[c].saturating_add(add_len) > MAX_VAR_BYTES_PER_COL {
                would_exceed_cap = true;
            }
        }

        // Always emit at least 1 row if a single valid row is between 256 MiB and 2 GiB
        if would_exceed_cap && end > start {
            break;
        }

        col_bytes[geom_slot] += wkb_len;
        for (c, fdef) in fields.iter().enumerate() {
            match fdef.field_type {
                FieldType::Blob => {
                    if let Some(FieldValue::Blob(b)) = feat.get_by_index(c) {
                        col_bytes[c] += b.len();
                    }
                }
                FieldType::Text | FieldType::Date | FieldType::DateTime | FieldType::Json => {
                    if let Some(s) = field_value_to_text(feat.get_by_index(c)) {
                        col_bytes[c] += s.len();
                    }
                }
                _ => {}
            }
        }
        end += 1;
    }
    Ok(end)
}

fn build_batch_array(st: &ProducerState, start: usize, end: usize) -> Result<ArrowArray, String> {
    let slice = &st.layer.features[start..end];
    let n_rows = slice.len();
    let extra = 1 + usize::from(st.include_bbox);
    let mut children: Vec<*mut ArrowArray> = Vec::with_capacity(st.layer.schema.len() + extra);

    for (col_idx, fdef) in st.layer.schema.fields().iter().enumerate() {
        let arr = match fdef.field_type {
            FieldType::Integer if st.col_fits_i32[col_idx] => {
                let mut validity = vec![0u8; n_rows.div_ceil(8)];
                let mut vals = vec![0i32; n_rows];
                let mut null_count = 0i64;
                for (r, feat) in slice.iter().enumerate() {
                    if let Some(FieldValue::Integer(v)) = feat.get_by_index(col_idx) {
                        set_bit(&mut validity, r);
                        vals[r] = *v as i32;
                    } else {
                        null_count += 1;
                    }
                }
                let (val_opt, val_ptr) = finalize_validity(validity, null_count);
                let dat_ptr = if vals.is_empty() {
                    ptr::NonNull::<i32>::dangling().as_ptr().cast::<c_void>()
                } else {
                    vals.as_ptr().cast::<c_void>()
                };
                let mut priv_box = Box::new(ArrayPrivate {
                    _validity: val_opt,
                    _backing: ArrayBacking::I32(vals),
                    buffers: vec![val_ptr, dat_ptr],
                    children: Vec::new(),
                });
                let bufs_ptr = priv_box.buffers.as_mut_ptr();
                ArrowArray {
                    length: n_rows as i64,
                    null_count,
                    offset: 0,
                    n_buffers: 2,
                    n_children: 0,
                    buffers: bufs_ptr,
                    children: ptr::null_mut(),
                    dictionary: ptr::null_mut(),
                    release: Some(release_array),
                    private_data: Box::into_raw(priv_box).cast::<c_void>(),
                }
            }
            FieldType::Integer => {
                let mut validity = vec![0u8; n_rows.div_ceil(8)];
                let mut vals = vec![0i64; n_rows];
                let mut null_count = 0i64;
                for (r, feat) in slice.iter().enumerate() {
                    if let Some(FieldValue::Integer(v)) = feat.get_by_index(col_idx) {
                        set_bit(&mut validity, r);
                        vals[r] = *v;
                    } else {
                        null_count += 1;
                    }
                }
                let (val_opt, val_ptr) = finalize_validity(validity, null_count);
                let dat_ptr = if vals.is_empty() {
                    ptr::NonNull::<i64>::dangling().as_ptr().cast::<c_void>()
                } else {
                    vals.as_ptr().cast::<c_void>()
                };
                let mut priv_box = Box::new(ArrayPrivate {
                    _validity: val_opt,
                    _backing: ArrayBacking::I64(vals),
                    buffers: vec![val_ptr, dat_ptr],
                    children: Vec::new(),
                });
                let bufs_ptr = priv_box.buffers.as_mut_ptr();
                ArrowArray {
                    length: n_rows as i64,
                    null_count,
                    offset: 0,
                    n_buffers: 2,
                    n_children: 0,
                    buffers: bufs_ptr,
                    children: ptr::null_mut(),
                    dictionary: ptr::null_mut(),
                    release: Some(release_array),
                    private_data: Box::into_raw(priv_box).cast::<c_void>(),
                }
            }
            FieldType::Float => {
                let mut validity = vec![0u8; n_rows.div_ceil(8)];
                let mut vals = vec![0.0f64; n_rows];
                let mut null_count = 0i64;
                for (r, feat) in slice.iter().enumerate() {
                    match feat.get_by_index(col_idx) {
                        Some(FieldValue::Float(v)) if !v.is_nan() => {
                            set_bit(&mut validity, r);
                            vals[r] = *v;
                        }
                        Some(FieldValue::Integer(v)) => {
                            set_bit(&mut validity, r);
                            vals[r] = *v as f64;
                        }
                        _ => null_count += 1,
                    }
                }
                let (val_opt, val_ptr) = finalize_validity(validity, null_count);
                let dat_ptr = if vals.is_empty() {
                    ptr::NonNull::<f64>::dangling().as_ptr().cast::<c_void>()
                } else {
                    vals.as_ptr().cast::<c_void>()
                };
                let mut priv_box = Box::new(ArrayPrivate {
                    _validity: val_opt,
                    _backing: ArrayBacking::F64(vals),
                    buffers: vec![val_ptr, dat_ptr],
                    children: Vec::new(),
                });
                let bufs_ptr = priv_box.buffers.as_mut_ptr();
                ArrowArray {
                    length: n_rows as i64,
                    null_count,
                    offset: 0,
                    n_buffers: 2,
                    n_children: 0,
                    buffers: bufs_ptr,
                    children: ptr::null_mut(),
                    dictionary: ptr::null_mut(),
                    release: Some(release_array),
                    private_data: Box::into_raw(priv_box).cast::<c_void>(),
                }
            }
            FieldType::Boolean => {
                let mut validity = vec![0u8; n_rows.div_ceil(8)];
                let mut bits = vec![0u8; n_rows.div_ceil(8)];
                let mut null_count = 0i64;
                for (r, feat) in slice.iter().enumerate() {
                    if let Some(FieldValue::Boolean(b)) = feat.get_by_index(col_idx) {
                        set_bit(&mut validity, r);
                        if *b {
                            set_bit(&mut bits, r);
                        }
                    } else {
                        null_count += 1;
                    }
                }
                let (val_opt, val_ptr) = finalize_validity(validity, null_count);
                let dat_ptr =
                    if bits.is_empty() { ptr::NonNull::<u8>::dangling().as_ptr().cast::<c_void>() } else { bits.as_ptr().cast::<c_void>() };
                let mut priv_box = Box::new(ArrayPrivate {
                    _validity: val_opt,
                    _backing: ArrayBacking::Bits(bits),
                    buffers: vec![val_ptr, dat_ptr],
                    children: Vec::new(),
                });
                let bufs_ptr = priv_box.buffers.as_mut_ptr();
                ArrowArray {
                    length: n_rows as i64,
                    null_count,
                    offset: 0,
                    n_buffers: 2,
                    n_children: 0,
                    buffers: bufs_ptr,
                    children: ptr::null_mut(),
                    dictionary: ptr::null_mut(),
                    release: Some(release_array),
                    private_data: Box::into_raw(priv_box).cast::<c_void>(),
                }
            }
            FieldType::Blob => build_varbinary_slice(n_rows, |r| {
                if let Some(FieldValue::Blob(b)) = slice[r].get_by_index(col_idx) { Some(b.clone()) } else { None }
            })?,
            FieldType::Text | FieldType::Date | FieldType::DateTime | FieldType::Json => {
                build_varbinary_slice(n_rows, |r| field_value_to_text(slice[r].get_by_index(col_idx)).map(String::into_bytes))?
            }
        };
        children.push(Box::into_raw(Box::new(arr)));
    }

    let geom_arr = build_varbinary_slice(n_rows, |r| slice[r].geometry.as_ref().map(terrio::Geometry::to_wkb))?;
    children.push(Box::into_raw(Box::new(geom_arr)));

    if st.include_bbox {
        let mut bbox_validity = vec![0u8; n_rows.div_ceil(8)];
        let mut xmins = vec![0.0f64; n_rows];
        let mut ymins = vec![0.0f64; n_rows];
        let mut xmaxs = vec![0.0f64; n_rows];
        let mut ymaxs = vec![0.0f64; n_rows];
        let mut null_count = 0i64;

        for (r, feat) in slice.iter().enumerate() {
            if let Some(g) = &feat.geometry
                && !g.is_empty()
                && let Some(bb) = g.bbox()
                && bb.min_x.is_finite()
                && bb.min_y.is_finite()
                && bb.max_x.is_finite()
                && bb.max_y.is_finite()
            {
                set_bit(&mut bbox_validity, r);
                xmins[r] = bb.min_x;
                ymins[r] = bb.min_y;
                xmaxs[r] = bb.max_x;
                ymaxs[r] = bb.max_y;
            } else {
                // Null struct bit + 0.0 placeholders (never NaN, preserving Parquet statistics)
                null_count += 1;
            }
        }

        let (val_opt, val_ptr) = finalize_validity(bbox_validity, null_count);
        let bbox_children = vec![
            Box::into_raw(Box::new(make_f64_leaf_non_null(xmins))),
            Box::into_raw(Box::new(make_f64_leaf_non_null(ymins))),
            Box::into_raw(Box::new(make_f64_leaf_non_null(xmaxs))),
            Box::into_raw(Box::new(make_f64_leaf_non_null(ymaxs))),
        ];
        let mut priv_box =
            Box::new(ArrayPrivate { _validity: val_opt, _backing: ArrayBacking::Struct, buffers: vec![val_ptr], children: bbox_children });
        let bufs_ptr = priv_box.buffers.as_mut_ptr();
        let ch_ptr = priv_box.children.as_mut_ptr();
        children.push(Box::into_raw(Box::new(ArrowArray {
            length: n_rows as i64,
            null_count,
            offset: 0,
            n_buffers: 1,
            n_children: 4,
            buffers: bufs_ptr,
            children: ch_ptr,
            dictionary: ptr::null_mut(),
            release: Some(release_array),
            private_data: Box::into_raw(priv_box).cast::<c_void>(),
        })));
    }

    let n_children = children.len() as i64;
    let mut priv_box = Box::new(ArrayPrivate { _validity: None, _backing: ArrayBacking::Struct, buffers: vec![ptr::null()], children });
    let bufs_ptr = priv_box.buffers.as_mut_ptr();
    let children_ptr = priv_box.children.as_mut_ptr();
    Ok(ArrowArray {
        length: n_rows as i64,
        null_count: 0,
        offset: 0,
        n_buffers: 1,
        n_children,
        buffers: bufs_ptr,
        children: children_ptr,
        dictionary: ptr::null_mut(),
        release: Some(release_array),
        private_data: Box::into_raw(priv_box).cast::<c_void>(),
    })
}

unsafe extern "C" fn stream_get_schema(stream: *mut ArrowArrayStream, out: *mut ArrowSchema) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if stream.is_null() || out.is_null() {
            return 22; // EINVAL
        }
        unsafe {
            *out = ArrowSchema::default();
        }
        let st = unsafe { &*stream };
        if st.private_data.is_null() {
            return 22;
        }
        let priv_data = unsafe { &*st.private_data.cast::<ProducerState>() };
        unsafe {
            *out = build_producer_schema(priv_data);
        }
        0
    }))
    .unwrap_or(5)
}

unsafe extern "C" fn stream_get_next(stream: *mut ArrowArrayStream, out: *mut ArrowArray) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if stream.is_null() || out.is_null() {
            return 22;
        }
        unsafe {
            *out = ArrowArray::default();
        }
        let st = unsafe { &mut *stream };
        if st.private_data.is_null() {
            return 22;
        }
        let priv_data = unsafe { &mut *st.private_data.cast::<ProducerState>() };
        if priv_data.cursor >= priv_data.layer.features.len() {
            // EOS: zeroed ArrowArray with `release = None`
            return 0;
        }
        let end = match next_batch_end(priv_data) {
            Ok(e) => e,
            Err(msg) => {
                priv_data.last_error = CString::new(msg.replace('\0', " ")).ok();
                return 75; // EOVERFLOW
            }
        };
        match build_batch_array(priv_data, priv_data.cursor, end) {
            Ok(arr) => {
                priv_data.cursor = end;
                priv_data.last_error = None;
                unsafe {
                    *out = arr;
                }
                0
            }
            Err(msg) => {
                priv_data.last_error = CString::new(msg.replace('\0', " ")).ok();
                75
            }
        }
    }))
    .unwrap_or(5)
}

unsafe extern "C" fn stream_get_last_error(stream: *mut ArrowArrayStream) -> *const c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if stream.is_null() {
            return ptr::null();
        }
        let st = unsafe { &*stream };
        if st.private_data.is_null() {
            return ptr::null();
        }
        let priv_data = unsafe { &*st.private_data.cast::<ProducerState>() };
        priv_data.last_error.as_ref().map_or(ptr::null(), |cs| cs.as_ptr())
    }))
    .unwrap_or(ptr::null())
}

unsafe extern "C" fn release_stream(stream: *mut ArrowArrayStream) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if stream.is_null() {
            return;
        }
        let st = unsafe { &mut *stream };
        if st.release.is_none() {
            return;
        }
        if !st.private_data.is_null() {
            unsafe {
                drop(Box::from_raw(st.private_data.cast::<ProducerState>()));
            }
        }
        st.release = None;
        st.private_data = ptr::null_mut();
    }));
}

// Export a `TrVect` as a chunked `ArrowArrayStream` into `stream_xptr`.
#[savvy]
pub fn tr_vect_export_arrow_stream_impl(
    v: &TrVect,
    stream_xptr: Sexp,
    batch_size: i32,
    include_bbox: bool,
    bbox_col_name: &str,
) -> savvy::Result<()> {
    let out_stream = extract_stream_mut_ptr(stream_xptr, "Destination")?;
    let layer = Arc::new(v.active_layer()?.clone());
    let col_fits_i32 = compute_col_fits_i32(&layer);
    let batch_rows = if batch_size > 0 { batch_size as usize } else { 65_536 };
    let priv_box = Box::new(ProducerState {
        layer,
        col_fits_i32,
        cursor: 0,
        batch_rows,
        include_bbox,
        bbox_col_name: bbox_col_name.to_string(),
        last_error: None,
    });
    unsafe {
        if let Some(existing_rel) = (*out_stream).release {
            existing_rel(out_stream);
        }
        *out_stream = ArrowArrayStream {
            get_schema: Some(stream_get_schema),
            get_next: Some(stream_get_next),
            get_last_error: Some(stream_get_last_error),
            release: Some(release_stream),
            private_data: Box::into_raw(priv_box).cast::<c_void>(),
        };
    }
    Ok(())
}

// ── Streaming Consumer (`ArrowArrayStream` -> `TrVect`) ──────────────────────

#[derive(Clone, Debug)]
enum GeomDecoder {
    Wkb,
    Wkt,
    PointStruct { x_idx: usize, y_idx: usize, z_idx: Option<usize>, m_idx: Option<usize> },
    PointFixedList { dim: usize, has_z: bool, has_m: bool },
}

#[derive(Clone, Debug)]
enum AttrDecoder {
    Bool,
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F16,
    F32,
    F64,
    Utf8 { large: bool },
    Utf8View,
    Binary { large: bool },
    BinaryView,
    FixedBinary(usize),
    Date32,
    Date64,
    Timestamp { unit: char, tz: String },
}

fn cstr_opt(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

// Pure-integer Howard Hinnant `civil_from_days` (days since 1970-01-01 -> `(year, month, day)`).
fn civil_from_days(z_days: i64) -> (i64, u32, u32) {
    let z = z_days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn format_timestamp(val: i64, unit: char, tz: &str) -> String {
    let (secs, nanos) = match unit {
        's' => (val, 0i64),
        'm' => (val.div_euclid(1_000), val.rem_euclid(1_000) * 1_000_000),
        'u' => (val.div_euclid(1_000_000), val.rem_euclid(1_000_000) * 1_000),
        _ => (val.div_euclid(1_000_000_000), val.rem_euclid(1_000_000_000)),
    };
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    let suffix = if tz.is_empty() { "" } else { "Z" };
    if nanos == 0 || unit == 's' {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{suffix}")
    } else {
        match unit {
            'm' => {
                let millis = nanos / 1_000_000;
                format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}{suffix}")
            }
            'u' => {
                let micros = nanos / 1_000;
                format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}{suffix}")
            }
            _ => {
                format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{nanos:09}{suffix}")
            }
        }
    }
}

// Convert IEEE-754 binary16 (`u16`) to `f64` without external crate calls.
fn f16_bits_to_f64(bits: u16) -> f64 {
    let sign = if (bits & 0x8000) != 0 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1F) as i32;
    let frac = (bits & 0x03FF) as u32;
    if exp == 0 {
        if frac == 0 { sign * 0.0 } else { sign * (f64::from(frac) / 1024.0) * 2.0f64.powi(-14) }
    } else if exp == 31 {
        if frac == 0 { sign * f64::INFINITY } else { f64::NAN }
    } else {
        sign * (1.0 + f64::from(frac) / 1024.0) * 2.0f64.powi(exp - 15)
    }
}

fn parse_attr_format(fmt: &str, ext_name: &str) -> Option<(AttrDecoder, FieldType)> {
    let is_json = ext_name == "arrow.json";
    match fmt {
        "b" => Some((AttrDecoder::Bool, FieldType::Boolean)),
        "c" => Some((AttrDecoder::I8, FieldType::Integer)),
        "C" => Some((AttrDecoder::U8, FieldType::Integer)),
        "s" => Some((AttrDecoder::I16, FieldType::Integer)),
        "S" => Some((AttrDecoder::U16, FieldType::Integer)),
        "i" => Some((AttrDecoder::I32, FieldType::Integer)),
        "I" => Some((AttrDecoder::U32, FieldType::Integer)),
        "l" => Some((AttrDecoder::I64, FieldType::Integer)),
        "L" => Some((AttrDecoder::U64, FieldType::Integer)),
        "e" => Some((AttrDecoder::F16, FieldType::Float)),
        "f" => Some((AttrDecoder::F32, FieldType::Float)),
        "g" => Some((AttrDecoder::F64, FieldType::Float)),
        "u" => Some((AttrDecoder::Utf8 { large: false }, if is_json { FieldType::Json } else { FieldType::Text })),
        "U" => Some((AttrDecoder::Utf8 { large: true }, if is_json { FieldType::Json } else { FieldType::Text })),
        "vu" => Some((AttrDecoder::Utf8View, if is_json { FieldType::Json } else { FieldType::Text })),
        "z" => Some((AttrDecoder::Binary { large: false }, FieldType::Blob)),
        "Z" => Some((AttrDecoder::Binary { large: true }, FieldType::Blob)),
        "vz" => Some((AttrDecoder::BinaryView, FieldType::Blob)),
        "tdD" => Some((AttrDecoder::Date32, FieldType::Date)),
        "tdm" => Some((AttrDecoder::Date64, FieldType::Date)),
        _ if fmt.starts_with("w:") => {
            let n = fmt[2..].parse::<usize>().ok()?;
            Some((AttrDecoder::FixedBinary(n), FieldType::Blob))
        }
        _ if fmt.starts_with("ts") && fmt.len() >= 4 && fmt.as_bytes()[3] == b':' => {
            let unit = fmt.as_bytes()[2] as char;
            let tz = fmt[4..].to_string();
            Some((AttrDecoder::Timestamp { unit, tz }, FieldType::DateTime))
        }
        _ => None,
    }
}

unsafe fn array_is_valid(arr: &ArrowArray, logical_idx: usize) -> bool {
    if arr.n_buffers <= 0 || arr.buffers.is_null() {
        return true;
    }
    let val_buf = unsafe { *arr.buffers }.cast::<u8>();
    if val_buf.is_null() {
        return true;
    }
    get_bit(val_buf, (arr.offset as usize) + logical_idx)
}

unsafe fn read_dict_index(arr: &ArrowArray, idx_fmt: &str, logical_idx: usize) -> Result<Option<usize>, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(None);
    }
    if arr.n_buffers < 2 || arr.buffers.is_null() {
        return Err("Malformed dictionary index array buffers".to_string());
    }
    let data_ptr = unsafe { *arr.buffers.add(1) }.cast::<u8>();
    if data_ptr.is_null() {
        return Err("NULL dictionary index buffer".to_string());
    }
    let pos = (arr.offset as usize) + logical_idx;
    let idx_i64: i64 = unsafe {
        match idx_fmt {
            "c" => i64::from(ptr::read_unaligned(data_ptr.cast::<i8>().add(pos))),
            "C" => i64::from(ptr::read_unaligned(data_ptr.add(pos))),
            "s" => i64::from(ptr::read_unaligned(data_ptr.cast::<i16>().add(pos))),
            "S" => i64::from(ptr::read_unaligned(data_ptr.cast::<u16>().add(pos))),
            "i" => i64::from(ptr::read_unaligned(data_ptr.cast::<i32>().add(pos))),
            "I" => i64::from(ptr::read_unaligned(data_ptr.cast::<u32>().add(pos))),
            "l" => ptr::read_unaligned(data_ptr.cast::<i64>().add(pos)),
            _ => return Err(format!("Unsupported dictionary index format '{idx_fmt}'")),
        }
    };
    if idx_i64 < 0 {
        return Err(format!("Negative dictionary index {idx_i64}"));
    }
    Ok(Some(idx_i64 as usize))
}

unsafe fn read_var_bytes(arr: &ArrowArray, large: bool, logical_idx: usize) -> Result<Option<&[u8]>, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(None);
    }
    if arr.n_buffers < 3 || arr.buffers.is_null() {
        return Err("Variable-width Arrow array has < 3 buffers".to_string());
    }
    let off_buf = unsafe { *arr.buffers.add(1) }.cast::<u8>();
    let dat_buf = unsafe { *arr.buffers.add(2) }.cast::<u8>();
    if off_buf.is_null() {
        return Err("NULL offsets buffer in variable-width Arrow array".to_string());
    }
    let pos = (arr.offset as usize) + logical_idx;
    let (start, end) = if large {
        let s = unsafe { ptr::read_unaligned(off_buf.cast::<i64>().add(pos)) };
        let e = unsafe { ptr::read_unaligned(off_buf.cast::<i64>().add(pos + 1)) };
        if s < 0 || e < s {
            return Err("Invalid int64 variable-width offsets".to_string());
        }
        (s as usize, e as usize)
    } else {
        let s = unsafe { ptr::read_unaligned(off_buf.cast::<i32>().add(pos)) };
        let e = unsafe { ptr::read_unaligned(off_buf.cast::<i32>().add(pos + 1)) };
        if s < 0 || e < s {
            return Err("Invalid int32 variable-width offsets".to_string());
        }
        (s as usize, e as usize)
    };
    let len = end - start;
    if len == 0 {
        return Ok(Some(&[]));
    }
    if dat_buf.is_null() {
        return Err("NULL data buffer for non-empty variable-width slice".to_string());
    }
    Ok(Some(unsafe { std::slice::from_raw_parts(dat_buf.add(start), len) }))
}

unsafe fn read_view_bytes(arr: &ArrowArray, logical_idx: usize) -> Result<Option<&[u8]>, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(None);
    }
    if arr.n_buffers < 2 || arr.buffers.is_null() {
        return Err("BinaryView/Utf8View array has < 2 buffers".to_string());
    }
    let views_buf = unsafe { *arr.buffers.add(1) }.cast::<u8>();
    if views_buf.is_null() {
        return Err("NULL views buffer in BinaryView array".to_string());
    }
    let pos = (arr.offset as usize) + logical_idx;
    let slot = unsafe { views_buf.add(pos * 16) };
    let len = unsafe { ptr::read_unaligned(slot.cast::<i32>()) };
    if len < 0 {
        return Err("Negative length in BinaryView".to_string());
    }
    let ulen = len as usize;
    if ulen == 0 {
        return Ok(Some(&[]));
    }
    if ulen <= 12 {
        return Ok(Some(unsafe { std::slice::from_raw_parts(slot.add(4), ulen) }));
    }
    let buf_idx = unsafe { ptr::read_unaligned(slot.add(8).cast::<i32>()) };
    let byte_off = unsafe { ptr::read_unaligned(slot.add(12).cast::<i32>()) };
    if buf_idx < 0 || byte_off < 0 || (2 + i64::from(buf_idx)) >= arr.n_buffers {
        return Err("Out-of-bounds variadic buffer index in BinaryView".to_string());
    }
    let var_buf = unsafe { *arr.buffers.add(2 + (buf_idx as usize)) }.cast::<u8>();
    if var_buf.is_null() {
        return Err("NULL variadic data buffer in BinaryView".to_string());
    }
    Ok(Some(unsafe { std::slice::from_raw_parts(var_buf.add(byte_off as usize), ulen) }))
}

unsafe fn decode_attr_cell(arr: &ArrowArray, dec: &AttrDecoder, logical_idx: usize) -> Result<FieldValue, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(FieldValue::Null);
    }
    let pos = (arr.offset as usize) + logical_idx;
    match dec {
        AttrDecoder::Bool => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u8>();
            Ok(FieldValue::Boolean(get_bit(dat, pos)))
        }
        AttrDecoder::I8 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i8>();
            Ok(FieldValue::Integer(i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) })))
        }
        AttrDecoder::U8 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u8>();
            Ok(FieldValue::Integer(i64::from(unsafe { *dat.add(pos) })))
        }
        AttrDecoder::I16 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i16>();
            Ok(FieldValue::Integer(i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) })))
        }
        AttrDecoder::U16 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u16>();
            Ok(FieldValue::Integer(i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) })))
        }
        AttrDecoder::I32 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i32>();
            Ok(FieldValue::Integer(i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) })))
        }
        AttrDecoder::U32 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u32>();
            Ok(FieldValue::Integer(i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) })))
        }
        AttrDecoder::I64 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i64>();
            Ok(FieldValue::Integer(unsafe { ptr::read_unaligned(dat.add(pos)) }))
        }
        AttrDecoder::U64 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u64>();
            let u = unsafe { ptr::read_unaligned(dat.add(pos)) };
            let iv = i64::try_from(u).map_err(|_| format!("uint64 value {u} exceeds signed int64 attribute range"))?;
            Ok(FieldValue::Integer(iv))
        }
        AttrDecoder::F16 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u16>();
            let v = f16_bits_to_f64(unsafe { ptr::read_unaligned(dat.add(pos)) });
            Ok(if v.is_nan() { FieldValue::Null } else { FieldValue::Float(v) })
        }
        AttrDecoder::F32 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<f32>();
            let v = f64::from(unsafe { ptr::read_unaligned(dat.add(pos)) });
            Ok(if v.is_nan() { FieldValue::Null } else { FieldValue::Float(v) })
        }
        AttrDecoder::F64 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<f64>();
            let v = unsafe { ptr::read_unaligned(dat.add(pos)) };
            Ok(if v.is_nan() { FieldValue::Null } else { FieldValue::Float(v) })
        }
        AttrDecoder::Utf8 { large } => match unsafe { read_var_bytes(arr, *large, logical_idx) }? {
            Some(b) => {
                let s = std::str::from_utf8(b).map_err(|e| format!("Invalid UTF-8 in Arrow string: {e}"))?;
                Ok(FieldValue::Text(s.to_string()))
            }
            None => Ok(FieldValue::Null),
        },
        AttrDecoder::Utf8View => match unsafe { read_view_bytes(arr, logical_idx) }? {
            Some(b) => {
                let s = std::str::from_utf8(b).map_err(|e| format!("Invalid UTF-8 in Arrow Utf8View: {e}"))?;
                Ok(FieldValue::Text(s.to_string()))
            }
            None => Ok(FieldValue::Null),
        },
        AttrDecoder::Binary { large } => match unsafe { read_var_bytes(arr, *large, logical_idx) }? {
            Some(b) => Ok(FieldValue::Blob(b.to_vec())),
            None => Ok(FieldValue::Null),
        },
        AttrDecoder::BinaryView => match unsafe { read_view_bytes(arr, logical_idx) }? {
            Some(b) => Ok(FieldValue::Blob(b.to_vec())),
            None => Ok(FieldValue::Null),
        },
        AttrDecoder::FixedBinary(width) => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<u8>();
            let slice = unsafe { std::slice::from_raw_parts(dat.add(pos * (*width)), *width) };
            Ok(FieldValue::Blob(slice.to_vec()))
        }
        AttrDecoder::Date32 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i32>();
            let days = i64::from(unsafe { ptr::read_unaligned(dat.add(pos)) });
            let (y, m, d) = civil_from_days(days);
            Ok(FieldValue::Date(format!("{y:04}-{m:02}-{d:02}")))
        }
        AttrDecoder::Date64 => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i64>();
            let ms = unsafe { ptr::read_unaligned(dat.add(pos)) };
            let (y, m, d) = civil_from_days(ms.div_euclid(86_400_000));
            Ok(FieldValue::Date(format!("{y:04}-{m:02}-{d:02}")))
        }
        AttrDecoder::Timestamp { unit, tz } => {
            let dat = unsafe { *arr.buffers.add(1) }.cast::<i64>();
            let ts = unsafe { ptr::read_unaligned(dat.add(pos)) };
            Ok(FieldValue::DateTime(format_timestamp(ts, *unit, tz)))
        }
    }
}

unsafe fn read_num_as_f64(arr: &ArrowArray, fmt: &str, logical_idx: usize) -> Result<Option<f64>, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(None);
    }
    let pos = (arr.offset as usize) + logical_idx;
    let dat = unsafe { *arr.buffers.add(1) }.cast::<u8>();
    let v = match fmt {
        "g" => unsafe { ptr::read_unaligned(dat.cast::<f64>().add(pos)) },
        "f" => f64::from(unsafe { ptr::read_unaligned(dat.cast::<f32>().add(pos)) }),
        "e" => f16_bits_to_f64(unsafe { ptr::read_unaligned(dat.cast::<u16>().add(pos)) }),
        other => return Err(format!("Unsupported coordinate float format '{other}'")),
    };
    Ok(Some(v))
}

unsafe fn decode_geom_cell(
    arr: &ArrowArray,
    fmt: &str,
    child_fmts: &[String],
    dec: &GeomDecoder,
    logical_idx: usize,
) -> Result<Option<Geometry>, String> {
    if !unsafe { array_is_valid(arr, logical_idx) } {
        return Ok(None);
    }
    match dec {
        GeomDecoder::Wkb => {
            let bytes_opt = match fmt {
                "z" => unsafe { read_var_bytes(arr, false, logical_idx) }?,
                "Z" => unsafe { read_var_bytes(arr, true, logical_idx) }?,
                "vz" => unsafe { read_view_bytes(arr, logical_idx) }?,
                other => return Err(format!("Unsupported WKB Arrow format '{other}'")),
            };
            match bytes_opt {
                Some(b) if !b.is_empty() => Geometry::from_wkb(b).map(Some).map_err(|e| format!("Invalid WKB geometry: {e}")),
                _ => Ok(None),
            }
        }
        GeomDecoder::Wkt => {
            let bytes_opt = match fmt {
                "u" => unsafe { read_var_bytes(arr, false, logical_idx) }?,
                "U" => unsafe { read_var_bytes(arr, true, logical_idx) }?,
                "vu" => unsafe { read_view_bytes(arr, logical_idx) }?,
                other => return Err(format!("Unsupported WKT Arrow format '{other}'")),
            };
            match bytes_opt {
                Some(b) if !b.is_empty() => {
                    let s = std::str::from_utf8(b).map_err(|e| format!("Invalid UTF-8 WKT: {e}"))?;
                    if s.trim().is_empty() {
                        return Ok(None);
                    }
                    let lyr = terrio::memory::parse_geometries(s, "wkt").map_err(|e| format!("Invalid WKT geometry '{s}': {e}"))?;
                    Ok(lyr.features.into_iter().next().and_then(|f| f.geometry))
                }
                _ => Ok(None),
            }
        }
        GeomDecoder::PointStruct { x_idx, y_idx, z_idx, m_idx } => {
            let parent_row = (arr.offset as usize) + logical_idx;
            let ch_x = unsafe { &**arr.children.add(*x_idx) };
            let ch_y = unsafe { &**arr.children.add(*y_idx) };
            let x_opt = unsafe { read_num_as_f64(ch_x, &child_fmts[*x_idx], parent_row) }?;
            let y_opt = unsafe { read_num_as_f64(ch_y, &child_fmts[*y_idx], parent_row) }?;
            match (x_opt, y_opt) {
                (Some(x), Some(y)) if !x.is_nan() && !y.is_nan() => {
                    let z = if let Some(zi) = z_idx {
                        let ch_z = unsafe { &**arr.children.add(*zi) };
                        unsafe { read_num_as_f64(ch_z, &child_fmts[*zi], parent_row) }?.filter(|v| !v.is_nan())
                    } else {
                        None
                    };
                    let m = if let Some(mi) = m_idx {
                        let ch_m = unsafe { &**arr.children.add(*mi) };
                        unsafe { read_num_as_f64(ch_m, &child_fmts[*mi], parent_row) }?.filter(|v| !v.is_nan())
                    } else {
                        None
                    };
                    Ok(Some(Geometry::Point(Coord { x, y, z, m })))
                }
                _ => Ok(None),
            }
        }
        GeomDecoder::PointFixedList { dim, has_z, has_m } => {
            let ch = unsafe { &**arr.children };
            let base = ((arr.offset as usize) + logical_idx) * (*dim);
            let cfmt = child_fmts.first().map_or("g", String::as_str);
            let x_opt = unsafe { read_num_as_f64(ch, cfmt, base) }?;
            let y_opt = unsafe { read_num_as_f64(ch, cfmt, base + 1) }?;
            match (x_opt, y_opt) {
                (Some(x), Some(y)) if !x.is_nan() && !y.is_nan() => {
                    let z =
                        if *has_z && *dim >= 3 { unsafe { read_num_as_f64(ch, cfmt, base + 2) }?.filter(|v| !v.is_nan()) } else { None };
                    let m = if *has_m {
                        let m_off = if *has_z { 3 } else { 2 };
                        if *dim > m_off { unsafe { read_num_as_f64(ch, cfmt, base + m_off) }?.filter(|v| !v.is_nan()) } else { None }
                    } else {
                        None
                    };
                    Ok(Some(Geometry::Point(Coord { x, y, z, m })))
                }
                _ => Ok(None),
            }
        }
    }
}

fn extract_crs_from_geoarrow_meta(ext_meta: &str) -> Option<SpatialRef> {
    if ext_meta.trim().is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(ext_meta).ok()?;
    let crs_val = val.get("crs")?;
    if crs_val.is_null() {
        return None;
    }
    if let Some(s) = crs_val.as_str() { SpatialRef::parse_literal(s).ok() } else { SpatialRef::from_projjson(&crs_val.to_string()).ok() }
}

pub(crate) fn bbox_intersects_geom(geom: &Geometry, filter: (f64, f64, f64, f64)) -> bool {
    bbox_intersects(geom, filter)
}

fn bbox_intersects(geom: &Geometry, filter: (f64, f64, f64, f64)) -> bool {
    let Some(bb) = geom.bbox() else {
        return false;
    };
    let (q_xmin, q_ymin, q_xmax, q_ymax) = filter;
    let y_ok = bb.max_y >= q_ymin && bb.min_y <= q_ymax;
    if !y_ok {
        return false;
    }
    if q_xmin <= q_xmax {
        // Normal query box (also keep antimeridian-wrapping feature boxes `bb.min_x > bb.max_x`)
        if bb.min_x <= bb.max_x { bb.max_x >= q_xmin && bb.min_x <= q_xmax } else { bb.max_x >= q_xmin || bb.min_x <= q_xmax }
    } else {
        // Antimeridian-wrapping query box `[q_xmin..180] U [-180..q_xmax]`
        if bb.min_x <= bb.max_x { bb.max_x >= q_xmin || bb.min_x <= q_xmax } else { true }
    }
}

struct PlannedAttrCol {
    child_idx: usize,
    is_dict: bool,
    idx_fmt: String,
    decoder: AttrDecoder,
}

struct PlannedGeomCol {
    child_idx: usize,
    fmt: String,
    child_fmts: Vec<String>,
    decoder: GeomDecoder,
    ext_crs: Option<SpatialRef>,
}

// Import an `ArrowArrayStream` into `list(vect = TrVect, dropped_columns = chr)`.
#[savvy]
#[allow(clippy::too_many_arguments)]
pub fn tr_vect_import_arrow_stream_impl(
    stream_xptr: Sexp,
    geom_col_hint: &str,
    crs_override: &str,
    bbox_filter: RealSexp,
    drop_cols: StringSexp,
    strict_unsupported: bool,
    layer_name: &str,
) -> savvy::Result<Sexp> {
    let in_ptr = extract_stream_mut_ptr(stream_xptr, "Input")?;
    let stream_guard = unsafe {
        if (*in_ptr).release.is_none() {
            return Err(savvy::Error::new("Input ArrowArrayStream has already been consumed or released"));
        }
        let taken = ptr::read(in_ptr);
        *in_ptr = ArrowArrayStream::default();
        StreamGuard(taken)
    };
    let mut stream = stream_guard;

    let filter_opt = if bbox_filter.is_empty() {
        None
    } else if bbox_filter.len() == 4 {
        let s = bbox_filter.as_slice();
        Some((s[0], s[1], s[2], s[3]))
    } else {
        return Err(savvy::Error::new("`bbox_filter` must be empty or length-4 `c(xmin, ymin, xmax, ymax)`"));
    };

    let drop_set: BTreeSet<String> = drop_cols.iter().map(std::string::ToString::to_string).collect();

    let mut raw_schema = ArrowSchema::default();
    let get_schema_fn = stream.0.get_schema.ok_or_else(|| savvy::Error::new("ArrowArrayStream has NULL get_schema callback"))?;
    let rc_s = unsafe { get_schema_fn(&raw mut stream.0, &raw mut raw_schema) };
    if rc_s != 0 {
        let err_msg = stream
            .0
            .get_last_error
            .map(|f| cstr_opt(unsafe { f(&raw mut stream.0) }))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("errno {rc_s}"));
        return Err(savvy::Error::new(format!("ArrowArrayStream::get_schema failed: {err_msg}")));
    }
    let schema_guard = SchemaGuard(raw_schema);
    let root_fmt = cstr_opt(schema_guard.0.format);
    if root_fmt != "+s" {
        return Err(savvy::Error::new(format!("Expected top-level struct (`+s`) Arrow stream schema, got '{root_fmt}'")));
    }

    let n_ch = schema_guard.0.n_children.max(0) as usize;
    let child_schemas: Vec<&ArrowSchema> = (0..n_ch).map(|i| unsafe { &**schema_guard.0.children.add(i) }).collect();

    // Locate geometry column
    let mut geom_idx: Option<usize> = None;
    if !geom_col_hint.trim().is_empty() {
        geom_idx = child_schemas.iter().position(|cs| cstr_opt(cs.name) == geom_col_hint.trim());
        if geom_idx.is_none() {
            return Err(savvy::Error::new(format!("Geometry column '{}' not found in Arrow schema", geom_col_hint.trim())));
        }
    }
    if geom_idx.is_none() {
        for (i, cs) in child_schemas.iter().enumerate() {
            let md = decode_arrow_metadata(cs.metadata);
            if let Some(ext) = md.get("ARROW:extension:name")
                && (ext.starts_with("geoarrow.") || ext == "ogc.wkb")
            {
                geom_idx = Some(i);
                break;
            }
        }
    }
    if geom_idx.is_none() {
        for cand in ["geometry", "geom", "wkb_geometry", "wkt_geometry", "Shape"] {
            if let Some(i) = child_schemas.iter().position(|cs| cstr_opt(cs.name) == cand) {
                geom_idx = Some(i);
                break;
            }
        }
    }

    let mut geom_plan: Option<PlannedGeomCol> = None;
    if let Some(gi) = geom_idx {
        let gs = child_schemas[gi];
        let gfmt = cstr_opt(gs.format);
        let gmd = decode_arrow_metadata(gs.metadata);
        let ext_name = gmd.get("ARROW:extension:name").map_or("", String::as_str);
        let ext_crs = gmd.get("ARROW:extension:metadata").and_then(|m| extract_crs_from_geoarrow_meta(m));

        let g_nch = gs.n_children.max(0) as usize;
        let g_child_fmts: Vec<String> = (0..g_nch).map(|k| unsafe { cstr_opt((**gs.children.add(k)).format) }).collect();

        let decoder = match (ext_name, gfmt.as_str()) {
            ("geoarrow.wkt", "u" | "U" | "vu") => GeomDecoder::Wkt,
            ("geoarrow.wkb" | "ogc.wkb", "z" | "Z" | "vz") => GeomDecoder::Wkb,
            ("geoarrow.point", "+s") => {
                let mut x_i = None;
                let mut y_i = None;
                let mut z_i = None;
                let mut m_i = None;
                for k in 0..g_nch {
                    let nm = unsafe { cstr_opt((**gs.children.add(k)).name) };
                    match nm.as_str() {
                        "x" => x_i = Some(k),
                        "y" => y_i = Some(k),
                        "z" => z_i = Some(k),
                        "m" => m_i = Some(k),
                        _ => {}
                    }
                }
                match (x_i, y_i) {
                    (Some(xi), Some(yi)) => GeomDecoder::PointStruct { x_idx: xi, y_idx: yi, z_idx: z_i, m_idx: m_i },
                    _ => {
                        return Err(savvy::Error::new("geoarrow.point struct schema lacks 'x' and 'y' child fields"));
                    }
                }
            }
            ("geoarrow.point", fmt_w) if fmt_w.starts_with("+w:") => {
                let dim = fmt_w[3..].parse::<usize>().unwrap_or(0);
                if !(2..=4).contains(&dim) || g_nch != 1 {
                    return Err(savvy::Error::new(format!("Unsupported geoarrow.point fixed-size list format '{fmt_w}'")));
                }
                let child_nm = unsafe { cstr_opt((**gs.children).name) }.to_ascii_lowercase();
                let (has_z, has_m) = match (dim, child_nm.as_str()) {
                    (2, _) => (false, false),
                    (3, "xym") => (false, true),
                    (3, _) => (true, false),
                    (4, _) => (true, true),
                    _ => (false, false),
                };
                GeomDecoder::PointFixedList { dim, has_z, has_m }
            }
            (ext, _) if ext.starts_with("geoarrow.") => {
                return Err(savvy::Error::new(format!(
                    "Unsupported native GeoArrow encoding '{ext}' (format '{gfmt}'); cast geometry to WKB (`geoarrow.wkb`) first"
                )));
            }
            ("", "z" | "Z" | "vz") => GeomDecoder::Wkb,
            ("", "u" | "U" | "vu") => GeomDecoder::Wkt,
            _ => {
                return Err(savvy::Error::new(format!("Unsupported geometry column format '{gfmt}'")));
            }
        };
        geom_plan = Some(PlannedGeomCol { child_idx: gi, fmt: gfmt, child_fmts: g_child_fmts, decoder, ext_crs });
    }

    let lname = if layer_name.trim().is_empty() { "arrow" } else { layer_name.trim() };
    let mut layer = Layer::new(lname);

    // CRS resolution: explicit `crs_override` (e.g. from GeoParquet `"geo"` metadata) wins over column `geoarrow.*`
    if crs_override == "__TERRIO_NULL_CRS__" {
        layer.crs = None;
    } else if !crs_override.trim().is_empty() {
        let srs = SpatialRef::parse_literal(crs_override.trim()).map_err(to_err)?;
        srs.apply_to_layer(&mut layer);
    } else if let Some(PlannedGeomCol { ext_crs: Some(ref srs), .. }) = geom_plan {
        srs.apply_to_layer(&mut layer);
    }

    let mut attr_plans = Vec::new();
    let mut dropped_cols = Vec::new();
    let mut seen_attr_names = BTreeSet::new();

    for (i, cs) in child_schemas.iter().enumerate() {
        if geom_idx == Some(i) {
            continue;
        }
        let col_name = cstr_opt(cs.name);
        if drop_set.contains(&col_name) {
            continue;
        }
        let fmt = cstr_opt(cs.format);
        let md = decode_arrow_metadata(cs.metadata);
        let ext = md.get("ARROW:extension:name").map_or("", String::as_str);

        if !cs.dictionary.is_null() {
            let dict_s = unsafe { &*cs.dictionary };
            let val_fmt = cstr_opt(dict_s.format);
            let val_md = decode_arrow_metadata(dict_s.metadata);
            let val_ext = val_md.get("ARROW:extension:name").map_or(ext, String::as_str);
            if let Some((dec, ftype)) = parse_attr_format(&val_fmt, val_ext) {
                if !seen_attr_names.insert(col_name.clone()) {
                    return Err(savvy::Error::new(format!("Duplicate attribute column name '{col_name}' in Arrow stream")));
                }
                layer.add_field(FieldDef::new(&col_name, ftype));
                attr_plans.push(PlannedAttrCol { child_idx: i, is_dict: true, idx_fmt: fmt, decoder: dec });
                continue;
            }
        } else if let Some((dec, ftype)) = parse_attr_format(&fmt, ext) {
            if !seen_attr_names.insert(col_name.clone()) {
                return Err(savvy::Error::new(format!("Duplicate attribute column name '{col_name}' in Arrow stream")));
            }
            layer.add_field(FieldDef::new(&col_name, ftype));
            attr_plans.push(PlannedAttrCol { child_idx: i, is_dict: false, idx_fmt: String::new(), decoder: dec });
            continue;
        }

        if strict_unsupported {
            return Err(savvy::Error::new(format!(
                "Unsupported Arrow column '{}' (format '{}'); set `unsupported = \"warn\"` to drop nested columns",
                col_name, fmt
            )));
        }
        dropped_cols.push(format!("{col_name} ({fmt})"));
    }

    let get_next_fn = stream.0.get_next.ok_or_else(|| savvy::Error::new("ArrowArrayStream has NULL get_next callback"))?;

    let mut fid_counter = 1u64;
    loop {
        let mut raw_batch = ArrowArray::default();
        let rc_b = unsafe { get_next_fn(&raw mut stream.0, &raw mut raw_batch) };
        if rc_b != 0 {
            let err_msg = stream
                .0
                .get_last_error
                .map(|f| cstr_opt(unsafe { f(&raw mut stream.0) }))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("errno {rc_b}"));
            return Err(savvy::Error::new(format!("ArrowArrayStream::get_next failed: {err_msg}")));
        }
        // EOS per Arrow C Stream spec: `release == None` (zero-row batches with non-null release are legal mid-stream!)
        if raw_batch.release.is_none() {
            break;
        }
        let batch_guard = ArrayGuard(raw_batch);
        let n_rows = batch_guard.0.length.max(0) as usize;
        if n_rows == 0 {
            continue;
        }

        for r in 0..n_rows {
            if !unsafe { array_is_valid(&batch_guard.0, r) } {
                continue;
            }
            let parent_logical = (batch_guard.0.offset as usize) + r;

            let geom_opt = if let Some(ref gp) = geom_plan {
                let g_arr = unsafe { &**batch_guard.0.children.add(gp.child_idx) };
                unsafe { decode_geom_cell(g_arr, &gp.fmt, &gp.child_fmts, &gp.decoder, parent_logical) }.map_err(savvy::Error::new)?
            } else {
                None
            };

            if let Some(flt) = filter_opt {
                match &geom_opt {
                    Some(g) if bbox_intersects(g, flt) => {}
                    _ => continue,
                }
            }

            let mut attrs = Vec::with_capacity(attr_plans.len());
            for plan in &attr_plans {
                let col_arr = unsafe { &**batch_guard.0.children.add(plan.child_idx) };
                let fv = if plan.is_dict {
                    match unsafe { read_dict_index(col_arr, &plan.idx_fmt, parent_logical) }.map_err(savvy::Error::new)? {
                        Some(dict_idx) => {
                            if col_arr.dictionary.is_null() {
                                return Err(savvy::Error::new("NULL dictionary array pointer"));
                            }
                            let dict_arr = unsafe { &*col_arr.dictionary };
                            if dict_idx >= (dict_arr.length.max(0) as usize) {
                                return Err(savvy::Error::new("Dictionary index out of bounds"));
                            }
                            unsafe { decode_attr_cell(dict_arr, &plan.decoder, dict_idx) }.map_err(savvy::Error::new)?
                        }
                        None => FieldValue::Null,
                    }
                } else {
                    unsafe { decode_attr_cell(col_arr, &plan.decoder, parent_logical) }.map_err(savvy::Error::new)?
                };
                attrs.push(fv);
            }

            layer.push(Feature { fid: fid_counter, geometry: geom_opt, attributes: attrs });
            fid_counter += 1;
        }
    }

    // Allocate and root the result list BEFORE converting `tv` or allocating `dropped_sxp`
    // so R GC cannot reclaim the external pointer mid-allocation.
    let mut out = OwnedListSexp::new(2, true)?;
    let tv = TrVect::from_layer(layer, VectorDriver::GeoJSON);
    let vect_sexp: Sexp = tv.try_into()?;
    out.set_name_and_value(0, "vect", vect_sexp)?;

    let mut dropped_sxp = OwnedStringSexp::new(dropped_cols.len())?;
    for (i, d) in dropped_cols.iter().enumerate() {
        dropped_sxp.set_elt(i, d)?;
    }
    out.set_name_and_value(1, "dropped_columns", dropped_sxp)?;
    Ok(out.into())
}

// ── GeoParquet v1.1.0 JSON Metadata Builder & Parser ─────────────────────────

#[allow(unreachable_patterns)]
fn visit_geometry_coords(g: &Geometry, has_m_out: &mut bool, f: &mut impl FnMut(&Coord)) {
    match g {
        Geometry::Point(c) => f(c),
        Geometry::LineString(cs) | Geometry::MultiPoint(cs) => {
            for c in cs {
                f(c);
            }
        }
        Geometry::Polygon { exterior, interiors } => {
            for c in exterior.coords() {
                f(c);
            }
            for ring in interiors {
                for c in ring.coords() {
                    f(c);
                }
            }
        }
        Geometry::MultiLineString(lines) => {
            for line in lines {
                for c in line {
                    f(c);
                }
            }
        }
        Geometry::MultiPolygon(polys) => {
            for (ext, ints) in polys {
                for c in ext.coords() {
                    f(c);
                }
                for ring in ints {
                    for c in ring.coords() {
                        f(c);
                    }
                }
            }
        }
        Geometry::GeometryCollection(items) => {
            for item in items {
                visit_geometry_coords(item, has_m_out, f);
            }
        }
        // Fallback for OGC SQL/MM curved variants added after terrio 0.13.1: inspect ISO WKB type header
        _ => {
            let wkb = g.to_wkb();
            if wkb.len() >= 5 {
                let code = if wkb[0] == 1 {
                    u32::from_le_bytes([wkb[1], wkb[2], wkb[3], wkb[4]])
                } else {
                    u32::from_be_bytes([wkb[1], wkb[2], wkb[3], wkb[4]])
                };
                if (2000..4000).contains(&code) || (code & 0x4000_0000) != 0 {
                    *has_m_out = true;
                }
            }
        }
    }
}

#[savvy]
pub fn tr_vect_choose_geom_col_impl(v: &TrVect) -> savvy::Result<Sexp> {
    let l = v.active_layer()?;
    let chosen = choose_geom_col_name(l);
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &chosen)?;
    Ok(out.into())
}

// Build compliant GeoParquet v1.1.0 `"geo"` JSON metadata string.
#[savvy]
pub fn tr_geoparquet_meta_build_impl(v: &TrVect, geom_col: &str, bbox_col: &str) -> savvy::Result<Sexp> {
    let layer = v.active_layer()?;
    let mut gtypes = BTreeSet::new();
    let mut any_z = false;
    let mut min_z = f64::INFINITY;
    let mut max_z = f64::NEG_INFINITY;

    for feat in &layer.features {
        if let Some(g) = &feat.geometry {
            let mut feat_has_m = false;
            let mut curved_has_m = false;
            visit_geometry_coords(g, &mut curved_has_m, &mut |c| {
                if c.m.is_some() {
                    feat_has_m = true;
                }
                if let Some(zv) = c.z
                    && zv.is_finite()
                {
                    min_z = min_z.min(zv);
                    max_z = max_z.max(zv);
                }
            });
            feat_has_m |= curved_has_m;
            if feat_has_m {
                return Err(savvy::Error::new(
                    "GeoParquet 1.1 does not support measured (M/ZM) WKB geometries; drop M ordinates or export via `tr_arrow_stream()`",
                ));
            }
            let base = g.geom_type().as_str();
            let has_z = terrio::vector::geometry_has_z(g);
            if has_z {
                any_z = true;
                gtypes.insert(format!("{base} Z"));
            } else {
                gtypes.insert(base.to_string());
            }
        }
    }
    let gtypes_vec: Vec<String> = gtypes.into_iter().collect();

    let srs = SpatialRef::from_layer(layer);
    let crs_val: Value = if srs.is_unknown() {
        Value::Null
    } else if let Ok(pj_str) = srs.to_projjson() {
        serde_json::from_str(&pj_str).unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let mut col_obj = serde_json::Map::new();
    col_obj.insert("encoding".to_string(), json!("WKB"));
    col_obj.insert("geometry_types".to_string(), json!(gtypes_vec));
    col_obj.insert("crs".to_string(), crs_val);

    if let Some((min_x, min_y, max_x, max_y)) = terrio::vector::layer_extent(layer) {
        if any_z {
            if min_z <= max_z && min_z.is_finite() && max_z.is_finite() {
                col_obj.insert("bbox".to_string(), json!([min_x, min_y, min_z, max_x, max_y, max_z]));
            }
        } else {
            col_obj.insert("bbox".to_string(), json!([min_x, min_y, max_x, max_y]));
        }
    }
    if !bbox_col.trim().is_empty() {
        let bc = bbox_col.trim();
        col_obj.insert(
            "covering".to_string(),
            json!({
                "bbox": {
                    "xmin": [bc, "xmin"],
                    "ymin": [bc, "ymin"],
                    "xmax": [bc, "xmax"],
                    "ymax": [bc, "ymax"]
                }
            }),
        );
    }

    let mut columns = serde_json::Map::new();
    columns.insert(geom_col.to_string(), Value::Object(col_obj));

    let root = json!({
        "version": "1.1.0",
        "primary_column": geom_col,
        "columns": Value::Object(columns)
    });
    let json_str = serde_json::to_string(&root).map_err(to_err)?;
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &json_str)?;
    Ok(out.into())
}

// Parse GeoParquet 1.0/1.1 `"geo"` JSON metadata string.
#[savvy]
pub fn tr_geoparquet_meta_parse_impl(geo_json: &str) -> savvy::Result<Sexp> {
    let val: Value =
        serde_json::from_str(geo_json).map_err(|e| savvy::Error::new(format!("Malformed GeoParquet 'geo' JSON metadata: {e}")))?;
    let primary = val.get("primary_column").and_then(Value::as_str).unwrap_or("geometry").to_string();

    let mut crs_override = String::new();
    let mut bbox_col = String::new();
    let mut encoding = "WKB".to_string();

    if let Some(col_meta) = val.get("columns").and_then(|c| c.get(&primary)) {
        if let Some(enc) = col_meta.get("encoding").and_then(Value::as_str) {
            encoding = enc.to_string();
        }
        match col_meta.get("crs") {
            // GeoParquet spec: omitted `crs` key defaults to OGC:CRS84
            None => {
                crs_override = "OGC:CRS84".to_string();
            }
            // Explicit `"crs": null` means unknown / engineering CRS
            Some(Value::Null) => {
                crs_override = "__TERRIO_NULL_CRS__".to_string();
            }
            Some(Value::String(s)) => {
                crs_override.clone_from(s);
            }
            Some(obj) => {
                crs_override = obj.to_string();
            }
        }
        if let Some(cov_bbox) = col_meta.get("covering").and_then(|c| c.get("bbox")).and_then(|b| b.get("xmin")).and_then(Value::as_array)
            && cov_bbox.len() == 2
            && let Some(root_col) = cov_bbox[0].as_str()
        {
            bbox_col = root_col.to_string();
        }
    }

    let mut out = OwnedListSexp::new(4, true)?;
    let mut p_sxp = OwnedStringSexp::new(1)?;
    p_sxp.set_elt(0, &primary)?;
    let mut c_sxp = OwnedStringSexp::new(1)?;
    c_sxp.set_elt(0, &crs_override)?;
    let mut b_sxp = OwnedStringSexp::new(1)?;
    b_sxp.set_elt(0, &bbox_col)?;
    let mut e_sxp = OwnedStringSexp::new(1)?;
    e_sxp.set_elt(0, &encoding)?;

    out.set_name_and_value(0, "primary_column", p_sxp)?;
    out.set_name_and_value(1, "crs_override", c_sxp)?;
    out.set_name_and_value(2, "bbox_col", b_sxp)?;
    out.set_name_and_value(3, "encoding", e_sxp)?;
    Ok(out.into())
}

// ── RFC 4648 Base64 Encoder (`tr_data_uri`) ──────────────────────────────────

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[savvy]
pub fn tr_base64_encode_impl(raw: RawSexp) -> savvy::Result<Sexp> {
    let input = raw.as_slice();
    let out_len = input.len().div_ceil(3) * 4;
    let mut buf = Vec::with_capacity(out_len);

    let mut i = 0usize;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        buf.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[(n & 0x3F) as usize]);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        buf.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize]);
        buf.push(b'=');
        buf.push(b'=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        buf.push(B64_ALPHABET[((n >> 18) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[((n >> 12) & 0x3F) as usize]);
        buf.push(B64_ALPHABET[((n >> 6) & 0x3F) as usize]);
        buf.push(b'=');
    }

    // SAFETY: `B64_ALPHABET` and `'='` are strictly ASCII.
    let encoded = unsafe { String::from_utf8_unchecked(buf) };
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &encoded)?;
    Ok(out.into())
}

// Compute a strong full-payload 128-bit dual FNV-1a HTTP ETag validator (`"<len_hex>-<h1>-<h2>"`).
#[savvy]
pub fn tr_etag_validator_impl(raw: RawSexp) -> savvy::Result<Sexp> {
    let bytes = raw.as_slice();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for (idx, &b) in bytes.iter().enumerate() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add((idx as u64) & 0xFF);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let tag = format!("\"{:x}-{h1:016x}-{h2:016x}\"", bytes.len());
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &tag)?;
    Ok(out.into())
}
