// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Zero-TLS caller-driven HTTP/cloud Range cache (`SparseFile` & `SparseObjects`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use savvy::{OwnedListSexp, OwnedRealSexp, OwnedStringSexp, RawSexp, Sexp, savvy};
use terrio::sparse::{ObjectRange, SparseFile, SparseObjects};

const MAX_EXACT_F64_BYTES: f64 = 9_007_199_254_740_991.0; // 2^53 - 1

#[savvy]
pub struct TrSparse {
    pub(crate) inner: SparseFile,
    pending_lengths: Mutex<HashMap<u64, u64>>,
}

#[savvy]
impl TrSparse {
    pub fn new(len_bytes: f64, block_size: f64) -> savvy::Result<Self> {
        if !len_bytes.is_finite() || len_bytes < 0.0 || len_bytes.fract() != 0.0 || len_bytes > MAX_EXACT_F64_BYTES {
            return Err(savvy::Error::new("SparseFile length must be a non-negative integral byte count (<= 2^53 - 1)"));
        }
        let len = len_bytes as u64;
        let inner = if block_size.is_finite() && block_size >= 1024.0 {
            if block_size.fract() != 0.0 || block_size > MAX_EXACT_F64_BYTES {
                return Err(savvy::Error::new("SparseFile block_size must be a positive integral byte count"));
            }
            SparseFile::with_block_size(len, block_size as u64)
        } else {
            SparseFile::new(len)
        };
        Ok(Self { inner, pending_lengths: Mutex::new(HashMap::new()) })
    }

    pub fn len_bytes(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedRealSexp::new(1)?;
        out.set_elt(0, self.inner.len() as f64)?;
        Ok(out.into())
    }

    pub fn has_missing(&self) -> savvy::Result<Sexp> {
        let mut out = savvy::OwnedLogicalSexp::new(1)?;
        out.set_elt(0, self.inner.has_missing())?;
        Ok(out.into())
    }

    // Pop coalesced `(offset, length)` byte ranges requested by the last read attempt.
    pub fn missing_ranges(&self) -> savvy::Result<Sexp> {
        let ranges = self.inner.missing();
        let n = ranges.len();
        let mut offsets = OwnedRealSexp::new(n)?;
        let mut lengths = OwnedRealSexp::new(n)?;
        let mut guard = self.pending_lengths.lock().map_err(|_| savvy::Error::new("Poisoned TrSparse pending lock"))?;
        for (i, (off, len)) in ranges.into_iter().enumerate() {
            guard.insert(off, len);
            offsets.set_elt(i, off as f64)?;
            lengths.set_elt(i, len as f64)?;
        }
        drop(guard);
        let mut out = OwnedListSexp::new(2, true)?;
        out.set_name_and_value(0, "offset", offsets)?;
        out.set_name_and_value(1, "length", lengths)?;
        Ok(out.into())
    }

    // Insert fetched bytes starting at 0-based `offset`, rejecting incomplete short fetches.
    pub fn insert(&self, offset: f64, data: RawSexp) -> savvy::Result<()> {
        if !offset.is_finite() || offset < 0.0 || offset.fract() != 0.0 || offset > MAX_EXACT_F64_BYTES {
            return Err(savvy::Error::new("Byte offset must be a non-negative integer"));
        }
        let off = offset as u64;
        let expected_opt = self.pending_lengths.lock().map_err(|_| savvy::Error::new("Poisoned TrSparse pending lock"))?.remove(&off);
        let got = data.len() as u64;
        if let Some(req_len) = expected_opt
            && got < req_len
        {
            return Err(savvy::Error::new(format!("Incomplete byte-range fetch at offset {off}: expected {req_len} bytes, got {got}")));
        }
        self.inner.insert(off, data.as_slice());
        Ok(())
    }

    // Return `list(bytes_fetched = ..., num_requests = ...)`.
    pub fn stats(&self) -> savvy::Result<Sexp> {
        let (bytes, reqs) = self.inner.fetched();
        let mut out = OwnedListSexp::new(2, true)?;
        let mut b = OwnedRealSexp::new(1)?;
        b.set_elt(0, bytes as f64)?;
        let mut r = OwnedRealSexp::new(1)?;
        r.set_elt(0, reqs as f64)?;
        out.set_name_and_value(0, "bytes_fetched", b)?;
        out.set_name_and_value(1, "num_requests", r)?;
        Ok(out.into())
    }

    pub fn trim(&self, max_bytes: f64) -> savvy::Result<()> {
        if max_bytes.is_finite() && max_bytes >= 0.0 {
            self.inner.trim(max_bytes as u64);
        }
        Ok(())
    }
}

#[savvy]
pub struct TrSparseObjects {
    pub(crate) inner: Arc<SparseObjects>,
}

#[savvy]
impl TrSparseObjects {
    pub fn new() -> savvy::Result<Self> {
        Ok(Self { inner: Arc::new(SparseObjects::new()) })
    }

    pub fn has_missing(&self) -> savvy::Result<Sexp> {
        let mut out = savvy::OwnedLogicalSexp::new(1)?;
        out.set_elt(0, self.inner.has_missing())?;
        Ok(out.into())
    }

    pub fn missing_requests(&self) -> savvy::Result<Sexp> {
        let reqs = self.inner.missing();
        let n = reqs.len();
        let mut keys = OwnedStringSexp::new(n)?;
        let mut kinds = OwnedStringSexp::new(n)?;
        let mut offsets = OwnedRealSexp::new(n)?;
        let mut lengths = OwnedRealSexp::new(n)?;
        for (i, (k, range)) in reqs.into_iter().enumerate() {
            keys.set_elt(i, &k)?;
            match range {
                ObjectRange::Whole => {
                    kinds.set_elt(i, "whole")?;
                    offsets.set_elt(i, 0.0)?;
                    lengths.set_elt(i, -1.0)?;
                }
                ObjectRange::At(off, len) => {
                    kinds.set_elt(i, "at")?;
                    offsets.set_elt(i, off as f64)?;
                    lengths.set_elt(i, len as f64)?;
                }
                ObjectRange::Suffix(len) => {
                    kinds.set_elt(i, "suffix")?;
                    offsets.set_elt(i, 0.0)?;
                    lengths.set_elt(i, len as f64)?;
                }
            }
        }
        let mut out = OwnedListSexp::new(4, true)?;
        out.set_name_and_value(0, "key", keys)?;
        out.set_name_and_value(1, "kind", kinds)?;
        out.set_name_and_value(2, "offset", offsets)?;
        out.set_name_and_value(3, "length", lengths)?;
        Ok(out.into())
    }

    pub fn insert(&self, key: &str, kind: &str, offset: f64, length: f64, data: RawSexp) -> savvy::Result<()> {
        let range = parse_obj_range(kind, offset, length)?;
        self.inner.insert(key, range, Some(data.as_slice().to_vec()));
        Ok(())
    }

    pub fn insert_missing(&self, key: &str, kind: &str, offset: f64, length: f64) -> savvy::Result<()> {
        let range = parse_obj_range(kind, offset, length)?;
        self.inner.insert(key, range, None);
        Ok(())
    }
}

fn parse_obj_range(kind: &str, offset: f64, length: f64) -> savvy::Result<ObjectRange> {
    match kind {
        "whole" => Ok(ObjectRange::Whole),
        "at" => Ok(ObjectRange::At(offset.max(0.0) as u64, length.max(0.0) as u64)),
        "suffix" => Ok(ObjectRange::Suffix(length.max(0.0) as u64)),
        _ => Err(savvy::Error::new(format!("Unknown ObjectRange kind: '{kind}'"))),
    }
}
