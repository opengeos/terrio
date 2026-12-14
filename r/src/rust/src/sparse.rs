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
        let len = checked_u64(len_bytes, "SparseFile length")?;
        let inner = if block_size == 0.0 {
            SparseFile::new(len)
        } else {
            let blk = checked_u64(block_size, "SparseFile block_size")?;
            if blk < 1024 {
                return Err(savvy::Error::new("SparseFile block_size must be 0 (default) or an integer >= 1024"));
            }
            SparseFile::with_block_size(len, blk)
        };
        Ok(Self { inner, pending_lengths: Mutex::new(HashMap::new()) })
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
        let off = checked_u64(offset, "Byte offset")?;
        let got = data.len() as u64;
        {
            let mut guard = self.pending_lengths.lock().map_err(|_| savvy::Error::new("Poisoned TrSparse pending lock"))?;
            if let Some(req_len) = guard.get(&off).copied()
                && got < req_len
            {
                return Err(savvy::Error::new(format!("Incomplete byte-range fetch at offset {off}: expected {req_len} bytes, got {got}")));
            }
            guard.remove(&off);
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

fn checked_u64(val: f64, label: &str) -> savvy::Result<u64> {
    if !val.is_finite() || val < 0.0 || val.fract() != 0.0 || val > MAX_EXACT_F64_BYTES {
        return Err(savvy::Error::new(format!("{label} must be a non-negative integral byte count (<= 2^53 - 1)")));
    }
    Ok(val as u64)
}

fn parse_obj_range(kind: &str, offset: f64, length: f64) -> savvy::Result<ObjectRange> {
    match kind {
        "whole" => Ok(ObjectRange::Whole),
        "at" => Ok(ObjectRange::At(checked_u64(offset, "ObjectRange offset")?, checked_u64(length, "ObjectRange length")?)),
        "suffix" => Ok(ObjectRange::Suffix(checked_u64(length, "ObjectRange suffix length")?)),
        _ => Err(savvy::Error::new(format!("Unknown ObjectRange kind: '{kind}'"))),
    }
}
