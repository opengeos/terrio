// SPDX-FileCopyrightText: Copyright (c) 1999, Intergraph Corporation
// SPDX-FileCopyrightText: Copyright (c) 2007-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     frmts/hfa/hfaband.cpp
//     frmts/hfa/hfadataset.cpp
//     frmts/hfa/hfaopen.cpp

//! ERDAS Imagine (`.img`, HFA) rasters: lazy node-tree inspection, on-demand block reads
//! (uncompressed or run-length compressed, internal or `.ige` external spill files), internal and
//! sidecar (`.rrd`, `.aux`, `.ovr`) overviews, per-band nodata, descriptor tables (`Edsc_Table`
//! color tables and raster attribute tables), map info / polynomial geotransforms, and the ESRI
//! PE string (`ProjectionX`) that GDAL writes for the CRS.

use super::common;
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::{
    BandMetadata, Error, LazyRaster, RasterAttributeTable, RasterDataset, RatColumn, RatFieldType, RatFieldUsage, RatLinearBinning,
    RatTableType, RatValue, Result, Window,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wbraster::raster::RasterData;
use wbraster::{CrsInfo, DataType};

const MAGIC: &[u8; 15] = b"EHFA_HEADER_TAG";
const NODE_HEADER_LEN: usize = 120;
const MAX_SIBLING_NODES: usize = 100_000;
const MAX_METADATA_NODE_BYTES: usize = 1 << 20;
const MAX_PATH_DEPTH: usize = 32;

#[cfg(test)]
thread_local! {
    /// Bytes read from HFA data/spill files on this thread, for tests.
    pub(crate) static HFA_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Raster blocks decoded by this thread, for tests.
    pub(crate) static HFA_BLOCKS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn bad(msg: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("Imagine: {msg}"))
}

/// Random-access byte source for an HFA `.img`, `.rrd`, `.aux`, or `.ige` file.
enum RawBackend {
    File { file: Mutex<std::fs::File>, len: u64 },
    Bytes(Arc<[u8]>),
}

impl RawBackend {
    fn open_file(path: &Path) -> Result<Arc<Self>> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Arc::new(Self::File { file: Mutex::new(file), len }))
    }

    fn from_bytes(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self::Bytes(Arc::from(bytes)))
    }

    fn len(&self) -> u64 {
        match self {
            Self::File { len, .. } => *len,
            Self::Bytes(b) => b.len() as u64,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset.checked_add(buf.len() as u64).ok_or_else(|| bad("truncated"))?;
        if end > self.len() {
            return Err(bad("truncated"));
        }
        match self {
            Self::Bytes(b) => {
                let start = usize::try_from(offset).map_err(|_| bad("truncated"))?;
                let stop = start.checked_add(buf.len()).ok_or_else(|| bad("truncated"))?;
                buf.copy_from_slice(b.get(start..stop).ok_or_else(|| bad("truncated"))?);
            }
            Self::File { file, .. } => {
                let mut f = file.lock().map_err(|_| bad("file handle lock poisoned"))?;
                f.seek(SeekFrom::Start(offset))?;
                f.read_exact(buf)?;
            }
        }
        #[cfg(test)]
        HFA_BYTES_READ.with(|c| c.set(c.get().saturating_add(buf.len() as u64)));
        Ok(())
    }

    fn read_vec(&self, offset: u64, len: usize, what: &str) -> Result<Vec<u8>> {
        let end = offset.checked_add(len as u64).ok_or_else(|| bad("truncated"))?;
        if end > self.len() {
            return Err(bad("truncated"));
        }
        fallible::check_usable(Some(len), || format!("Imagine: {what} ({len} bytes)")).map_err(Error::ResourceLimit)?;
        let mut buf = Vec::new();
        fallible::reserve(&mut buf, len, what)?;
        buf.resize(len, 0);
        self.read_at(offset, &mut buf)?;
        Ok(buf)
    }

    fn u32_at(&self, offset: u64) -> Result<u32> {
        let mut b = [0u8; 4];
        self.read_at(offset, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn root_node(&self) -> Result<Node> {
        let mut magic = [0u8; 15];
        self.read_at(0, &mut magic).map_err(|_| bad("not an Imagine file"))?;
        if &magic != MAGIC {
            return Err(bad("not an Imagine file"));
        }
        let header = u64::from(self.u32_at(16)?);
        let root_off = self.u32_at(header.checked_add(8).ok_or_else(|| bad("truncated"))?)?;
        self.node(root_off)
    }

    fn node(&self, at: u32) -> Result<Node> {
        let mut b = [0u8; NODE_HEADER_LEN];
        self.read_at(u64::from(at), &mut b)?;
        let u32_of = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Ok(Node {
            next: u32_of(0),
            child: u32_of(12),
            data: u32_of(16),
            data_size: u32_of(20),
            name: c_string(&b[24..88]),
            kind: c_string(&b[88..120]),
        })
    }

    /// The children of a node, in tree order, guarding against pointer cycles.
    fn children(&self, n: &Node) -> Result<Vec<Node>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut at = n.child;
        while at != 0 && out.len() < MAX_SIBLING_NODES && seen.insert(at) {
            let c = self.node(at)?;
            at = c.next;
            out.push(c);
        }
        Ok(out)
    }

    /// Resolves a colon-delimited HFA node path (`:Layer_1:_ss_2_`) from `root`.
    fn find_by_path(&self, root: &Node, path: &str) -> Result<Option<Node>> {
        let parts: Vec<&str> = path.split(':').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() || parts.len() > MAX_PATH_DEPTH {
            return Ok(None);
        }
        let mut cur = root.clone();
        for part in parts {
            let children = self.children(&cur)?;
            let next =
                children.iter().find(|c| c.name == part).or_else(|| children.iter().find(|c| c.name.eq_ignore_ascii_case(part))).cloned();
            let Some(found) = next else { return Ok(None) };
            cur = found;
        }
        Ok(Some(cur))
    }
}

fn c_string(s: &[u8]) -> String {
    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).into_owned()
}

/// A node of the HFA tree.
#[derive(Debug, Clone)]
struct Node {
    next: u32,
    child: u32,
    data: u32,
    data_size: u32,
    name: String,
    kind: String,
}

/// Whether the bytes start with the Imagine header tag.
pub(crate) fn is_hfa_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Whether the file is an Imagine file.
pub(crate) fn is_hfa(path: &Path) -> bool {
    let mut b = [0u8; 15];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && &b == MAGIC
}

/// Every pixel type defined by ERDAS Imagine (`EPT_*` in GDAL 3.13.3 `frmts/hfa/hfa.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HfaPixelType {
    U1,
    U2,
    U4,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    F64,
    C64,
    C128,
}

impl HfaPixelType {
    fn from_ept(ept: u16) -> Result<Self> {
        Ok(match ept {
            0 => Self::U1,
            1 => Self::U2,
            2 => Self::U4,
            3 => Self::U8,
            4 => Self::I8,
            5 => Self::U16,
            6 => Self::I16,
            7 => Self::U32,
            8 => Self::I32,
            9 => Self::F32,
            10 => Self::F64,
            11 => Self::C64,
            12 => Self::C128,
            t => return Err(Error::Unsupported(format!("Imagine pixel type {t} is not supported"))),
        })
    }

    fn data_type(self) -> DataType {
        match self {
            Self::U1 | Self::U2 | Self::U4 | Self::U8 => DataType::U8,
            Self::I8 => DataType::I8,
            Self::U16 => DataType::U16,
            Self::I16 => DataType::I16,
            Self::U32 => DataType::U32,
            Self::I32 => DataType::I32,
            Self::F32 | Self::C64 => DataType::F32,
            Self::F64 | Self::C128 => DataType::F64,
        }
    }

    fn is_complex(self) -> bool {
        matches!(self, Self::C64 | Self::C128)
    }

    fn sample_bits(self) -> Option<u16> {
        match self {
            Self::U1 => Some(1),
            Self::U2 => Some(2),
            Self::U4 => Some(4),
            _ => None,
        }
    }

    fn bits_per_pixel(self) -> usize {
        match self {
            Self::U1 => 1,
            Self::U2 => 2,
            Self::U4 => 4,
            Self::U8 | Self::I8 => 8,
            Self::U16 | Self::I16 => 16,
            Self::U32 | Self::I32 | Self::F32 => 32,
            Self::F64 | Self::C64 => 64,
            Self::C128 => 128,
        }
    }

    fn supports_rle(self) -> bool {
        !matches!(self, Self::F64 | Self::C64 | Self::C128)
    }

    /// Fill value for unallocated blocks of unsigned 1-, 2-, 4- or 8-bit layers, matching GDAL
    /// 3.13.3 `frmts/hfa/hfaband.cpp` (`NullBlock` packs the fill into the stored sub-byte width).
    fn unallocated_u8_fill(self, fill: f64) -> u8 {
        match self {
            Self::U1 => u8::from(fill != 0.0),
            Self::U2 => {
                if fill == 0.0 {
                    0
                } else if fill == 1.0 {
                    1
                } else if fill == 2.0 {
                    2
                } else {
                    3
                }
            }
            Self::U4 => fill.clamp(0.0, 15.0) as u8,
            _ => fill.clamp(0.0, 255.0) as u8,
        }
    }

    /// Expected byte length of one uncompressed block of `block_len` pixels.
    fn uncompressed_block_bytes(self, block_len: usize) -> Result<usize> {
        let bits = self.bits_per_pixel();
        if bits < 8 {
            block_len.checked_mul(bits).map(|b| b.div_ceil(8)).ok_or_else(|| bad("block size overflow"))
        } else {
            block_len.checked_mul(bits / 8).ok_or_else(|| bad("block size overflow"))
        }
    }
}

/// Reads the `i`-th packed value of `bits` bits (1, 2 and 4 bits least significant first, 16 and
/// 32 bits big-endian), as HFA uncompressed sub-byte blocks and run-length compressed blocks store
/// them (GDAL 3.13.3 `hfaband.cpp`).
#[inline]
fn packed(src: &[u8], i: usize, bits: usize) -> u32 {
    let byte = |k: usize| *src.get(k).unwrap_or(&0) as u32;
    match bits {
        0 => 0,
        1 => (byte(i >> 3) >> (i & 7)) & 1,
        2 => (byte(i >> 2) >> (2 * (i & 3))) & 3,
        4 => (byte(i >> 1) >> (4 * (i & 1))) & 0xf,
        8 => byte(i),
        16 => (byte(2 * i) << 8) | byte(2 * i + 1),
        _ => (byte(4 * i) << 24) | (byte(4 * i + 1) << 16) | (byte(4 * i + 2) << 8) | byte(4 * i + 3),
    }
}

/// The sub-rectangle `[r0..r1) x [c0..c1)` of a block of width `bw` that overlaps the requested
/// window. Blocks are decoded directly into the destination window through it, so clipped edge
/// pixels and pixels outside the window cost no memory.
struct ClipRect {
    bw: usize,
    r0: usize,
    r1: usize,
    c0: usize,
    c1: usize,
}

impl ClipRect {
    /// Calls `f(row, col)` for each pixel in `start..end` (block-linear indices) inside this rect.
    #[inline]
    fn each(&self, start: usize, end: usize, mut f: impl FnMut(usize, usize)) {
        if start >= end || self.bw == 0 || self.r0 >= self.r1 || self.c0 >= self.c1 {
            return;
        }
        let first_r = (start / self.bw).max(self.r0);
        let last_r = ((end - 1) / self.bw).min(self.r1 - 1);
        if first_r > last_r {
            return;
        }
        for r in first_r..=last_r {
            let row_start = r * self.bw;
            let c0 = start.saturating_sub(row_start).max(self.c0);
            let c1 = (end - row_start).min(self.c1);
            for c in c0..c1 {
                f(r, c);
            }
        }
    }
}

/// Byte length of `count` packed values of `bits` bits (0, 1, 2, 4, 8, 16, or 32).
fn packed_bytes(count: usize, bits: usize) -> Result<usize> {
    if bits == 0 || count == 0 {
        return Ok(0);
    }
    if bits < 8 {
        count.checked_mul(bits).map(|b| b.div_ceil(8)).ok_or_else(|| bad("truncated block"))
    } else {
        count.checked_mul(bits / 8).ok_or_else(|| bad("truncated block"))
    }
}

/// Decodes a run-length compressed block of `n` raw 32-bit unsigned bit-patterns, calling
/// `put(row, col, raw_u32)` for each pixel inside `clip`. Runs adding up to more than `n` values
/// are cut at the block's end, as GDAL 3.13.3 cuts them (it reads such a block, logging "Repeat
/// count too big" as a debug message only).
///
/// Reference: GDAL 3.13.3 `frmts/hfa/hfaband.cpp` (`UncompressBlock`). `min` is an unsigned 32-bit
/// base and values add modulo 2^32, so signed integers (`i8`, `i16`, `i32`), large `u32`, and
/// `f32` bit patterns all round-trip exactly.
fn uncompress_raw(src: &[u8], n: usize, clip: &ClipRect, mut put: impl FnMut(usize, usize, u32)) -> Result<()> {
    let u32_at = |k: usize| src.get(k..k + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("truncated block"));
    let min = u32_at(0)?;
    let runs = u32_at(4)? as i32;
    let data_offset = u32_at(8)? as usize;
    let bits = usize::from(*src.get(12).ok_or_else(|| bad("truncated block"))?);
    if !matches!(bits, 0 | 1 | 2 | 4 | 8 | 16 | 32) {
        return Err(bad(format!("unsupported compressed bit width {bits}")));
    }
    if runs == -1 {
        // GDAL 3.13.3 (`UncompressBlock`) reads reduced-precision packed values immediately after
        // the 13-byte header, ignoring `data_offset` (which may be 0), and requires the full
        // packed value span for all `n` pixels in the block.
        let need = packed_bytes(n, bits)?;
        let end = 13usize.checked_add(need).ok_or_else(|| bad("truncated block"))?;
        let values = src.get(13..end).ok_or_else(|| bad("truncated block"))?;
        let row_len = clip.bw;
        clip.each(0, n, |r, c| put(r, c, min.wrapping_add(packed(values, r * row_len + c, bits))));
        return Ok(());
    }
    if runs < 0 {
        return Err(bad(format!("invalid run count {runs}")));
    }
    let runs = runs as usize;
    let need = packed_bytes(runs, bits)?;
    let end = data_offset.checked_add(need).ok_or_else(|| bad("truncated block"))?;
    let values = src.get(data_offset..end).ok_or_else(|| bad("truncated block"))?;
    let mut c = 13usize;
    let mut done = 0usize;
    for r in 0..runs {
        if done >= n {
            break;
        }
        let b0 = usize::from(*src.get(c).ok_or_else(|| bad("truncated runs"))?);
        let extra = b0 >> 6;
        let mut count = b0 & 0x3f;
        for k in 1..=extra {
            count = (count << 8) | usize::from(*src.get(c + k).ok_or_else(|| bad("truncated runs"))?);
        }
        c += 1 + extra;
        let end = done.saturating_add(count).min(n);
        let v = min.wrapping_add(packed(values, r, bits));
        clip.each(done, end, |row, col| put(row, col, v));
        done = end;
    }
    clip.each(done, n, |row, col| put(row, col, min));
    Ok(())
}

/// How an HFA layer stores its blocks: internally via `Edms_State`, or in a `.ige` spill file via
/// `ImgExternalRaster` (`ExternalRasterDMS`).
enum BlockStorage {
    Internal {
        /// Byte offset of entry 0 in the `Edms_State` block table (`dms.data + 22`).
        table_offset: u64,
    },
    Spill {
        ige: Arc<RawBackend>,
        data_offset: u64,
        layer_stack_count: u32,
        layer_stack_index: u32,
        block_bytes: u64,
        /// Optional valid-block bitmap in `ige`: `(byte_offset, bytes_per_block_row)`.
        valid_flags: Option<(u64, usize)>,
    },
}

/// One 2-D band layer (either full-resolution `Eimg_Layer` or overview `Eimg_Layer_SubSample`).
struct HfaBandLayer {
    file: Arc<RawBackend>,
    cols: usize,
    rows: usize,
    bw: usize,
    bh: usize,
    across: usize,
    layer_type: u16,
    pixel_type: HfaPixelType,
    nodata: Option<f64>,
    storage: BlockStorage,
}

impl HfaBandLayer {
    fn block_len(&self) -> usize {
        self.bw * self.bh
    }

    /// Reads and decodes the intersection of this layer with `window` into `dst` (which must hold
    /// `window.width * window.height` elements of the layer's target type and be pre-filled with
    /// the band's unallocated-block fill value). For complex layers, `component` selects real (0)
    /// or imaginary (1).
    fn read_window_into(&self, window: Window, component: usize, dst: &mut TypedSlice<'_>, scratch: &mut Vec<u8>) -> Result<()> {
        if window.width == 0 || window.height == 0 {
            return Ok(());
        }
        let bx0 = window.x / self.bw;
        let bx1 = (window.x + window.width - 1) / self.bw;
        let by0 = window.y / self.bh;
        let by1 = (window.y + window.height - 1) / self.bh;
        let row_blocks = bx1 - bx0 + 1;
        let block_len = self.block_len();
        let expected_uncomp = self.pixel_type.uncompressed_block_bytes(block_len)?;

        match &self.storage {
            BlockStorage::Internal { table_offset } => {
                // Read the contiguous 14-byte Edms_State descriptors for each touched block row.
                let mut desc_row = vec![0u8; row_blocks * 14];
                for by in by0..=by1 {
                    let row_idx = by * self.across + bx0;
                    let desc_off = table_offset
                        .checked_add((row_idx as u64).checked_mul(14).ok_or_else(|| bad("block index overflow"))?)
                        .ok_or_else(|| bad("block index overflow"))?;
                    self.file.read_at(desc_off, &mut desc_row)?;
                    for (i, bx) in (bx0..=bx1).enumerate() {
                        let e = &desc_row[i * 14..(i + 1) * 14];
                        let offset = u64::from(u32::from_le_bytes([e[2], e[3], e[4], e[5]]));
                        let len = u32::from_le_bytes([e[6], e[7], e[8], e[9]]) as usize;
                        let valid = u16::from_le_bytes([e[10], e[11]]);
                        let compressed = u16::from_le_bytes([e[12], e[13]]);
                        if valid == 0 {
                            continue;
                        }
                        self.read_block_bytes(&self.file, offset, len, scratch)?;
                        #[cfg(test)]
                        HFA_BLOCKS_READ.with(|c| c.set(c.get() + 1));
                        let (x0, y0) = (bx * self.bw, by * self.bh);
                        let clip = clip_rect(self.bw, self.bh, x0, y0, window);
                        let ctx = DecodeContext {
                            window,
                            x0,
                            y0,
                            block_len,
                            expected_uncomp,
                            pixel_type: self.pixel_type,
                            component,
                            compressed: compressed != 0,
                        };
                        decode_block(scratch, &clip, &ctx, dst)?;
                    }
                }
            }
            BlockStorage::Spill { ige, data_offset, layer_stack_count, layer_stack_index, block_bytes, valid_flags } => {
                let len = usize::try_from(*block_bytes).map_err(|_| bad("spill block size overflow"))?;
                let mut flag_row = Vec::new();
                for by in by0..=by1 {
                    let flag_base_byte = bx0 >> 3;
                    if let Some((flags_off, row_bytes)) = *valid_flags {
                        let flag_end_byte = bx1 >> 3;
                        let nbytes = flag_end_byte - flag_base_byte + 1;
                        flag_row.resize(nbytes, 0);
                        let off = flags_off
                            .checked_add((by * row_bytes + flag_base_byte) as u64)
                            .ok_or_else(|| bad("spill valid-flags offset overflow"))?;
                        ige.read_at(off, &mut flag_row)?;
                    }
                    for bx in bx0..=bx1 {
                        if valid_flags.is_some() {
                            let b = flag_row[(bx >> 3) - flag_base_byte];
                            if (b >> (bx & 7)) & 1 == 0 {
                                continue;
                            }
                        }
                        let block_k = (by * self.across + bx) as u64;
                        let slot = block_k
                            .checked_mul(u64::from(*layer_stack_count))
                            .and_then(|v| v.checked_add(u64::from(*layer_stack_index)))
                            .ok_or_else(|| bad("spill block offset overflow"))?;
                        let offset = slot
                            .checked_mul(*block_bytes)
                            .and_then(|v| data_offset.checked_add(v))
                            .ok_or_else(|| bad("spill block offset overflow"))?;
                        self.read_block_bytes(ige, offset, len, scratch)?;
                        #[cfg(test)]
                        HFA_BLOCKS_READ.with(|c| c.set(c.get() + 1));
                        let (x0, y0) = (bx * self.bw, by * self.bh);
                        let clip = clip_rect(self.bw, self.bh, x0, y0, window);
                        let ctx = DecodeContext {
                            window,
                            x0,
                            y0,
                            block_len,
                            expected_uncomp,
                            pixel_type: self.pixel_type,
                            component,
                            compressed: false,
                        };
                        decode_block(scratch, &clip, &ctx, dst)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn read_block_bytes(&self, backend: &RawBackend, offset: u64, len: usize, scratch: &mut Vec<u8>) -> Result<()> {
        let end = offset.checked_add(len as u64).ok_or_else(|| bad("block out of the file"))?;
        if end > backend.len() {
            return Err(bad("block out of the file"));
        }
        if len > scratch.capacity() {
            fallible::check_usable(Some(len), || format!("Imagine: a block of {len} bytes")).map_err(Error::ResourceLimit)?;
            scratch.clear();
            fallible::reserve(scratch, len, "an Imagine block")?;
        }
        scratch.resize(len, 0);
        backend.read_at(offset, scratch)
    }
}

fn clip_rect(bw: usize, bh: usize, x0: usize, y0: usize, window: Window) -> ClipRect {
    ClipRect {
        bw,
        r0: window.y.saturating_sub(y0),
        r1: (window.y + window.height - y0).min(bh),
        c0: window.x.saturating_sub(x0),
        c1: (window.x + window.width - x0).min(bw),
    }
}

/// Mutable view into one band's slice of a `RasterData` buffer.
enum TypedSlice<'a> {
    U8(&'a mut [u8]),
    I8(&'a mut [i8]),
    U16(&'a mut [u16]),
    I16(&'a mut [i16]),
    U32(&'a mut [u32]),
    I32(&'a mut [i32]),
    F32(&'a mut [f32]),
    F64(&'a mut [f64]),
}

struct DecodeContext {
    window: Window,
    x0: usize,
    y0: usize,
    block_len: usize,
    expected_uncomp: usize,
    pixel_type: HfaPixelType,
    component: usize,
    compressed: bool,
}

fn decode_block(src: &[u8], clip: &ClipRect, ctx: &DecodeContext, dst: &mut TypedSlice<'_>) -> Result<()> {
    let w = ctx.window.width;
    let dx = ctx.x0;
    let dy = ctx.y0;
    let wx = ctx.window.x;
    let wy = ctx.window.y;
    let idx = |r: usize, c: usize| (dy + r - wy) * w + (dx + c - wx);

    if ctx.compressed {
        if !ctx.pixel_type.supports_rle() {
            return Err(Error::Unsupported("compressed 64-bit or complex Imagine blocks are not supported".into()));
        }
        match (ctx.pixel_type, dst) {
            (HfaPixelType::U1, TypedSlice::U8(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = (v & 1) as u8)?,
            (HfaPixelType::U2, TypedSlice::U8(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = (v & 3) as u8)?,
            (HfaPixelType::U4, TypedSlice::U8(out)) => {
                uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = (v & 0xf) as u8)?
            }
            (HfaPixelType::U8, TypedSlice::U8(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v as u8)?,
            (HfaPixelType::I8, TypedSlice::I8(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v as u8 as i8)?,
            (HfaPixelType::U16, TypedSlice::U16(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v as u16)?,
            (HfaPixelType::I16, TypedSlice::I16(out)) => {
                uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v as u16 as i16)?
            }
            (HfaPixelType::U32, TypedSlice::U32(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v)?,
            (HfaPixelType::I32, TypedSlice::I32(out)) => uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = v as i32)?,
            (HfaPixelType::F32, TypedSlice::F32(out)) => {
                uncompress_raw(src, ctx.block_len, clip, |r, c, v| out[idx(r, c)] = f32::from_bits(v))?
            }
            _ => return Err(bad("mismatched pixel buffer type")),
        }
        return Ok(());
    }

    if src.len() < ctx.expected_uncomp {
        return Err(bad("short block"));
    }

    let bw = clip.bw;
    match (ctx.pixel_type, dst) {
        (HfaPixelType::U1 | HfaPixelType::U2 | HfaPixelType::U4, TypedSlice::U8(out)) => {
            let bits = ctx.pixel_type.bits_per_pixel();
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let row_src = r * bw;
                for (k, c) in (clip.c0..clip.c1).enumerate() {
                    out[d0 + k] = packed(src, row_src + c, bits) as u8;
                }
            }
        }
        (HfaPixelType::U8, TypedSlice::U8(out)) => {
            let cols = clip.c1 - clip.c0;
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = r * bw + clip.c0;
                out[d0..d0 + cols].copy_from_slice(&src[s0..s0 + cols]);
            }
        }
        (HfaPixelType::I8, TypedSlice::I8(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = r * bw + clip.c0;
                for (o, &b) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().zip(&src[s0..s0 + (clip.c1 - clip.c0)]) {
                    *o = b as i8;
                }
            }
        }
        (HfaPixelType::U16, TypedSlice::U16(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 2;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 2;
                    *o = u16::from_le_bytes([src[at], src[at + 1]]);
                }
            }
        }
        (HfaPixelType::I16, TypedSlice::I16(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 2;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 2;
                    *o = i16::from_le_bytes([src[at], src[at + 1]]);
                }
            }
        }
        (HfaPixelType::U32, TypedSlice::U32(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 4;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 4;
                    *o = u32::from_le_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]);
                }
            }
        }
        (HfaPixelType::I32, TypedSlice::I32(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 4;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 4;
                    *o = i32::from_le_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]);
                }
            }
        }
        (HfaPixelType::F32, TypedSlice::F32(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 4;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 4;
                    *o = f32::from_le_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]);
                }
            }
        }
        (HfaPixelType::F64, TypedSlice::F64(out)) => {
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 8;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 8;
                    *o = f64::from_le_bytes(src[at..at + 8].try_into().unwrap_or_default());
                }
            }
        }
        (HfaPixelType::C64, TypedSlice::F32(out)) => {
            let comp_off = if ctx.component == 0 { 0 } else { 4 };
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 8 + comp_off;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 8;
                    *o = f32::from_le_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]]);
                }
            }
        }
        (HfaPixelType::C128, TypedSlice::F64(out)) => {
            let comp_off = if ctx.component == 0 { 0 } else { 8 };
            for r in clip.r0..clip.r1 {
                let d0 = idx(r, clip.c0);
                let s0 = (r * bw + clip.c0) * 16 + comp_off;
                for (k, o) in out[d0..d0 + (clip.c1 - clip.c0)].iter_mut().enumerate() {
                    let at = s0 + k * 16;
                    *o = f64::from_le_bytes(src[at..at + 8].try_into().unwrap_or_default());
                }
            }
        }
        _ => return Err(bad("mismatched pixel buffer type")),
    }
    Ok(())
}

/// One overview pyramid level stored natively in HFA (internal, `.rrd`, or `.aux`).
struct HfaOverviewLevel {
    width: usize,
    height: usize,
    bands: Vec<HfaBandLayer>,
    sample_bits: Option<u16>,
}

/// External GeoTIFF `.ovr` sidecar attached when no HFA overviews are present.
struct ExternalOvr {
    reader: Mutex<LazyRaster>,
    /// Sizes in GDAL IFD order and their level in the TIFF (`None` for IFD 0).
    levels: Vec<((usize, usize), Option<usize>)>,
}

enum Overviews {
    Hfa(Vec<HfaOverviewLevel>),
    Ovr(ExternalOvr),
}

struct HfaInner {
    base: Vec<HfaBandLayer>,
    data_type: DataType,
    complex: bool,
    base_sample_bits: Option<u16>,
    block_size: (usize, usize),
    has_geotransform: bool,
    overviews: Overviews,
    inputs: Vec<String>,
}

/// Lazy ERDAS Imagine reader implementing [`crate::cog::WindowSource`] and
/// [`crate::cog::StreamedSource`].
#[derive(Clone)]
struct HfaWindow {
    inner: Arc<HfaInner>,
}

impl HfaWindow {
    fn read_hfa_layers(&self, layers: &[HfaBandLayer], window: Window, bands: &[usize]) -> Result<RasterData> {
        let dt = self.inner.data_type;
        let complex = self.inner.complex;
        let band_pixels = fallible::len(&[window.width, window.height], "an Imagine window")?;
        let total = fallible::len(&[band_pixels, bands.len()], "an Imagine window")?;
        fallible::check_raster_buffer("an Imagine window", window.width, window.height, bands.len(), dt)?;

        // Map each requested 1-based component band to `(hfa_band_index, component)`.
        let mut plan = Vec::with_capacity(bands.len());
        for &b in bands {
            let zero = b.checked_sub(1).ok_or_else(|| Error::InvalidArgument(format!("unable to fetch band #{b}")))?;
            let (layer_idx, comp) = if complex { (zero / 2, zero % 2) } else { (zero, 0) };
            let layer = layers.get(layer_idx).ok_or_else(|| Error::InvalidArgument(format!("unable to fetch band #{b}")))?;
            // Unallocated blocks fill with the layer's own native nodata (0.0 when unset, and 0.0
            // for complex imaginary parts, matching GDAL 3.13.3 `hfaopen.cpp`).
            let fill = if complex && comp == 1 { 0.0 } else { layer.nodata.unwrap_or(0.0) };
            plan.push((layer, comp, fill));
        }

        let mut scratch = Vec::new();
        macro_rules! run_typed {
            ($t:ty, $variant:ident, $slice:ident, $cast:expr) => {{
                let mut out: Vec<$t> = fallible::filled(total, <$t>::default(), "an Imagine window")?;
                for (i, &(layer, comp, fill)) in plan.iter().enumerate() {
                    let slice = &mut out[i * band_pixels..(i + 1) * band_pixels];
                    let fill_val: $t = $cast(layer, fill);
                    if fill_val != <$t>::default() {
                        slice.fill(fill_val);
                    }
                    let mut typed = TypedSlice::$slice(slice);
                    layer.read_window_into(window, comp, &mut typed, &mut scratch)?;
                }
                RasterData::$variant(out)
            }};
        }

        Ok(match dt {
            DataType::U8 => run_typed!(u8, U8, U8, |layer: &HfaBandLayer, v: f64| layer.pixel_type.unallocated_u8_fill(v)),
            DataType::I8 => run_typed!(i8, I8, I8, |_: &HfaBandLayer, v: f64| v.clamp(-128.0, 127.0) as i8),
            DataType::U16 => run_typed!(u16, U16, U16, |_: &HfaBandLayer, v: f64| v.clamp(0.0, u16::MAX as f64) as u16),
            DataType::I16 => run_typed!(i16, I16, I16, |_: &HfaBandLayer, v: f64| v.clamp(i16::MIN as f64, i16::MAX as f64) as i16),
            DataType::U32 => run_typed!(u32, U32, U32, |_: &HfaBandLayer, v: f64| v.clamp(0.0, u32::MAX as f64) as u32),
            DataType::I32 => run_typed!(i32, I32, I32, |_: &HfaBandLayer, v: f64| v.clamp(i32::MIN as f64, i32::MAX as f64) as i32),
            DataType::F32 => run_typed!(f32, F32, F32, |_: &HfaBandLayer, v: f64| v as f32),
            DataType::F64 => run_typed!(f64, F64, F64, |_: &HfaBandLayer, v: f64| v),
            DataType::U64 | DataType::I64 => return Err(bad("64-bit integer Imagine rasters are not supported")),
        })
    }

    fn read_level(&self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        if let Some(i) = level.checked_sub(1) {
            return match &self.inner.overviews {
                Overviews::Hfa(levels) => {
                    let ov = levels.get(i).ok_or_else(|| Error::InvalidArgument(format!("no overview {i}")))?;
                    self.read_hfa_layers(&ov.bands, window, bands)
                }
                Overviews::Ovr(ovr) => {
                    let &(_, overview) = ovr.levels.get(i).ok_or_else(|| Error::InvalidArgument(format!("no overview {i}")))?;
                    let mut reader = ovr.reader.lock().map_err(|_| bad("overview reader lock poisoned"))?;
                    reader.read_geotiff_samples(window, &crate::WindowOptions { bands: bands.to_vec(), overview })
                }
            };
        }
        self.read_hfa_layers(&self.inner.base, window, bands)
    }
}

impl crate::cog::WindowSource for HfaWindow {
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        Some(Box::new(self.clone()))
    }

    fn geotransform_present(&self) -> Option<bool> {
        Some(self.inner.has_geotransform)
    }

    fn whole_read_keeps_metadata(&self) -> bool {
        true
    }

    fn reads_by_window(&self) -> bool {
        true
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        match &self.inner.overviews {
            Overviews::Hfa(levels) => levels.iter().map(|l| (l.width, l.height)).collect(),
            Overviews::Ovr(ovr) => ovr.levels.iter().map(|(size, _)| *size).collect(),
        }
    }

    fn overviews_are_ovr(&self) -> bool {
        matches!(self.inner.overviews, Overviews::Ovr(_))
    }

    /// The `.ovr` image of an overview read from the `.ovr` (IFD 0 or the image of its level), so
    /// that levels of one size stay apart, as [`LazyRaster::tiff_overview_ifd`] tells a sidecar's.
    fn tiff_overview_ifd(&self, overview: usize) -> Option<(bool, usize)> {
        let Overviews::Ovr(ovr) = &self.inner.overviews else { return None };
        match ovr.levels.get(overview)?.1 {
            None => Some((true, 0)),
            Some(k) => ovr.reader.lock().ok()?.tiff_overview_ifd(k).map(|(_, ifd)| (true, ifd)),
        }
    }

    fn block_size(&self) -> Option<(usize, usize)> {
        Some(self.inner.block_size)
    }

    fn level_sample_bits(&self, overview: Option<usize>) -> Option<u16> {
        match overview {
            None => self.inner.base_sample_bits,
            Some(i) => match &self.inner.overviews {
                Overviews::Hfa(levels) => levels.get(i)?.sample_bits,
                Overviews::Ovr(ovr) => ovr.reader.lock().ok()?.level_sample_bits(ovr.levels.get(i)?.1),
            },
        }
    }

    fn overview_band_nodata(&self, overview: usize, bands: &[usize], base: &RasterDataset) -> Option<Vec<Option<f64>>> {
        match &self.inner.overviews {
            Overviews::Hfa(levels) => {
                let ov = levels.get(overview)?;
                let complex = self.inner.complex;
                Some(
                    bands
                        .iter()
                        .map(|&b| {
                            let zero = b.checked_sub(1)?;
                            let idx = if complex { zero / 2 } else { zero };
                            ov.bands.get(idx).and_then(|l| l.nodata).or_else(|| base.band_nodata(b))
                        })
                        .collect(),
                )
            }
            Overviews::Ovr(ovr) => Some(ovr.reader.lock().ok()?.level_band_nodata_inheriting(bands, ovr.levels.get(overview)?.1, base)),
        }
    }

    fn level_has_own_mask(&self, level: usize) -> bool {
        let Overviews::Ovr(ovr) = &self.inner.overviews else {
            return false;
        };
        let Some(&(_, index)) = level.checked_sub(1).and_then(|i| ovr.levels.get(i)) else {
            return false;
        };
        ovr.reader.lock().is_ok_and(|reader| index.map_or_else(|| reader.has_mask(), |i| reader.level_has_own_mask(i)))
    }

    fn level_keeps_mask_flags(&self, level: usize) -> bool {
        match &self.inner.overviews {
            Overviews::Hfa(_) => true,
            Overviews::Ovr(_) => level == 0,
        }
    }

    fn read_mask(&mut self, level: usize, window: Window) -> Result<Option<Vec<u8>>> {
        let Some(i) = level.checked_sub(1) else {
            return Ok(None);
        };
        let Overviews::Ovr(ovr) = &self.inner.overviews else {
            return Ok(None);
        };
        let &(_, overview) = ovr.levels.get(i).ok_or_else(|| Error::InvalidArgument(format!("no overview {i}")))?;
        let mut reader = ovr.reader.lock().map_err(|_| bad("overview reader lock poisoned"))?;
        reader.read_level_mask(window, overview)
    }

    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.inner.inputs.clone())
    }

    fn streamed(&self) -> Option<&dyn crate::cog::StreamedSource> {
        Some(self)
    }

    fn read(&mut self, level: usize, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(level, window, bands)
    }
}

impl crate::cog::StreamedSource for HfaWindow {
    fn inputs(&self) -> Vec<String> {
        self.inner.inputs.clone()
    }

    fn read_rows(&self, window: Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(0, window, bands)
    }
}

// ---------------------------------------------------------------------------------------------
// Header, metadata, spill file and overview parsing
// ---------------------------------------------------------------------------------------------

fn parse_nodata(file: &RawBackend, children: &[Node]) -> Result<Option<f64>> {
    let Some(nd) = children.iter().find(|c| c.kind == "Eimg_NonInitializedValue") else {
        return Ok(None);
    };
    let len = (nd.data_size as usize).min(64);
    let read_len = len.max(28).min(file.len().saturating_sub(u64::from(nd.data)) as usize);
    if read_len < 21 {
        return Err(bad("truncated"));
    }
    let buf = file.read_vec(u64::from(nd.data), read_len, "nodata metadata")?;
    // A pointer (count, offset), then a base data header (rows, columns, type, object type) and
    // the value at offset 20.
    let vt = HfaPixelType::from_ept(u16::from_le_bytes([buf[16], buf[17]]))?;
    let val = &buf[20..];
    let need = match vt {
        HfaPixelType::U1 | HfaPixelType::U2 | HfaPixelType::U4 | HfaPixelType::U8 | HfaPixelType::I8 => 1,
        HfaPixelType::U16 | HfaPixelType::I16 => 2,
        HfaPixelType::U32 | HfaPixelType::I32 | HfaPixelType::F32 | HfaPixelType::C64 => 4,
        HfaPixelType::F64 | HfaPixelType::C128 => 8,
    };
    if val.len() < need {
        return Err(bad("truncated"));
    }
    let v = match vt {
        HfaPixelType::F64 | HfaPixelType::C128 => f64::from_le_bytes(val[..8].try_into().unwrap_or_default()),
        HfaPixelType::F32 | HfaPixelType::C64 => f64::from(f32::from_le_bytes([val[0], val[1], val[2], val[3]])),
        HfaPixelType::I32 => f64::from(i32::from_le_bytes([val[0], val[1], val[2], val[3]])),
        HfaPixelType::U32 => f64::from(u32::from_le_bytes([val[0], val[1], val[2], val[3]])),
        HfaPixelType::I16 => f64::from(i16::from_le_bytes([val[0], val[1]])),
        HfaPixelType::U16 => f64::from(u16::from_le_bytes([val[0], val[1]])),
        HfaPixelType::I8 => f64::from(val[0] as i8),
        HfaPixelType::U1 | HfaPixelType::U2 | HfaPixelType::U4 | HfaPixelType::U8 => f64::from(val[0]),
    };
    Ok(Some(v))
}

/// Parses `Eprj_MapInfo` or `Efga_Polynomial` (`XForm0`) for the geotransform (GDAL 3.13.3
/// `hfadataset.cpp`).
fn parse_geotransform(file: &RawBackend, children: &[Node]) -> Result<Option<[f64; 6]>> {
    if let Some(m) = children.iter().find(|c| c.kind == "Eprj_MapInfo") {
        let avail = file.len().saturating_sub(u64::from(m.data));
        let size = usize::try_from(u64::from(m.data_size).max(128).min(avail).min(65_536)).unwrap_or(0);
        let b = file.read_vec(u64::from(m.data), size, "MapInfo metadata")?;
        let u32_of = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("truncated"));
        let f64_of =
            |o: usize| b.get(o..o + 8).map(|s| f64::from_le_bytes(s.try_into().unwrap_or_default())).ok_or_else(|| bad("truncated"));
        // Projection name, upper-left pixel centre, lower-right pixel centre, pixel size, each a
        // pointer (count, offset) followed by its data.
        let name_len = u32_of(0)? as usize;
        let at = 8usize.checked_add(name_len).ok_or_else(|| bad("truncated"))?;
        let (ulx, uly) =
            (f64_of(at.checked_add(8).ok_or_else(|| bad("truncated"))?)?, f64_of(at.checked_add(16).ok_or_else(|| bad("truncated"))?)?);
        let (_lrx, lry) =
            (f64_of(at.checked_add(32).ok_or_else(|| bad("truncated"))?)?, f64_of(at.checked_add(40).ok_or_else(|| bad("truncated"))?)?);
        let (pw, ph) =
            (f64_of(at.checked_add(56).ok_or_else(|| bad("truncated"))?)?, f64_of(at.checked_add(64).ok_or_else(|| bad("truncated"))?)?);
        if pw != 0.0 && ph != 0.0 && ulx.is_finite() && uly.is_finite() && lry.is_finite() && pw.is_finite() && ph.is_finite() {
            let mut gt = if uly < lry {
                [ulx - pw / 2.0, pw, 0.0, uly - ph / 2.0, 0.0, ph]
            } else {
                [ulx - pw / 2.0, pw, 0.0, uly + ph / 2.0, 0.0, -ph]
            };
            // Optional inline `units` string at `at + 72` (count, offset, bytes). When units are
            // `"ds"` (arcseconds), GDAL 3.13.3 (`hfaopen.cpp`) normalizes all 6 coefficients to
            // degrees by dividing by 3600.
            if let Some(units_hdr) = at.checked_add(72)
                && let Ok(units_len) = u32_of(units_hdr).map(|v| v as usize)
                && let Some(units_start) = units_hdr.checked_add(8)
                && let Some(units_bytes) = b.get(units_start..).and_then(|s| s.get(..units_len))
                && c_string(units_bytes).eq_ignore_ascii_case("ds")
            {
                for v in &mut gt {
                    *v /= 3600.0;
                }
            }
            return Ok(Some(gt));
        }
    }
    // Single-step `Efga_Polynomial` (`XForm0`): if `MapToPixelXForm` holds a second step
    // (`XForm1` or another `Efga_Polynomial`), GDAL 3.13.3 does not publish `XForm0` alone as an
    // affine geotransform.
    let xform = if let Some(hdr) = children.iter().find(|c| c.kind == "Exfr_GenericXFormHeader" || c.name == "MapToPixelXForm") {
        let hdr_children = file.children(hdr).unwrap_or_default();
        let has_second_step = hdr_children.iter().any(|c| c.name.eq_ignore_ascii_case("XForm1"));
        let mut polys = hdr_children.into_iter().filter(|c| c.kind == "Efga_Polynomial");
        let first = polys.next();
        if has_second_step || polys.next().is_some() { None } else { first }
    } else {
        let mut polys = children.iter().filter(|c| c.kind == "Efga_Polynomial");
        let first = polys.next().cloned();
        if polys.next().is_some() { None } else { first }
    };
    if let Some(xf) = xform
        && xf.data_size >= 136
    {
        let b = file.read_vec(u64::from(xf.data), 136, "XForm0 metadata")?;
        let i32_of = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let f64_of = |o: usize| f64::from_le_bytes(b[o..o + 8].try_into().unwrap_or_default());
        // Order 1 affine map->pixel polynomial with 2 inputs, 2 outputs, 3 terms.
        if i32_of(0) == 1 && i32_of(4) == 2 && i32_of(8) == 2 && i32_of(12) == 3 {
            let m00 = f64_of(68);
            let m01 = f64_of(76);
            let m10 = f64_of(84);
            let m11 = f64_of(92);
            let tx = f64_of(120);
            let ty = f64_of(128);
            let det = m00 * m11 - m01 * m10;
            if det.is_finite() && det != 0.0 {
                let gt1 = m11 / det;
                let gt2 = -m10 / det;
                let gt4 = -m01 / det;
                let gt5 = m00 / det;
                let gt0 = (-0.5 - tx) * gt1 + (-0.5 - ty) * gt2;
                let gt3 = (-0.5 - tx) * gt4 + (-0.5 - ty) * gt5;
                if [gt0, gt1, gt2, gt3, gt4, gt5].iter().all(|v| v.is_finite()) {
                    return Ok(Some([gt0, gt1, gt2, gt3, gt4, gt5]));
                }
            }
        }
    }
    Ok(None)
}

/// Extracts the balanced `PROJCS[...]` or `GEOGCS[...]` ESRI PE string from a `ProjectionX` node's
/// bytes, without reading the rest of the file.
fn parse_pe_from_bytes(b: &[u8]) -> Option<CrsInfo> {
    let start = ["PROJCS[", "GEOGCS["].iter().filter_map(|k| b.windows(k.len()).position(|w| w == k.as_bytes())).min()?;
    let mut depth = 0i32;
    for (i, &c) in b[start..].iter().enumerate() {
        match c {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let wkt = std::str::from_utf8(&b[start..start + i + 1]).ok()?;
                    return common::crs_from_text(wkt);
                }
            }
            0 => return None,
            _ => {}
        }
    }
    None
}

fn read_pe_from_node(file: &RawBackend, node: &Node) -> Option<CrsInfo> {
    if node.data == 0 || node.data_size == 0 || (node.data_size as usize) > MAX_METADATA_NODE_BYTES {
        return None;
    }
    let bytes = file.read_vec(u64::from(node.data), node.data_size as usize, "ProjectionX metadata").ok()?;
    parse_pe_from_bytes(&bytes)
}

fn read_pe_string(file: &RawBackend, root_children: &[Node], layer_children: &[Vec<Node>]) -> Option<CrsInfo> {
    const MAX_NESTED_CRS_VISITS: usize = 4096;

    // Fast path: check authoritative `ProjectionX` nodes first (matching GDAL 3.13.3
    // `hfaopen.cpp`), then `Eprj_MapProjection842`, before any generic `Emif_String` metadata.
    for children in layer_children {
        for n in children.iter().filter(|n| n.name == "ProjectionX") {
            if let Some(crs) = read_pe_from_node(file, n) {
                return Some(crs);
            }
        }
    }
    for n in root_children.iter().filter(|n| n.name == "ProjectionX") {
        if let Some(crs) = read_pe_from_node(file, n) {
            return Some(crs);
        }
    }
    for children in layer_children {
        for n in children.iter().filter(|n| n.name != "ProjectionX" && n.kind == "Eprj_MapProjection842") {
            if let Some(crs) = read_pe_from_node(file, n) {
                return Some(crs);
            }
        }
    }
    for n in root_children.iter().filter(|n| n.name != "ProjectionX" && n.kind == "Eprj_MapProjection842") {
        if let Some(crs) = read_pe_from_node(file, n) {
            return Some(crs);
        }
    }

    // Retain any direct `Emif_String` CRS as a fallback so a generic string never shadows a
    // nested `ProjectionX` or `Eprj_MapProjection842`.
    let mut direct_emif = None;
    'direct_emif: for children in layer_children {
        for n in children.iter().filter(|n| n.name != "ProjectionX" && n.kind == "Emif_String") {
            if let Some(crs) = read_pe_from_node(file, n) {
                direct_emif = Some(crs);
                break 'direct_emif;
            }
        }
    }
    if direct_emif.is_none() {
        for n in root_children.iter().filter(|n| n.name != "ProjectionX" && n.kind == "Emif_String") {
            if let Some(crs) = read_pe_from_node(file, n) {
                direct_emif = Some(crs);
                break;
            }
        }
    }

    // Fallback: bounded incremental walk of remaining metadata subtrees, skipping pixel/overview
    // nodes so no raster blocks are read and stopping sibling reads as soon as the visit budget is
    // exhausted.
    let mut stack: Vec<(Node, usize)> = Vec::new();
    let skip_subtree = |n: &Node| matches!(n.kind.as_str(), "Edms_State" | "ImgExternalRaster" | "Eimg_Layer_SubSample");
    for children in layer_children {
        for n in children.iter().filter(|n| n.child != 0 && !skip_subtree(n)) {
            stack.push((n.clone(), 2));
        }
    }
    for n in root_children.iter().filter(|n| n.child != 0 && n.kind != "Eimg_Layer" && !skip_subtree(n)) {
        stack.push((n.clone(), 1));
    }
    let mut visited = 0usize;
    let mut seen_children = HashSet::new();
    let mut fallback_proj = None;
    let mut fallback_str = None;
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_PATH_DEPTH || visited >= MAX_NESTED_CRS_VISITS || !seen_children.insert(node.child) {
            continue;
        }
        let mut at = node.child;
        let mut seen_siblings = HashSet::new();
        while at != 0 && visited < MAX_NESTED_CRS_VISITS && seen_siblings.insert(at) {
            let Ok(c) = file.node(at) else { break };
            at = c.next;
            visited += 1;
            if c.name == "ProjectionX"
                && let Some(crs) = read_pe_from_node(file, &c)
            {
                return Some(crs);
            }
            if c.kind == "Eprj_MapProjection842"
                && fallback_proj.is_none()
                && let Some(crs) = read_pe_from_node(file, &c)
            {
                fallback_proj = Some(crs);
            } else if c.kind == "Emif_String"
                && direct_emif.is_none()
                && fallback_str.is_none()
                && let Some(crs) = read_pe_from_node(file, &c)
            {
                fallback_str = Some(crs);
            }
            if c.child != 0 && !skip_subtree(&c) {
                stack.push((c, depth + 1));
            }
        }
    }
    fallback_proj.or(direct_emif).or(fallback_str)
}

/// Extracts the basename from a filename that may use `/` or `\` separators.
fn cross_platform_basename(name: &str) -> Option<&str> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    (!base.is_empty() && base != "." && base != "..").then_some(base)
}

/// Resolves a sibling file referenced inside an HFA header (`.ige`, `.rrd`, `.aux`), falling back
/// to the base file's stem with the referenced file's extension so renamed pairs still work
/// (matching GDAL 3.13.3).
fn resolve_referenced_file(base_path: &Path, ref_name: &str, fallback_ext: &str) -> Option<PathBuf> {
    let dir = base_path.parent().unwrap_or_else(|| Path::new(""));
    if let Some(base) = cross_platform_basename(ref_name) {
        let direct = dir.join(base);
        if direct.is_file() {
            return Some(direct);
        }
        if let Some(ext) = Path::new(base).extension().and_then(|e| e.to_str()) {
            let sib = common::sibling(base_path, ext);
            if sib.is_file() {
                return Some(sib);
            }
        }
    }
    let sib = common::sibling(base_path, fallback_ext);
    sib.is_file().then_some(sib)
}

/// Parses an `Eimg_Layer` or `Eimg_Layer_SubSample` node into an [`HfaBandLayer`].
fn parse_band_layer(
    file: &Arc<RawBackend>,
    layer: &Node,
    children: &[Node],
    base_path: Option<&Path>,
    ige_cache: &mut HashMap<PathBuf, Arc<RawBackend>>,
    inputs: &mut Vec<String>,
) -> Result<HfaBandLayer> {
    let d = u64::from(layer.data);
    let mut hdr = [0u8; 20];
    file.read_at(d, &mut hdr)?;
    let cols = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let rows = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let layer_type = u16::from_le_bytes([hdr[8], hdr[9]]);
    let pixel_type = HfaPixelType::from_ept(u16::from_le_bytes([hdr[10], hdr[11]]))?;
    let bw = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    let bh = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;

    // GDAL 3.13.3's bounds: blocks of 1 to INT_MAX pixels (it reads a block of 46340 x 46340
    // pixels and refuses one of 46341 x 46341).
    let block_len = bw.checked_mul(bh).filter(|n| (1..=i32::MAX as usize).contains(n));
    let block_len = block_len.ok_or_else(|| bad(format!("a block of {bw} x {bh} pixels")))?;
    let (across, down) = (cols.div_ceil(bw), rows.div_ceil(bh));
    let nodata = parse_nodata(file, children)?;

    let storage = if let Some(dms) = children.iter().find(|c| c.kind == "Edms_State") {
        let s = u64::from(dms.data);
        let nblocks = file.u32_at(s)? as usize;
        let count = file.u32_at(s.checked_add(14).ok_or_else(|| bad("truncated"))?)? as usize;
        // GDAL 3.13.3 reads an entry for each of the raster's blocks and refuses an index with
        // fewer ("Cannot read blockinfo[1].offset" for a two-block raster indexing one): refused
        // here too, as are entries (14 bytes each) past the end of the file.
        let needed = across.checked_mul(down).filter(|b| *b <= nblocks.min(count));
        let needed = needed.ok_or_else(|| bad(format!("{} block entries for a raster of {across} x {down} blocks", nblocks.min(count))))?;
        let table_offset = s.checked_add(22).ok_or_else(|| bad("truncated"))?;
        let table_end = needed.checked_mul(14).and_then(|bytes| table_offset.checked_add(bytes as u64));
        if table_end.is_none_or(|e| e > file.len()) {
            return Err(bad("the block index runs past the end of the file"));
        }
        BlockStorage::Internal { table_offset }
    } else if let Some(ext) = children.iter().find(|c| c.kind == "ImgExternalRaster") {
        let Some(img_path) = base_path else {
            return Err(Error::Unsupported("Imagine external spill files (.ige) cannot be opened from in-memory bytes".into()));
        };
        let avail = file.len().saturating_sub(u64::from(ext.data));
        let sz = usize::try_from(u64::from(ext.data_size).max(42).min(avail).min(65_536)).unwrap_or(0);
        let b = file.read_vec(u64::from(ext.data), sz, "ExternalRasterDMS metadata")?;
        if b.len() < 8 {
            return Err(bad("truncated ExternalRasterDMS"));
        }
        // `fileName` is an HFA `basedata` string: 4-byte length, 4-byte file-relative pointer
        // (ignored by GDAL 3.13.3 `hfaopen.cpp`), followed immediately inline at byte 8 by `slen`
        // bytes of the filename string.
        let slen = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
        let tail = 8usize.checked_add(slen).ok_or_else(|| bad("truncated ExternalRasterDMS"))?;
        if tail.checked_add(24).is_none_or(|e| e > b.len()) {
            return Err(bad("truncated ExternalRasterDMS"));
        }
        let fname = c_string(&b[8..tail]);
        let layer_stack_header_offset = u64::from_le_bytes(b[tail..tail + 8].try_into().unwrap_or_default());
        let layer_stack_data_offset = u64::from_le_bytes(b[tail + 8..tail + 16].try_into().unwrap_or_default());
        let layer_stack_count = u32::from_le_bytes([b[tail + 16], b[tail + 17], b[tail + 18], b[tail + 19]]);
        let layer_stack_index = u32::from_le_bytes([b[tail + 20], b[tail + 21], b[tail + 22], b[tail + 23]]);
        if layer_stack_count == 0 || layer_stack_index >= layer_stack_count {
            return Err(bad("invalid ExternalRasterDMS layer stack index"));
        }
        let ige_path =
            resolve_referenced_file(img_path, &fname, "ige").ok_or_else(|| bad(format!("external spill file '{fname}' was not found")))?;
        let ige = match ige_cache.get(&ige_path) {
            Some(existing) => Arc::clone(existing),
            None => {
                let opened = RawBackend::open_file(&ige_path)?;
                let p_str = ige_path.to_string_lossy().into_owned();
                if !inputs.contains(&p_str) {
                    inputs.push(p_str);
                }
                ige_cache.insert(ige_path, Arc::clone(&opened));
                opened
            }
        };
        let block_bytes = pixel_type.uncompressed_block_bytes(block_len)? as u64;
        // Check the optional per-layer valid-block bitmap inside the .ige header.
        let valid_flags = parse_ige_valid_flags(
            &ige,
            layer_stack_header_offset,
            layer_stack_data_offset,
            layer_stack_count,
            layer_stack_index,
            across,
            down,
        );
        BlockStorage::Spill { ige, data_offset: layer_stack_data_offset, layer_stack_count, layer_stack_index, block_bytes, valid_flags }
    } else {
        return Err(bad("a layer has no block index"));
    };

    Ok(HfaBandLayer { file: Arc::clone(file), cols, rows, bw, bh, across, layer_type, pixel_type, nodata, storage })
}

/// Converts an HFA `0.0..=1.0` floating-point color component to `0..=255` as GDAL 3.13.3's
/// `HFARasterBand` / `HFARasterAttributeTable` scales `Red`, `Green`, `Blue` and `Opacity`
/// (`min(255, floor(v * 256))` for finite values in `0..=1`).
fn scale_hfa_color(v: f64) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        0
    } else if v >= 1.0 {
        255
    } else {
        (v * 256.0).floor().clamp(0.0, 255.0) as u8
    }
}

/// Reads an `Eimg_Layer`'s `Edsc_Table` (`Descriptor_Table`) into its optional color table and
/// raster attribute table, matching GDAL 3.13.3's `HFAGetPCT` and `HFARasterAttributeTable`.
/// Malformed descriptor trees degrade to no color table / no RAT; declared tables whose total
/// storage exceeds the RAT memory budget return [`Error::ResourceLimit`].
/// The most bytes of `GDAL_MetaData` values read from one table, a bound on what a file whose
/// columns all name one large span can make the reader hold.
const MAX_GDAL_METADATA_BYTES: usize = 64 << 20;

/// The metadata items of the `GDAL_MetaData` table among `children` (the root's for the dataset, a
/// layer's for its band), as GDAL's `HFAGetMetadata` reads them (GDAL 3.13.3): the first child
/// so named (without regard to case) must be an `Edsc_Table` of one row; each of its
/// `Edsc_Column`s whose name does not start with `#` and whose type is `string` is an item, the
/// column's name its key and its first `maxNumChars - 1` bytes, up to a NUL, its value (empty
/// for a column of no characters). Columns whose data cannot be read are skipped. An item replaces
/// an earlier one of the same key (compared without case), and the items are sorted as GDAL's
/// lists are ([`common::sort_metadata_items`]).
fn gdal_metadata(file: &RawBackend, children: &[Node]) -> Vec<(String, String)> {
    let mut items = Vec::new();
    let Some(table) = children.iter().find(|c| c.name.eq_ignore_ascii_case("GDAL_MetaData")) else {
        return items;
    };
    // `Edsc_Table` is `{1:lnumrows,}`.
    if table.kind != "Edsc_Table" || table.data == 0 || table.data_size < 4 || file.u32_at(u64::from(table.data)).ok() != Some(1) {
        return items;
    }
    let Ok(columns) = file.children(table) else {
        return items;
    };
    let mut budget = MAX_GDAL_METADATA_BYTES;
    // Item index by lower-case key: a later column of a key replaces the earlier one's item.
    let mut keys: HashMap<String, usize> = HashMap::new();
    for column in columns.iter().filter(|c| !c.name.starts_with('#') && c.data != 0 && c.data_size >= 14) {
        // `Edsc_Column` is `{1:lnumRows,1:LcolumnDataPtr,1:e4:integer,real,complex,string,dataType,1:lmaxNumChars,}`.
        let mut header = [0u8; 14];
        if file.read_at(u64::from(column.data), &mut header).is_err() {
            continue;
        }
        let data_ptr = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let data_type = u16::from_le_bytes([header[8], header[9]]);
        let max_chars = i32::from_le_bytes([header[10], header[11], header[12], header[13]]);
        if data_type != 3 || data_ptr <= 0 {
            continue;
        }
        let value = if max_chars <= 0 {
            String::new()
        } else {
            // GDAL reads what the file holds of the value, and skips a column with nothing there.
            let at = u64::from(data_ptr.unsigned_abs());
            let len = (max_chars as u64).min(file.len().saturating_sub(at)) as usize;
            if len == 0 || len > budget {
                continue;
            }
            budget -= len;
            let Ok(mut bytes) = file.read_vec(at, len, "GDAL_MetaData value") else { continue };
            // The last of `maxNumChars` bytes is a terminator.
            bytes.truncate(len.min(max_chars as usize - 1));
            c_string(&bytes)
        };
        match keys.entry(column.name.to_ascii_lowercase()) {
            std::collections::hash_map::Entry::Occupied(at) => items[*at.get()] = (column.name.clone(), value),
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(items.len());
                items.push((column.name.clone(), value));
            }
        }
    }
    common::sort_metadata_items(&mut items);
    items
}

fn read_descriptor_table(file: &RawBackend, children: &[Node], layer_type: u16) -> Result<(Vec<[u8; 4]>, Option<RasterAttributeTable>)> {
    // GDAL finds the table by its name, `Descriptor_Table`: another `Edsc_Table`, such as the
    // `GDAL_MetaData` one, holds no color table or attribute table.
    let Some(table) = children.iter().find(|c| c.kind == "Edsc_Table" && c.name.eq_ignore_ascii_case("Descriptor_Table")) else {
        return Ok((Vec::new(), None));
    };
    let table_type = if layer_type == 0 { RatTableType::Thematic } else { RatTableType::Athematic };
    let Ok(table_children) = file.children(table) else {
        return Ok((Vec::new(), None));
    };
    let linear_binning = table_children.iter().find(|c| c.kind == "Edsc_BinFunction").and_then(|bf| {
        if bf.data == 0 || bf.data_size < 22 {
            return None;
        }
        let at = u64::from(bf.data);
        let mut buf = [0u8; 22];
        file.read_at(at, &mut buf).ok()?;
        let num_bins = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as i32;
        let min_limit = f64::from_le_bytes(buf[6..14].try_into().ok()?);
        let max_limit = f64::from_le_bytes(buf[14..22].try_into().ok()?);
        let bin_limits_count = if bf.data_size >= 26 { file.u32_at(at.checked_add(22)?).ok().unwrap_or(0) } else { 0 };
        (num_bins > 1 && bin_limits_count == 0 && min_limit.is_finite() && max_limit.is_finite())
            .then(|| RatLinearBinning { row0_min: min_limit, bin_size: (max_limit - min_limit) / f64::from(num_bins - 1) })
    });

    enum ColKind {
        Int { data_ptr: u64 },
        Real { data_ptr: u64, is_color: bool },
        Str { data_ptr: u64, max_chars: usize },
    }
    struct ColSpec {
        name: String,
        field_type: RatFieldType,
        usage: RatFieldUsage,
        col_rows: usize,
        kind: ColKind,
    }

    // Pass 1: validate column headers and compute total memory before allocating any cells.
    let mut specs: Vec<ColSpec> = Vec::new();
    let mut extra_bytes: usize = 0;
    let file_len = file.len();
    for col in table_children.iter().filter(|c| c.kind == "Edsc_Column" && c.data != 0) {
        let mut hdr = [0u8; 14];
        if file.read_at(u64::from(col.data), &mut hdr).is_err() {
            continue;
        }
        let col_rows = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let data_ptr = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let raw_type = u16::from_le_bytes([hdr[8], hdr[9]]);
        let max_chars = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]) as usize;
        let usage = match col.name.as_str() {
            "Histogram" => RatFieldUsage::PixelCount,
            "Class_Names" => RatFieldUsage::Name,
            "Red" => RatFieldUsage::Red,
            "Green" => RatFieldUsage::Green,
            "Blue" => RatFieldUsage::Blue,
            "Opacity" => RatFieldUsage::Alpha,
            _ => RatFieldUsage::Generic,
        };
        let is_color = matches!(usage, RatFieldUsage::Red | RatFieldUsage::Green | RatFieldUsage::Blue | RatFieldUsage::Alpha);
        let (field_type, kind) = match raw_type {
            0 => {
                // Integer (i32)
                let Some(bytes) = col_rows.checked_mul(4) else { continue };
                let Some(end) = data_ptr.checked_add(bytes as u64) else { continue };
                if col_rows > 0 && (data_ptr == 0 || end > file_len) {
                    continue;
                }
                (RatFieldType::Integer, ColKind::Int { data_ptr })
            }
            1 => {
                // Real (f64); color columns are scaled from 0..1 to 0..255 integers as GDAL does.
                let Some(bytes) = col_rows.checked_mul(8) else { continue };
                let Some(end) = data_ptr.checked_add(bytes as u64) else { continue };
                if col_rows > 0 && (data_ptr == 0 || end > file_len) {
                    continue;
                }
                let ft = if is_color { RatFieldType::Integer } else { RatFieldType::Real };
                (ft, ColKind::Real { data_ptr, is_color })
            }
            3 => {
                // String (fixed max_chars bytes per row, NUL-terminated)
                if max_chars > 0 {
                    let Some(bytes) = col_rows.checked_mul(max_chars) else { continue };
                    let Some(end) = data_ptr.checked_add(bytes as u64) else { continue };
                    if col_rows > 0 && (data_ptr == 0 || end > file_len) {
                        continue;
                    }
                    extra_bytes = extra_bytes
                        .checked_add(bytes)
                        .ok_or_else(|| Error::ResourceLimit("Imagine descriptor table string storage exceeds address space".into()))?;
                }
                (RatFieldType::String, ColKind::Str { data_ptr, max_chars })
            }
            _ => continue,
        };
        specs.push(ColSpec { name: col.name.clone(), field_type, usage, col_rows, kind });
    }

    if specs.is_empty() {
        return Ok((Vec::new(), None));
    }

    let num_rows = specs.iter().map(|s| s.col_rows).max().unwrap_or(0);
    let col_idx = |u: RatFieldUsage| specs.iter().position(|s| s.usage == u);
    let color_cols = match (col_idx(RatFieldUsage::Red), col_idx(RatFieldUsage::Green), col_idx(RatFieldUsage::Blue)) {
        (Some(ri), Some(gi), Some(bi)) if num_rows > 0 => Some((ri, gi, bi, col_idx(RatFieldUsage::Alpha))),
        _ => None,
    };
    if color_cols.is_some() {
        let ct_bytes = num_rows
            .checked_mul(size_of::<[u8; 4]>())
            .ok_or_else(|| Error::ResourceLimit(format!("Imagine descriptor color table of {num_rows} entries exceeds address space")))?;
        extra_bytes = extra_bytes.checked_add(ct_bytes).ok_or_else(|| {
            Error::ResourceLimit(format!("Imagine descriptor table of {num_rows} x {} exceeds address space", specs.len()))
        })?;
    }
    crate::rat::check_rat_storage(num_rows, specs.len(), extra_bytes, "Imagine descriptor table")?;

    // Pass 2: allocate row-oriented storage directly and fallibly (no intermediate column copy),
    // then populate each column in bounded chunks from the random-access backend.
    let mut rows = Vec::new();
    fallible::reserve(&mut rows, num_rows, "Imagine descriptor table rows").map_err(|e| Error::ResourceLimit(e.to_string()))?;
    for _ in 0..num_rows {
        let mut row = Vec::new();
        fallible::reserve(&mut row, specs.len(), "Imagine descriptor table row").map_err(|e| Error::ResourceLimit(e.to_string()))?;
        for spec in &specs {
            row.push(spec.field_type.default_value());
        }
        rows.push(row);
    }

    const CHUNK_BYTES: usize = 64 * 1024;
    let mut scratch = Vec::new();
    for (ci, spec) in specs.iter().enumerate() {
        if spec.col_rows == 0 {
            continue;
        }
        match spec.kind {
            ColKind::Int { data_ptr } => {
                let chunk_rows = (CHUNK_BYTES / 4).max(1);
                let mut r = 0;
                while r < spec.col_rows {
                    let count = (spec.col_rows - r).min(chunk_rows);
                    let need = count * 4;
                    if scratch.capacity() < need {
                        scratch.clear();
                        fallible::reserve(&mut scratch, need, "Imagine descriptor table chunk")
                            .map_err(|e| Error::ResourceLimit(e.to_string()))?;
                    }
                    scratch.resize(need, 0);
                    let off = data_ptr.saturating_add((r as u64).saturating_mul(4));
                    if file.read_at(off, &mut scratch).is_err() {
                        break;
                    }
                    for (k, chunk) in scratch.as_chunks::<4>().0.iter().enumerate() {
                        rows[r + k][ci] = RatValue::Integer(i32::from_le_bytes(*chunk));
                    }
                    r += count;
                }
            }
            ColKind::Real { data_ptr, is_color } => {
                let chunk_rows = (CHUNK_BYTES / 8).max(1);
                let mut r = 0;
                while r < spec.col_rows {
                    let count = (spec.col_rows - r).min(chunk_rows);
                    let need = count * 8;
                    if scratch.capacity() < need {
                        scratch.clear();
                        fallible::reserve(&mut scratch, need, "Imagine descriptor table chunk")
                            .map_err(|e| Error::ResourceLimit(e.to_string()))?;
                    }
                    scratch.resize(need, 0);
                    let off = data_ptr.saturating_add((r as u64).saturating_mul(8));
                    if file.read_at(off, &mut scratch).is_err() {
                        break;
                    }
                    for (k, chunk) in scratch.as_chunks::<8>().0.iter().enumerate() {
                        let v = f64::from_le_bytes(*chunk);
                        rows[r + k][ci] = if is_color { RatValue::Integer(i32::from(scale_hfa_color(v))) } else { RatValue::Real(v) };
                    }
                    r += count;
                }
            }
            ColKind::Str { data_ptr, max_chars } => {
                if max_chars == 0 {
                    continue;
                }
                let chunk_rows = (CHUNK_BYTES / max_chars).max(1);
                let mut r = 0;
                while r < spec.col_rows {
                    let count = (spec.col_rows - r).min(chunk_rows);
                    let need = count * max_chars;
                    if scratch.capacity() < need {
                        scratch.clear();
                        fallible::reserve(&mut scratch, need, "Imagine descriptor table string chunk")
                            .map_err(|e| Error::ResourceLimit(e.to_string()))?;
                    }
                    scratch.resize(need, 0);
                    let off = data_ptr.saturating_add((r as u64).saturating_mul(max_chars as u64));
                    if file.read_at(off, &mut scratch).is_err() {
                        break;
                    }
                    for (k, chunk) in scratch.chunks_exact(max_chars).enumerate() {
                        rows[r + k][ci] = RatValue::String(c_string(chunk));
                    }
                    r += count;
                }
            }
        }
    }

    let mut color_table = Vec::new();
    if let Some((ri, gi, bi, ai)) = color_cols {
        let to_u8 = |v: &RatValue| -> u8 {
            match v {
                RatValue::Integer(x) => (*x).clamp(0, 255) as u8,
                RatValue::Real(x) => scale_hfa_color(*x),
                _ => 0,
            }
        };
        fallible::reserve(&mut color_table, num_rows, "Imagine color table").map_err(|e| Error::ResourceLimit(e.to_string()))?;
        for row in &rows {
            let r = to_u8(&row[ri]);
            let g = to_u8(&row[gi]);
            let b = to_u8(&row[bi]);
            let a = ai.map_or(255, |idx| to_u8(&row[idx]));
            color_table.push([r, g, b, a]);
        }
    }

    let columns: Vec<RatColumn> = specs.into_iter().map(|s| RatColumn { name: s.name, field_type: s.field_type, usage: s.usage }).collect();
    let rat = Some(RasterAttributeTable { table_type, linear_binning, columns, rows });
    Ok((color_table, rat))
}

/// Validates and locates a layer's valid-block bitmap inside an `.ige` spill file header, if
/// present (GDAL 3.13.3 `frmts/hfa/hfaband.cpp`). GDAL writes the same
/// `layerStackValidFlagsOffset` into every band's `ExternalRasterDMS` and reads the bitmap at that
/// offset directly without adding `layerStackIndex` (which applies only to pixel slots).
fn parse_ige_valid_flags(
    ige: &RawBackend,
    header_offset: u64,
    data_offset: u64,
    stack_count: u32,
    stack_index: u32,
    across: usize,
    down: usize,
) -> Option<(u64, usize)> {
    if header_offset == 0 || data_offset <= header_offset || stack_count == 0 || stack_index >= stack_count {
        return None;
    }
    let row_bytes = across.div_ceil(8);
    let bitmap_bytes = down.checked_mul(row_bytes)?;
    let entry_bytes = 20usize.checked_add(bitmap_bytes)? as u64;
    let total_entries = u64::from(stack_count).checked_mul(entry_bytes)?;
    if data_offset.checked_sub(header_offset)? != total_entries {
        return None;
    }
    let mut hdr = [0u8; 20];
    ige.read_at(header_offset, &mut hdr).ok()?;
    let n_rows = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    let n_cols = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    if n_rows == down && n_cols == across {
        let flags_off = header_offset.checked_add(20)?;
        if flags_off.checked_add(bitmap_bytes as u64)? <= ige.len() {
            return Some((flags_off, row_bytes));
        }
    }
    None
}

/// Splits an `Eimg_RRDNamesList` entry at `(:` (matching GDAL 3.13.3 `frmts/hfa/hfaband.cpp`),
/// keeping parentheses in filenames intact and retaining the leading `:` in the node path.
fn parse_rrd_name_entry(raw: &str) -> Option<(String, String)> {
    let (fname, rest) = raw.split_once("(:")?;
    let inner = rest.strip_suffix(')')?;
    Some((fname.to_string(), format!(":{inner}")))
}

/// Parses an `Eimg_RRDNamesList` node into its ordered list of `(file_name, node_path)` entries
/// (e.g. `("internal.img", ":Layer_1:_ss_2_")`).
fn parse_rrd_names_list(file: &RawBackend, node: &Node) -> Result<Vec<(String, String)>> {
    let size = (node.data_size as usize).min(MAX_METADATA_NODE_BYTES);
    if size < 16 {
        return Ok(Vec::new());
    }
    let avail = usize::try_from(file.len().saturating_sub(u64::from(node.data))).unwrap_or(0);
    let b = file.read_vec(u64::from(node.data), size.min(avail), "RRDNamesList metadata")?;
    let u32_of = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
    let Some(alg_len) = u32_of(0).map(|v| v as usize) else { return Ok(Vec::new()) };
    let Some(list_hdr) = 8usize.checked_add(alg_len) else { return Ok(Vec::new()) };
    let Some(count) = u32_of(list_hdr).map(|v| (v as usize).min(256)) else { return Ok(Vec::new()) };
    let mut cursor = match list_hdr.checked_add(8) {
        Some(c) => c,
        None => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let Some(slen) = u32_of(cursor).map(|v| v as usize) else { break };
        let Some(sstart) = cursor.checked_add(8) else { break };
        let Some(send) = sstart.checked_add(slen) else { break };
        if send > b.len() {
            break;
        }
        let raw = c_string(&b[sstart..send]);
        if let Some(entry) = parse_rrd_name_entry(&raw) {
            out.push(entry);
        }
        cursor = send;
    }
    Ok(out)
}

/// Discovers per-band named overviews listed in `Eimg_RRDNamesList` (internal or external
/// `.rrd` / `.aux`), in listed order (GDAL 3.13.3 `hfaband.cpp`). Each overview layer retains its
/// own native `Eimg_NonInitializedValue` (or `None`) for unallocated-block decoding; base-band
/// nodata inheritance applies only when reporting overview metadata.
#[allow(clippy::too_many_arguments)]
fn discover_named_hfa_overviews(
    file: &Arc<RawBackend>,
    root: &Node,
    layer_children: &[Vec<Node>],
    base_path: Option<&Path>,
    sidecars_allowed: bool,
    ige_cache: &mut HashMap<PathBuf, Arc<RawBackend>>,
    inputs: &mut Vec<String>,
) -> Result<Vec<Vec<HfaBandLayer>>> {
    let mut ext_hfa_cache: HashMap<PathBuf, (Arc<RawBackend>, Node)> = HashMap::new();
    let mut per_band: Vec<Vec<HfaBandLayer>> = Vec::with_capacity(layer_children.len());
    for children in layer_children {
        let mut band_ovrs = Vec::new();
        if let Some(rrd_node) = children.iter().find(|c| c.kind == "Eimg_RRDNamesList") {
            for (ref_file, node_path) in parse_rrd_names_list(file, rrd_node)? {
                let target = resolve_hfa_overview_target(
                    file,
                    root,
                    base_path,
                    &ref_file,
                    &node_path,
                    sidecars_allowed,
                    &mut ext_hfa_cache,
                    inputs,
                )?;
                let Some(OverviewTarget { file: ov_file, node: ov_node, path: ov_path }) = target else { continue };
                let ov_children = ov_file.children(&ov_node)?;
                if let Ok(layer) = parse_band_layer(&ov_file, &ov_node, &ov_children, ov_path.as_deref(), ige_cache, inputs) {
                    band_ovrs.push(layer);
                }
            }
        }
        per_band.push(band_ovrs);
    }
    Ok(per_band)
}

/// Fills any band whose overview list is still empty from direct `Eimg_Layer_SubSample` children,
/// stably sorted by decreasing width (GDAL 3.13.3 `hfaband.cpp`).
fn discover_direct_subsamples_for_empty_bands(
    file: &Arc<RawBackend>,
    layer_children: &[Vec<Node>],
    base_path: Option<&Path>,
    ige_cache: &mut HashMap<PathBuf, Arc<RawBackend>>,
    inputs: &mut Vec<String>,
    per_band: &mut [Vec<HfaBandLayer>],
) -> Result<()> {
    for (bi, children) in layer_children.iter().enumerate() {
        if !per_band[bi].is_empty() {
            continue;
        }
        for sub in children.iter().filter(|c| c.kind == "Eimg_Layer_SubSample") {
            let sub_children = file.children(sub)?;
            if let Ok(layer) = parse_band_layer(file, sub, &sub_children, base_path, ige_cache, inputs) {
                per_band[bi].push(layer);
            }
        }
        per_band[bi].sort_by_key(|a| std::cmp::Reverse(a.cols));
    }
    Ok(())
}

/// Discovers per-band native HFA overviews for `layer_children` in GDAL 3.13.3's exact order:
/// 1. `Eimg_RRDNamesList` entries (internal or external `.rrd` / `.aux`), in listed order.
/// 2. Per band whose `RRDNamesList` yielded none: direct `Eimg_Layer_SubSample` children, stably
///    sorted by decreasing width.
#[allow(clippy::too_many_arguments)]
fn discover_hfa_overviews(
    file: &Arc<RawBackend>,
    root: &Node,
    layer_children: &[Vec<Node>],
    base_path: Option<&Path>,
    data_type: DataType,
    complex: bool,
    sidecars_allowed: bool,
    ige_cache: &mut HashMap<PathBuf, Arc<RawBackend>>,
    inputs: &mut Vec<String>,
) -> Result<Vec<HfaOverviewLevel>> {
    let mut per_band = discover_named_hfa_overviews(file, root, layer_children, base_path, sidecars_allowed, ige_cache, inputs)?;
    discover_direct_subsamples_for_empty_bands(file, layer_children, base_path, ige_cache, inputs, &mut per_band)?;
    Ok(assemble_overview_levels(per_band, data_type, complex))
}

struct OverviewTarget {
    file: Arc<RawBackend>,
    node: Node,
    path: Option<PathBuf>,
}

enum ExternalLookup {
    Found(OverviewTarget),
    /// The dependent file opened as a valid HFA file, but did not contain the requested node.
    MissingNode,
    /// The dependent file could not be opened as an HFA file (missing, unreadable, or corrupt).
    Unopenable,
}

fn open_external_overview_target(
    ext_path: PathBuf,
    node_path: &str,
    ext_cache: &mut HashMap<PathBuf, (Arc<RawBackend>, Node)>,
    inputs: &mut Vec<String>,
) -> Result<ExternalLookup> {
    let (ext_file, ext_root) = match ext_cache.get(&ext_path) {
        Some((f, r)) => (Arc::clone(f), r.clone()),
        None => {
            let Ok(f) = RawBackend::open_file(&ext_path) else {
                return Ok(ExternalLookup::Unopenable);
            };
            let Ok(r) = f.root_node() else {
                return Ok(ExternalLookup::Unopenable);
            };
            let p_str = ext_path.to_string_lossy().into_owned();
            if !inputs.contains(&p_str) {
                inputs.push(p_str);
            }
            ext_cache.insert(ext_path.clone(), (Arc::clone(&f), r.clone()));
            (f, r)
        }
    };
    let found = match ext_file.find_by_path(&ext_root, node_path) {
        Ok(found) => found,
        Err(error) if error.is_resource_refusal() => return Err(error),
        Err(_) => return Ok(ExternalLookup::MissingNode),
    };
    let Some(node) = found else {
        return Ok(ExternalLookup::MissingNode);
    };
    Ok(ExternalLookup::Found(OverviewTarget { file: ext_file, node, path: Some(ext_path) }))
}

#[allow(clippy::too_many_arguments)]
fn resolve_hfa_overview_target(
    self_file: &Arc<RawBackend>,
    self_root: &Node,
    base_path: Option<&Path>,
    ref_file: &str,
    node_path: &str,
    sidecars_allowed: bool,
    ext_cache: &mut HashMap<PathBuf, (Arc<RawBackend>, Node)>,
    inputs: &mut Vec<String>,
) -> Result<Option<OverviewTarget>> {
    let ref_base = cross_platform_basename(ref_file);
    let self_name = base_path.and_then(|p| p.file_name()).and_then(|s| s.to_str());
    let is_self_name = match (ref_base, self_name) {
        (Some(r), Some(s)) => r.eq_ignore_ascii_case(s),
        _ => base_path.is_none(),
    };
    if is_self_name && let Some(node) = self_file.find_by_path(self_root, node_path)? {
        return Ok(Some(OverviewTarget { file: Arc::clone(self_file), node, path: base_path.map(Path::to_path_buf) }));
    }
    let Some(img_path) = base_path else {
        // In-memory bytes can still resolve internal overviews even when the header holds a file
        // name different from the caller's label.
        if let Some(node) = self_file.find_by_path(self_root, node_path)? {
            return Ok(Some(OverviewTarget { file: Arc::clone(self_file), node, path: None }));
        }
        return Ok(None);
    };
    let ref_ext = ref_base.and_then(|b| Path::new(b).extension()).and_then(|e| e.to_str());
    let base_ext = img_path.extension().and_then(|e| e.to_str());
    if sidecars_allowed {
        // GDAL 3.13.3 (`hfaopen.cpp` / `hfaband.cpp`): try the exact referenced dependent file
        // first unless its filename matched `self_name` above. If it opens as a valid HFA file
        // without the requested node, do not fall through to sibling recovery; only retry when
        // the file is missing or cannot be opened as HFA.
        if let Some(base) = ref_base {
            let dir = img_path.parent().unwrap_or_else(|| Path::new(""));
            let direct = dir.join(base);
            if direct.is_file() && direct != img_path {
                match open_external_overview_target(direct, node_path, ext_cache, inputs)? {
                    ExternalLookup::Found(target) => return Ok(Some(target)),
                    ExternalLookup::MissingNode => return Ok(None),
                    ExternalLookup::Unopenable => {}
                }
            }
        }
        // Missing/unopenable named-file recovery: GDAL retries the current basename with `.rrd`
        // regardless of the referenced file's extension.
        let rrd_path = common::sibling(img_path, "rrd");
        if rrd_path.is_file()
            && rrd_path != img_path
            && let ExternalLookup::Found(target) = open_external_overview_target(rrd_path, node_path, ext_cache, inputs)?
        {
            return Ok(Some(target));
        }
    }
    // Renamed internal overview file: only after any enabled exact external reference (and
    // sibling `.rrd` recovery) is unavailable, fall back to the local file when extensions match.
    if ref_ext.zip(base_ext).is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && let Some(node) = self_file.find_by_path(self_root, node_path)?
    {
        return Ok(Some(OverviewTarget { file: Arc::clone(self_file), node, path: Some(img_path.to_path_buf()) }));
    }
    if sidecars_allowed
        && let Some(ext) = ref_ext
        && !ext.eq_ignore_ascii_case("rrd")
    {
        let sib = common::sibling(img_path, ext);
        if sib.is_file()
            && sib != img_path
            && let ExternalLookup::Found(target) = open_external_overview_target(sib, node_path, ext_cache, inputs)?
        {
            return Ok(Some(target));
        }
    }
    Ok(None)
}

/// Checks an HFA `.aux` sidecar (written by GDAL when `USE_RRD=YES` on a read-only `.img`) for
/// overviews when the `.img` itself carries none. Matches GDAL 3.13.3 (`hfaband.cpp`): named
/// `Eimg_RRDNamesList` overviews first, then sibling `.rrd` direct subsamples under the matching
/// layer name, and unnamed direct `.aux` subsamples only as a fallback when `.rrd` provides none.
fn discover_aux_overviews(
    img_path: &Path,
    nbands: usize,
    data_type: DataType,
    complex: bool,
    ige_cache: &mut HashMap<PathBuf, Arc<RawBackend>>,
    inputs: &mut Vec<String>,
) -> Result<Vec<HfaOverviewLevel>> {
    let aux_path = common::sibling(img_path, "aux");
    if !aux_path.is_file() || !is_hfa(&aux_path) {
        return Ok(Vec::new());
    }
    let Ok(aux_file) = RawBackend::open_file(&aux_path) else { return Ok(Vec::new()) };
    let Ok(aux_root) = aux_file.root_node() else { return Ok(Vec::new()) };
    let Ok(root_children) = aux_file.children(&aux_root) else { return Ok(Vec::new()) };
    let aux_layers: Vec<Node> = root_children.into_iter().filter(|n| n.kind == "Eimg_Layer").collect();
    if aux_layers.len() != nbands {
        return Ok(Vec::new());
    }
    let mut aux_layer_children = Vec::with_capacity(aux_layers.len());
    for l in &aux_layers {
        aux_layer_children.push(aux_file.children(l)?);
    }
    let mut aux_inputs = Vec::new();
    // 1. Named `Eimg_RRDNamesList` overviews in `.aux`.
    let mut per_band =
        discover_named_hfa_overviews(&aux_file, &aux_root, &aux_layer_children, Some(&aux_path), true, ige_cache, &mut aux_inputs)?;
    // 2. For each band without named AUX overviews, probe the sibling `.rrd` under the matching
    //    layer name before considering unnamed direct `.aux` subsamples (GDAL 3.13.3 `hfaband.cpp`).
    let mut used_rrd = false;
    let rrd_path = common::sibling(img_path, "rrd");
    if per_band.iter().any(Vec::is_empty)
        && rrd_path.is_file()
        && is_hfa(&rrd_path)
        && let Ok(rrd_file) = RawBackend::open_file(&rrd_path)
        && let Ok(rrd_root) = rrd_file.root_node()
    {
        for (bi, aux_layer) in aux_layers.iter().enumerate() {
            if !per_band[bi].is_empty() {
                continue;
            }
            if let Ok(Some(rrd_layer)) = rrd_file.find_by_path(&rrd_root, &aux_layer.name)
                && let Ok(rrd_children) = rrd_file.children(&rrd_layer)
            {
                for sub in rrd_children.iter().filter(|c| c.kind == "Eimg_Layer_SubSample") {
                    let Ok(sub_children) = rrd_file.children(sub) else { continue };
                    if let Ok(layer) = parse_band_layer(&rrd_file, sub, &sub_children, Some(&rrd_path), ige_cache, &mut aux_inputs) {
                        per_band[bi].push(layer);
                    }
                }
            }
            if !per_band[bi].is_empty() {
                used_rrd = true;
                per_band[bi].sort_by_key(|a| std::cmp::Reverse(a.cols));
            }
        }
    }
    // 3. Fallback: unnamed direct `Eimg_Layer_SubSample` children in `.aux` for any band that
    //    neither `.aux` `RRDNamesList` nor `.rrd` filled.
    if per_band.iter().any(Vec::is_empty) {
        discover_direct_subsamples_for_empty_bands(
            &aux_file,
            &aux_layer_children,
            Some(&aux_path),
            ige_cache,
            &mut aux_inputs,
            &mut per_band,
        )?;
    }
    let levels = assemble_overview_levels(per_band, data_type, complex);
    if !levels.is_empty() {
        if used_rrd {
            let rrd_str = rrd_path.to_string_lossy().into_owned();
            if !aux_inputs.contains(&rrd_str) {
                aux_inputs.push(rrd_str);
            }
        }
        let aux_str = aux_path.to_string_lossy().into_owned();
        if !inputs.contains(&aux_str) {
            inputs.push(aux_str);
        }
        for p in aux_inputs {
            if !inputs.contains(&p) {
                inputs.push(p);
            }
        }
    }
    Ok(levels)
}

fn assemble_overview_levels(mut per_band: Vec<Vec<HfaBandLayer>>, data_type: DataType, complex: bool) -> Vec<HfaOverviewLevel> {
    let min_levels = per_band.iter().map(Vec::len).min().unwrap_or(0);
    if min_levels == 0 {
        return Vec::new();
    }
    // Drain in order across all bands.
    let mut transposed: Vec<Vec<HfaBandLayer>> = (0..min_levels).map(|_| Vec::with_capacity(per_band.len())).collect();
    for band_ovrs in &mut per_band {
        for (lvl_idx, layer) in band_ovrs.drain(..min_levels).enumerate() {
            transposed[lvl_idx].push(layer);
        }
    }
    let mut out = Vec::with_capacity(min_levels);
    for bands in transposed {
        let (w, h) = (bands[0].cols, bands[0].rows);
        if w == 0 || h == 0 {
            continue;
        }
        let compatible = bands
            .iter()
            .all(|l| l.cols == w && l.rows == h && l.pixel_type.data_type() == data_type && l.pixel_type.is_complex() == complex);
        if !compatible {
            continue;
        }
        let sample_bits = uniform_sample_bits(&bands);
        out.push(HfaOverviewLevel { width: w, height: h, bands, sample_bits });
    }
    out
}

fn uniform_sample_bits(layers: &[HfaBandLayer]) -> Option<u16> {
    let first = layers.first()?.pixel_type.sample_bits()?;
    layers.iter().all(|l| l.pixel_type.sample_bits() == Some(first)).then_some(first)
}

/// Attaches a local GeoTIFF `.ovr` sidecar in GDAL's IFD order when no HFA overviews exist.
fn attach_external_ovr(
    img_path: &Path,
    component_bands: usize,
    data_type: DataType,
    complex: bool,
    inputs: &mut Vec<String>,
) -> Result<Option<ExternalOvr>> {
    let ovr = crate::cog::ovr_path(img_path);
    if !ovr.is_file() {
        return Ok(None);
    }
    if crate::formats::check_driver_allowed("GTiff", &ovr.to_string_lossy(), crate::formats::Kind::Raster).is_err() {
        return Ok(None);
    }
    let Some(mut reader) = crate::cog::open_ovr(&ovr, (component_bands, data_type, complex), crate::TiffReadLimits::from_config)? else {
        return Ok(None);
    };
    reader.find_sidecar_mask(&ovr.to_string_lossy())?;
    for f in reader.file_list()? {
        if !inputs.contains(&f) {
            inputs.push(f);
        }
    }
    // Preserve the `.ovr` file's IFD order (GDAL 3.13.3's overview order): IFD 0 is the first
    // overview, followed by each sub-IFD ordered by its original IFD index.
    let mut indexed: Vec<(usize, (usize, usize), Option<usize>)> = Vec::new();
    indexed.push((0, (reader.width(), reader.height()), None));
    for (j, size) in reader.overviews().into_iter().enumerate() {
        let ifd = reader.tiff_overview_ifd(j).map_or(j + 1, |(_, ifd)| ifd);
        indexed.push((ifd, size, Some(j)));
    }
    indexed.sort_by_key(|(ifd, _, _)| *ifd);
    let levels = indexed.into_iter().map(|(_, size, idx)| (size, idx)).collect();
    Ok(Some(ExternalOvr { reader: Mutex::new(reader), levels }))
}

/// Opens an HFA file from `file` (and optional local `base_path`), parsing headers, block indices,
/// georeferencing, CRS, and (when `discover_overviews` is true) overviews without reading any
/// pixel blocks.
fn open_source(
    file: Arc<RawBackend>,
    base_path: Option<&Path>,
    check_whole_mem: bool,
    discover_overviews: bool,
) -> Result<(HfaInner, RasterDataset)> {
    let root = file.root_node()?;
    let root_children = file.children(&root)?;
    let layer_nodes: Vec<Node> = root_children.iter().filter(|n| n.kind == "Eimg_Layer").cloned().collect();
    let first = layer_nodes.first().ok_or_else(|| bad("no raster layer"))?;

    let mut first_hdr = [0u8; 20];
    file.read_at(u64::from(first.data), &mut first_hdr)?;
    let cols = u32::from_le_bytes([first_hdr[0], first_hdr[1], first_hdr[2], first_hdr[3]]) as usize;
    let rows = u32::from_le_bytes([first_hdr[4], first_hdr[5], first_hdr[6], first_hdr[7]]) as usize;
    let first_pt = HfaPixelType::from_ept(u16::from_le_bytes([first_hdr[10], first_hdr[11]]))?;
    let data_type = first_pt.data_type();
    let complex = first_pt.is_complex();
    let component_bands = crate::declared::component_band_count(layer_nodes.len(), complex)?;

    // What the header declares, before any block is read (see `crate::declared`).
    crate::declared::check(cols, rows, component_bands, data_type, complex)?;

    if check_whole_mem {
        let n = fallible::len(&[cols, rows], "the Imagine raster")?;
        let total = fallible::len(&[n, component_bands], "the Imagine raster")?;
        // A resource refusal, which the GDAL fallback does not retry.
        fallible::check_usable(total.checked_mul(data_type.size_bytes()), || {
            format!("Imagine: a raster of {cols} x {rows} x {component_bands}")
        })
        .map_err(Error::ResourceLimit)?;
    }

    let mut inputs = Vec::new();
    if let Some(p) = base_path {
        inputs.push(p.to_string_lossy().into_owned());
    }
    let mut ige_cache = HashMap::new();
    let mut layer_children = Vec::with_capacity(layer_nodes.len());
    let mut base_layers = Vec::with_capacity(layer_nodes.len());
    let mut geo_transform = None;
    let mut color_table = Vec::new();
    let mut band_metadata = Vec::with_capacity(layer_nodes.len());

    for (layer_idx, layer_node) in layer_nodes.iter().enumerate() {
        let children = file.children(layer_node)?;
        let parsed = parse_band_layer(&file, layer_node, &children, base_path, &mut ige_cache, &mut inputs)?;
        if (parsed.cols, parsed.rows) != (cols, rows) {
            return Err(Error::Unsupported("Imagine layers of different sizes are not supported".into()));
        }
        if parsed.pixel_type.data_type() != data_type || parsed.pixel_type.is_complex() != complex {
            return Err(Error::Unsupported("Imagine layers of different types are not supported".into()));
        }
        let (palette, rat) = read_descriptor_table(&file, &children, parsed.layer_type)?;
        // GDAL sets the `GDAL_MetaData` items, then the layer type over them.
        let mut items = gdal_metadata(&file, &children);
        if let Some(lt) = match parsed.layer_type {
            0 => Some("thematic"),
            1 => Some("athematic"),
            _ => None,
        } {
            common::set_metadata_items(&mut items, &[("LAYER_TYPE".to_string(), lt.to_string())]);
        }
        let color_interp = if !palette.is_empty() { Some("Palette".to_string()) } else { None };
        let band_color_table = if layer_idx == 0 {
            if !palette.is_empty() {
                color_table = palette;
            }
            Vec::new()
        } else {
            palette
        };
        band_metadata.push(BandMetadata {
            description: (!layer_node.name.is_empty()).then(|| layer_node.name.clone()),
            color_interp,
            items,
            color_table: band_color_table,
            rat,
            ..Default::default()
        });
        if geo_transform.is_none() {
            geo_transform = parse_geotransform(&file, &children)?;
        }
        layer_children.push(children);
        base_layers.push(parsed);
    }

    let overviews = if discover_overviews {
        let sidecars_allowed = !crate::config::sidecars_disabled();
        let mut hfa_overviews = discover_hfa_overviews(
            &file,
            &root,
            &layer_children,
            base_path,
            data_type,
            complex,
            sidecars_allowed,
            &mut ige_cache,
            &mut inputs,
        )?;
        if hfa_overviews.is_empty()
            && sidecars_allowed
            && let Some(p) = base_path
        {
            hfa_overviews = discover_aux_overviews(p, base_layers.len(), data_type, complex, &mut ige_cache, &mut inputs)?;
        }
        if !hfa_overviews.is_empty() {
            Overviews::Hfa(hfa_overviews)
        } else if sidecars_allowed
            && let Some(p) = base_path
            && let Some(ovr) = attach_external_ovr(p, component_bands, data_type, complex, &mut inputs)?
        {
            Overviews::Ovr(ovr)
        } else {
            Overviews::Hfa(Vec::new())
        }
    } else {
        Overviews::Hfa(Vec::new())
    };

    let crs = read_pe_string(&file, &root_children, &layer_children).unwrap_or_default();
    let has_geotransform = geo_transform.is_some();
    let gt = geo_transform.unwrap_or(common::NO_GEOTRANSFORM);
    let first_nodata = base_layers[0].nodata;
    let uniform_nodata = base_layers.iter().all(|l| same_nodata(l.nodata, first_nodata));
    let base_sample_bits = uniform_sample_bits(&base_layers);
    let block_size = (base_layers[0].bw, base_layers[0].bh);

    // Build header dataset without allocating pixels.
    let raster = if gt[2] == 0.0 && gt[4] == 0.0 {
        common::raster_header(cols, rows, component_bands, data_type, gt, crs, first_nodata)?
    } else {
        // Rotated geotransform: build with default axis-aligned header, then attach full affine.
        common::raster_header(cols, rows, component_bands, data_type, common::NO_GEOTRANSFORM, crs, first_nodata)?
    };
    let mut header = RasterDataset::with_driver(raster, RasterDriver::HFA, first_nodata.is_some());
    header.complex = complex;
    header.geotransform_present = Some(has_geotransform);
    if has_geotransform {
        header.set_geo_transform(gt);
    }
    if !uniform_nodata {
        let mut bn = Vec::with_capacity(component_bands);
        for l in &base_layers {
            bn.push(l.nodata);
            if complex {
                bn.push(l.nodata);
            }
        }
        header.band_nodata = bn;
    }
    if let Some(bits) = base_sample_bits {
        header.set_sample_bits(bits);
    }
    header.color_table = color_table;
    header.band_metadata = band_metadata;
    header.raster.metadata = gdal_metadata(&file, &root_children);

    let inner = HfaInner { base: base_layers, data_type, complex, base_sample_bits, block_size, has_geotransform, overviews, inputs };
    Ok((inner, header))
}

fn same_nodata(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y || (x.is_nan() && y.is_nan()),
        _ => false,
    }
}

/// Opens a local Imagine file for lazy window and overview reads. `None` when the path is not a
/// local Imagine file.
pub(crate) fn open_lazy(path: &str) -> Option<Result<LazyRaster>> {
    use crate::vfs::Location;
    let Location::Local(p) = Location::parse(path) else {
        return None;
    };
    if !is_hfa(&p) {
        return None;
    }
    if let Err(e) = super::check_recognised(RasterDriver::HFA, path) {
        return Some(Err(e));
    }
    let result = open_lazy_path(&p, path);
    #[cfg(feature = "gdal")]
    let result = crate::dataset::gdal_fallback(path, result, |p| crate::gdal_backend::open_raster(p).map(LazyRaster::from));
    Some(result)
}

fn open_lazy_path(path: &Path, raw_path: &str) -> Result<LazyRaster> {
    let file = RawBackend::open_file(path)?;
    let (mut inner, mut header) = open_source(file, Some(path), false, true)?;
    if let Some(pam_path) = super::nodata::apply_pam(raw_path, &mut header) {
        let pam_str = pam_path.to_string_lossy().into_owned();
        if !inner.inputs.contains(&pam_str) {
            inner.inputs.push(pam_str);
        }
    }
    inner.has_geotransform = header.geotransform_present.unwrap_or(false);
    Ok(LazyRaster::from_source(header, Box::new(HfaWindow { inner: Arc::new(inner) })))
}

/// Opens an Imagine file held in memory for lazy window and internal-overview reads (native and
/// WebAssembly).
pub(crate) fn open_lazy_bytes(bytes: Vec<u8>) -> Result<LazyRaster> {
    let file = RawBackend::from_bytes(bytes);
    let (inner, header) = open_source(file, None, false, true)?;
    Ok(LazyRaster::from_source(header, Box::new(HfaWindow { inner: Arc::new(inner) })))
}

fn read_from_backend(file: Arc<RawBackend>, base_path: Option<&Path>) -> Result<RasterDataset> {
    let (inner, mut header) = open_source(file, base_path, true, false)?;
    let window = HfaWindow { inner: Arc::new(inner) };
    let all: Vec<usize> = (1..=header.raster.bands).collect();
    let full = Window::full(header.raster.cols, header.raster.rows);
    header.raster.data = window.read_level(0, full, &all)?;
    Ok(header)
}

/// Reads an Imagine file whole: every raster layer is a band (or two component bands for complex
/// layers). Skips optional overview discovery so an unreadable RRD sidecar or internal subsample
/// cannot block reading base pixels.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    read_from_backend(RawBackend::open_file(path)?, Some(path))
}

/// Reads an in-memory Imagine file whole, skipping optional overview discovery and enforcing
/// whole-raster memory checks (matching [`read`]).
pub(crate) fn read_bytes(bytes: Vec<u8>) -> Result<RasterDataset> {
    read_from_backend(RawBackend::from_bytes(bytes), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_run_length_blocks() {
        // min 10, 2 runs, values at offset 15, 8 bits: 3 x (10+1), 2 x (10+5).
        let mut b = Vec::new();
        b.extend(10u32.to_le_bytes());
        b.extend(2i32.to_le_bytes());
        b.extend(15i32.to_le_bytes());
        b.push(8);
        b.extend([3u8, 2]);
        b.extend([1u8, 5]);
        let mut out = vec![0u32; 5];
        uncompress_raw(&b, 5, &ClipRect { bw: 5, r0: 0, r1: 1, c0: 0, c1: 5 }, |_, c, v| out[c] = v).unwrap();
        assert_eq!(out, vec![11, 11, 11, 15, 15]);
        // Runs past the block's 4 values are cut at its end, as GDAL cuts them.
        let mut out = vec![0u32; 4];
        uncompress_raw(&b, 4, &ClipRect { bw: 4, r0: 0, r1: 1, c0: 0, c1: 4 }, |_, c, v| out[c] = v).unwrap();
        assert_eq!(out, vec![11, 11, 11, 15]);
    }

    #[test]
    fn decodes_signed_high_u32_and_f32_compressed_blocks() {
        // Signed i8 values [-120, 120]: GDAL stores min=120u32 and delta=16 for -120i8 (0x88=136).
        let mut b = Vec::new();
        b.extend(120u32.to_le_bytes());
        b.extend(2i32.to_le_bytes());
        b.extend(15i32.to_le_bytes());
        b.push(8);
        b.extend([2u8, 2]);
        b.extend([16u8, 0]);
        let mut out_i8 = vec![0i8; 4];
        uncompress_raw(&b, 4, &ClipRect { bw: 4, r0: 0, r1: 1, c0: 0, c1: 4 }, |_, c, v| out_i8[c] = v as u8 as i8).unwrap();
        assert_eq!(out_i8, vec![-120, -120, 120, 120]);

        // High u32 values [3_000_000_000, 3_000_000_010]: min > i32::MAX must not sign-extend.
        let mut b = Vec::new();
        b.extend(3_000_000_000u32.to_le_bytes());
        b.extend(2i32.to_le_bytes());
        b.extend(15i32.to_le_bytes());
        b.push(8);
        b.extend([2u8, 2]);
        b.extend([0u8, 10]);
        let mut out_u32 = vec![0u32; 4];
        uncompress_raw(&b, 4, &ClipRect { bw: 4, r0: 0, r1: 1, c0: 0, c1: 4 }, |_, c, v| out_u32[c] = v).unwrap();
        assert_eq!(out_u32, vec![3_000_000_000, 3_000_000_000, 3_000_000_010, 3_000_000_010]);

        // Float32 [-1.5, 3.25]: GDAL compresses raw IEEE-754 u32 bit patterns.
        let min_bits = 3.25f32.to_bits();
        let neg_delta = (-1.5f32).to_bits().wrapping_sub(min_bits);
        let mut b = Vec::new();
        b.extend(min_bits.to_le_bytes());
        b.extend(2i32.to_le_bytes());
        b.extend(15i32.to_le_bytes());
        b.push(32);
        b.extend([2u8, 2]);
        b.extend(neg_delta.to_be_bytes());
        b.extend(0u32.to_be_bytes());
        let mut out_f32 = vec![0.0f32; 4];
        uncompress_raw(&b, 4, &ClipRect { bw: 4, r0: 0, r1: 1, c0: 0, c1: 4 }, |_, c, v| out_f32[c] = f32::from_bits(v)).unwrap();
        assert_eq!(out_f32, vec![-1.5, -1.5, 3.25, 3.25]);
    }

    /// A 2 KB Imagine file of one Byte layer of `cols` x `rows` pixels in blocks of `bw` x `bh`,
    /// with a block index of `nblocks` entries, each pointing to the run-length compressed
    /// `block` (stored at byte 1500).
    fn imagine(cols: u32, rows: u32, bw: u32, bh: u32, nblocks: u32, block: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 2048];
        let put = |b: &mut Vec<u8>, at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
        put(&mut b, 0, b"EHFA_HEADER_TAG");
        put(&mut b, 16, &32u32.to_le_bytes());
        put(&mut b, 40, &100u32.to_le_bytes());
        // Nodes: next, child and data pointers, and the type name at +88.
        for (at, child, data, kind) in [(100, 300u32, 0u32, &b"root"[..]), (300, 500, 900, b"Eimg_Layer"), (500, 0, 1000, b"Edms_State")] {
            put(&mut b, at + 12, &child.to_le_bytes());
            put(&mut b, at + 16, &data.to_le_bytes());
            put(&mut b, at + 88, kind);
        }
        // The layer: width, height, layer type, pixel type 3 (Byte), block width and height.
        put(&mut b, 900, &cols.to_le_bytes());
        put(&mut b, 904, &rows.to_le_bytes());
        put(&mut b, 910, &3u16.to_le_bytes());
        put(&mut b, 912, &bw.to_le_bytes());
        put(&mut b, 916, &bh.to_le_bytes());
        // The block index: its count, then entries of offset, size, valid flag and compression.
        put(&mut b, 1000, &nblocks.to_le_bytes());
        put(&mut b, 1014, &nblocks.to_le_bytes());
        for k in 0..nblocks.min(30) as usize {
            let e = 1022 + 14 * k;
            put(&mut b, e + 2, &1500u32.to_le_bytes());
            put(&mut b, e + 6, &(block.len() as u32).to_le_bytes());
            put(&mut b, e + 10, &1u16.to_le_bytes());
            put(&mut b, e + 12, &1u16.to_le_bytes());
        }
        put(&mut b, 1500, block);
        b
    }

    /// A compressed block of 8-bit values stored as they are (no runs), each `min` more.
    fn packed_block(min: i32, values: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(min.to_le_bytes());
        b.extend((-1i32).to_le_bytes());
        b.extend(13i32.to_le_bytes());
        b.push(8);
        b.extend(values);
        b
    }

    fn read_temp_file(bytes: &[u8]) -> Result<RasterDataset> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("h.img");
        std::fs::write(&p, bytes).unwrap();
        read(&p)
    }

    #[test]
    fn a_raster_larger_than_memory_is_refused() {
        // 4294967295 x 4294967295 pixels in a 2 KB file: refused before allocating pixel memory.
        // Its bytes fit a 64-bit address space, so only the usable memory refuses them as a
        // resource; where `usable_memory` reads nothing (no `/proc`: macOS, Windows), the short
        // block index refuses the file instead.
        let e = read_temp_file(&imagine(u32::MAX, u32::MAX, 1, 1, 1, &packed_block(0, &[7]))).unwrap_err();
        if crate::usable_memory().is_some() || cfg!(target_pointer_width = "32") {
            assert!(e.is_resource_refusal(), "{e:?}");
        } else {
            assert!(e.to_string().contains("block entries"), "{e}");
        }
        // Same raster as UInt16 overflows even the 64-bit byte address space.
        let mut u16_huge = imagine(u32::MAX, u32::MAX, 1, 1, 1, &packed_block(0, &[7]));
        u16_huge[910..912].copy_from_slice(&5u16.to_le_bytes());
        let e_u16 = read_temp_file(&u16_huge).unwrap_err();
        assert!(e_u16.is_resource_refusal(), "{e_u16:?}");
        #[cfg(target_pointer_width = "64")]
        assert!(
            matches!(&e_u16, Error::ResourceLimit(m) if m == "Imagine: a raster of 4294967295 x 4294967295 x 1: more bytes than the address space holds"),
            "{e_u16:?}"
        );
        // 4096 x 4096 pixels in single-pixel blocks need 16777216 block entries, not 1: refused,
        // as GDAL 3.13.3 refuses a block index shorter than the raster's blocks.
        let e = read_temp_file(&imagine(1 << 12, 1 << 12, 1, 1, 1, &packed_block(0, &[7]))).unwrap_err();
        assert!(e.to_string().contains("block entries"), "{e}");
    }

    #[test]
    fn oversized_blocks_are_refused_and_decoded_only_inside_the_raster() {
        // Blocks of 4294967295 x 4294967295 and 65536 x 65536 pixels: more than the INT_MAX pixels
        // GDAL 3.13.3 allows.
        for size in [u32::MAX, 1 << 16] {
            let e = read_temp_file(&imagine(1, 1, size, size, 1, &packed_block(10, &[7]))).unwrap_err();
            assert!(e.to_string().contains("a block of"), "{e}");
        }
        // A 1 x 1 raster in a block of 4096 x 4096 pixels: only its first pixel is decoded
        // without allocating a 4096 x 4096 per-block buffer.
        let mut rle_one = Vec::new();
        rle_one.extend(10u32.to_le_bytes());
        rle_one.extend(1i32.to_le_bytes());
        rle_one.extend(14u32.to_le_bytes());
        rle_one.push(8);
        rle_one.extend([1u8, 7]);
        let ds = read_temp_file(&imagine(1, 1, 4096, 4096, 1, &rle_one)).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![17.0]);
        // A 2 x 2 raster in 2 x 1 blocks: the blocks of rows 0 and 1 both point to (11, 12).
        let ds = read_temp_file(&imagine(2, 2, 2, 1, 2, &packed_block(10, &[1, 2]))).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![11.0, 12.0, 11.0, 12.0]);
    }

    #[test]
    fn reads_uncompressed_blocks_clipped_to_the_raster() {
        // A 3 x 3 raster in 2 x 2 blocks, each the uncompressed (1, 2, 3, 4): the right column and
        // bottom row of blocks are cut to the raster.
        let mut b = imagine(3, 3, 2, 2, 4, &[1, 2, 3, 4]);
        for k in 0..4 {
            b[1022 + 14 * k + 12] = 0;
        }
        let ds = read_temp_file(&b).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![1.0, 2.0, 1.0, 3.0, 4.0, 3.0, 1.0, 2.0, 1.0]);
    }

    #[test]
    fn a_run_crossing_a_clipped_row_continues_on_the_next() {
        // A 3 x 2 raster in one 4 x 2 block (its last column outside): a run of 5 values covers
        // row 0 and the first pixel of row 1, then a run of 3 the rest.
        let mut block = Vec::new();
        block.extend(0i32.to_le_bytes());
        block.extend(2i32.to_le_bytes());
        block.extend(15i32.to_le_bytes());
        block.push(8);
        block.extend([5u8, 3]);
        block.extend([1u8, 2]);
        let ds = read_temp_file(&imagine(3, 2, 4, 2, 1, &block)).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![1.0, 1.0, 1.0, 1.0, 2.0, 2.0]);
    }

    #[test]
    fn runs_past_the_block_are_cut_at_its_end() {
        // A 2 x 1 block holding one run of 3 values: read as 2, as GDAL 3.13.3 reads them.
        let mut block = Vec::new();
        block.extend(0i32.to_le_bytes());
        block.extend(1i32.to_le_bytes());
        block.extend(14i32.to_le_bytes());
        block.push(8);
        block.push(3);
        block.push(9);
        let ds = read_temp_file(&imagine(2, 1, 2, 1, 1, &block)).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![9.0, 9.0]);
    }

    #[test]
    fn signed_i8_nodata_is_decoded_signed() {
        // A 1 x 1 signed 8-bit Imagine file whose Eimg_NonInitializedValue is -1i8 (0xFF).
        let mut b = imagine(1, 1, 1, 1, 1, &[0xFE]);
        // Layer pixel type: 4 = I8; block is uncompressed.
        b[910..912].copy_from_slice(&4u16.to_le_bytes());
        b[1022 + 12..1022 + 14].copy_from_slice(&0u16.to_le_bytes());
        // Link a second child (Eimg_NonInitializedValue) after Edms_State (node at 500).
        b[500..504].copy_from_slice(&1700u32.to_le_bytes());
        if b.len() < 2000 {
            b.resize(2000, 0);
        }
        // Node at 1700: data at 1900, data_size 28, kind = "Eimg_NonInitializedValue".
        b[1716..1720].copy_from_slice(&1900u32.to_le_bytes());
        b[1720..1724].copy_from_slice(&28u32.to_le_bytes());
        let kind = b"Eimg_NonInitializedValue";
        b[1788..1788 + kind.len()].copy_from_slice(kind);
        // BaseData at 1908: pixel type 4 (I8) at +8 (1916), value -1i8 (0xFF) at +12 (1920).
        b[1916..1918].copy_from_slice(&4u16.to_le_bytes());
        b[1920] = 0xFF;
        let ds = read_temp_file(&b).unwrap();
        assert_eq!(ds.nodata(), Some(-1.0));
        assert_eq!(ds.raster.data.to_f64_vec(), vec![-2.0]);
    }

    #[test]
    fn lazy_window_decodes_only_touched_blocks() {
        // 8 x 8 Byte raster in 2 x 2 blocks (4 x 4 = 16 blocks), each filled with its block id.
        let mut b = vec![0u8; 4096];
        let put = |b: &mut Vec<u8>, at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
        put(&mut b, 0, b"EHFA_HEADER_TAG");
        put(&mut b, 16, &32u32.to_le_bytes());
        put(&mut b, 40, &100u32.to_le_bytes());
        for (at, child, data, kind) in [(100, 300u32, 0u32, &b"root"[..]), (300, 500, 900, b"Eimg_Layer"), (500, 0, 1000, b"Edms_State")] {
            put(&mut b, at + 12, &child.to_le_bytes());
            put(&mut b, at + 16, &data.to_le_bytes());
            put(&mut b, at + 88, kind);
        }
        put(&mut b, 900, &8u32.to_le_bytes());
        put(&mut b, 904, &8u32.to_le_bytes());
        put(&mut b, 910, &3u16.to_le_bytes());
        put(&mut b, 912, &2u32.to_le_bytes());
        put(&mut b, 916, &2u32.to_le_bytes());
        put(&mut b, 1000, &16u32.to_le_bytes());
        put(&mut b, 1014, &16u32.to_le_bytes());
        for k in 0..16usize {
            let off = 2000 + k * 4;
            let e = 1022 + 14 * k;
            put(&mut b, e + 2, &(off as u32).to_le_bytes());
            put(&mut b, e + 6, &4u32.to_le_bytes());
            put(&mut b, e + 10, &1u16.to_le_bytes());
            put(&mut b, e + 12, &0u16.to_le_bytes());
            put(&mut b, off, &[(k + 1) as u8; 4]);
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tiled.img");
        std::fs::write(&p, &b).unwrap();

        HFA_BLOCKS_READ.with(|c| c.set(0));
        HFA_BYTES_READ.with(|c| c.set(0));
        let mut lazy = LazyRaster::open(p.to_str().unwrap()).unwrap();
        assert!(lazy.is_lazy());
        assert!(lazy.reads_by_window());
        assert_eq!(lazy.block_size(), Some((2, 2)));
        assert_eq!(HFA_BLOCKS_READ.with(|c| c.get()), 0);
        // Opening reads only the header and node tree, far less than the 4096-byte file.
        let open_bytes = HFA_BYTES_READ.with(|c| c.get());
        assert!(open_bytes > 0 && open_bytes < 1024, "open read {open_bytes} bytes");

        HFA_BLOCKS_READ.with(|c| c.set(0));
        HFA_BYTES_READ.with(|c| c.set(0));
        // Window (2, 2, 2, 2) touches ONLY block (1, 1) -> id = 1*4 + 1 + 1 = 6:
        // 1 descriptor (14 bytes) + 1 block (4 bytes) = 18 bytes.
        let win = lazy.read_window(Window::new(2, 2, 2, 2), &Default::default()).unwrap();
        assert_eq!(HFA_BLOCKS_READ.with(|c| c.get()), 1);
        assert_eq!(HFA_BYTES_READ.with(|c| c.get()), 18);
        assert_eq!(win.raster.data.to_f64_vec(), vec![6.0; 4]);

        HFA_BLOCKS_READ.with(|c| c.set(0));
        HFA_BYTES_READ.with(|c| c.set(0));
        // Window (1, 1, 2, 2) straddles 4 blocks: (0,0)=1, (1,0)=2, (0,1)=5, (1,1)=6:
        // 2 descriptor rows of 2 entries (2 * 28 = 56 bytes) + 4 blocks (16 bytes) = 72 bytes.
        let win2 = lazy.read_window(Window::new(1, 1, 2, 2), &Default::default()).unwrap();
        assert_eq!(HFA_BLOCKS_READ.with(|c| c.get()), 4);
        assert_eq!(HFA_BYTES_READ.with(|c| c.get()), 72);
        assert_eq!(win2.raster.data.to_f64_vec(), vec![1.0, 2.0, 5.0, 6.0]);

        // Also test in-memory lazy opening!
        let mut mem_lazy = crate::memory::open_raster_lazy_bytes(b, "tiled.img").unwrap();
        assert!(mem_lazy.is_lazy());
        assert_eq!(mem_lazy.block_size(), Some((2, 2)));
        let win_mem = mem_lazy.read_window(Window::new(1, 1, 2, 2), &Default::default()).unwrap();
        assert_eq!(win_mem.raster.data.to_f64_vec(), vec![1.0, 2.0, 5.0, 6.0]);
    }

    #[test]
    fn reduced_precision_packed_block_ignores_zero_data_offset() {
        // When `runs == -1`, GDAL 3.13.3 (`UncompressBlock`) starts reading packed values at byte
        // 13 even when `data_offset == 0`.
        let mut blk = Vec::new();
        blk.extend(10u32.to_le_bytes());
        blk.extend((-1i32).to_le_bytes());
        blk.extend(0u32.to_le_bytes()); // data_offset == 0
        blk.push(8);
        blk.extend([1u8, 2, 3, 4]);
        let ds = read_temp_file(&imagine(2, 2, 2, 2, 1, &blk)).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![11.0, 12.0, 13.0, 14.0]);
    }

    #[test]
    fn rejects_truncated_compressed_values() {
        let clip_2x2 = ClipRect { bw: 2, r0: 0, r1: 2, c0: 0, c1: 2 };
        let clip_9x1 = ClipRect { bw: 9, r0: 0, r1: 1, c0: 0, c1: 9 };

        // Reduced-precision (runs = -1, data_offset = 0, 8-bit) for 4 pixels, missing the 4th byte.
        let mut rp_8 = Vec::new();
        rp_8.extend(10u32.to_le_bytes());
        rp_8.extend((-1i32).to_le_bytes());
        rp_8.extend(0u32.to_le_bytes());
        rp_8.push(8);
        rp_8.extend([1u8, 2, 3]);
        assert!(uncompress_raw(&rp_8, 4, &clip_2x2, |_, _, _| {}).is_err());

        // Reduced-precision (runs = -1, 1-bit) for 9 pixels needs 2 bytes, only 1 present.
        let mut rp_1 = Vec::new();
        rp_1.extend(10u32.to_le_bytes());
        rp_1.extend((-1i32).to_le_bytes());
        rp_1.extend(13u32.to_le_bytes());
        rp_1.push(1);
        rp_1.push(0xFF);
        assert!(uncompress_raw(&rp_1, 9, &clip_9x1, |_, _, _| {}).is_err());

        // Run-length (runs = 2, 8-bit) with 2 counts and only 1 value byte.
        let mut rle_8 = Vec::new();
        rle_8.extend(10u32.to_le_bytes());
        rle_8.extend(2i32.to_le_bytes());
        rle_8.extend(15u32.to_le_bytes());
        rle_8.push(8);
        rle_8.extend([2u8, 2]);
        rle_8.push(1);
        assert!(uncompress_raw(&rle_8, 4, &clip_2x2, |_, _, _| {}).is_err());

        // Run-length (runs = 9, 1-bit) needs 2 packed value bytes, only 1 present.
        let mut rle_1 = Vec::new();
        rle_1.extend(10u32.to_le_bytes());
        rle_1.extend(9i32.to_le_bytes());
        rle_1.extend(22u32.to_le_bytes());
        rle_1.push(1);
        rle_1.extend([1u8; 9]);
        rle_1.push(0xFF);
        assert!(uncompress_raw(&rle_1, 9, &clip_9x1, |_, _, _| {}).is_err());

        // Run-length with data_offset past end / overflowing.
        let mut rle_ovf = Vec::new();
        rle_ovf.extend(10u32.to_le_bytes());
        rle_ovf.extend(1i32.to_le_bytes());
        rle_ovf.extend(u32::MAX.to_le_bytes());
        rle_ovf.push(8);
        rle_ovf.extend([4u8, 1]);
        assert!(uncompress_raw(&rle_ovf, 4, &clip_2x2, |_, _, _| {}).is_err());

        // Invalid negative run count (runs = -2).
        let mut neg_runs = Vec::new();
        neg_runs.extend(10u32.to_le_bytes());
        neg_runs.extend((-2i32).to_le_bytes());
        neg_runs.extend(15u32.to_le_bytes());
        neg_runs.push(8);
        neg_runs.extend([4u8, 1]);
        assert!(uncompress_raw(&neg_runs, 4, &clip_2x2, |_, _, _| {}).is_err());
    }

    /// Appends a 120-byte HFA node to `b` and returns its byte offset.
    fn push_test_node(b: &mut Vec<u8>, next: u32, child: u32, data: u32, data_size: u32, name: &[u8], kind: &[u8]) -> u32 {
        let off = b.len() as u32;
        b.resize(b.len() + NODE_HEADER_LEN, 0);
        let at = off as usize;
        b[at..at + 4].copy_from_slice(&next.to_le_bytes());
        b[at + 12..at + 16].copy_from_slice(&child.to_le_bytes());
        b[at + 16..at + 20].copy_from_slice(&data.to_le_bytes());
        b[at + 20..at + 24].copy_from_slice(&data_size.to_le_bytes());
        b[at + 24..at + 24 + name.len()].copy_from_slice(name);
        b[at + 88..at + 88 + kind.len()].copy_from_slice(kind);
        off
    }

    /// A `GDAL_MetaData` table of `columns` (name, `Edsc_Column` data type, value bytes at the
    /// column's data pointer, `maxNumChars`) and `rows` rows; returns the file and the table node.
    fn gdal_metadata_table(rows: u32, columns: &[(&str, u16, &[u8], i32)]) -> (Arc<RawBackend>, Node) {
        let mut b = vec![0u8; 16];
        let table_data = b.len() as u32;
        b.extend(rows.to_le_bytes());
        let mut next = 0;
        for (name, data_type, value, max_chars) in columns.iter().rev() {
            let value_at = b.len() as u32;
            b.extend_from_slice(value);
            let column_at = b.len() as u32;
            b.extend(1u32.to_le_bytes());
            b.extend(if value.is_empty() { 0 } else { value_at }.to_le_bytes());
            b.extend(data_type.to_le_bytes());
            b.extend(max_chars.to_le_bytes());
            next = push_test_node(&mut b, next, 0, column_at, 14, name.as_bytes(), b"Edsc_Column");
        }
        let bin = push_test_node(&mut b, next, 0, 0, 0, b"#Bin_Function#", b"Edsc_BinFunction");
        let table = push_test_node(&mut b, 0, bin, table_data, 4, b"gdal_metadata", b"Edsc_Table");
        let file = RawBackend::from_bytes(b);
        let node = file.node(table).unwrap();
        (file, node)
    }

    #[test]
    fn gdal_metadata_reads_string_columns_as_gdal_does() {
        let (file, table) = gdal_metadata_table(
            1,
            &[
                ("ZED", 3, b"last\0", 5),
                ("#Hidden", 3, b"no\0", 3),
                ("number", 0, b"\x01\0\0\0", 4),
                ("Key", 3, b"first\0", 6),
                // Read up to `maxNumChars - 1` bytes, without the NUL a writer may leave out.
                ("Cut", 3, b"abcdef", 4),
                ("key", 3, b"second\0", 7),
                ("Empty", 3, b"ignored", 0),
                // A column without data is skipped.
                ("Gone", 3, b"", 8),
            ],
        );
        assert_eq!(
            gdal_metadata(&file, &[table]),
            [("Cut", "abc"), ("Empty", ""), ("key", "second"), ("ZED", "last")].map(|(k, v)| (k.to_string(), v.to_string()))
        );
        // A table of other than one row holds no items, as GDAL reads it.
        let (file, table) = gdal_metadata_table(2, &[("Key", 3, b"v\0", 2)]);
        assert!(gdal_metadata(&file, &[table]).is_empty());
    }

    #[test]
    fn projection_x_takes_priority_over_generic_emif_string() {
        let wgs84 = b"GEOGCS[\"WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433],AUTHORITY[\"EPSG\",\"4326\"]]\0";
        let utm17n = b"PROJCS[\"WGS 84 / UTM zone 17N\",GEOGCS[\"WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"latitude_of_origin\",0],PARAMETER[\"central_meridian\",-81],PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],PARAMETER[\"false_northing\",0],UNIT[\"metre\",1],AUTHORITY[\"EPSG\",\"32617\"]]\0";

        // Case 1: direct `Emif_String` appears BEFORE direct `ProjectionX` under `Layer_1`.
        let mut b = imagine(2, 2, 2, 2, 1, &packed_block(0, &[1, 2, 3, 4]));
        let wgs_off = b.len() as u32;
        b.extend_from_slice(wgs84);
        let utm_off = b.len() as u32;
        b.extend_from_slice(utm17n);
        let proj_node = push_test_node(&mut b, 0, 0, utm_off, utm17n.len() as u32, b"ProjectionX", b"Eprj_MapProjection842");
        let emif_node = push_test_node(&mut b, proj_node, 0, wgs_off, wgs84.len() as u32, b"Comment", b"Emif_String");
        // Link after Edms_State (node at 500): Edms_State -> Comment (Emif_String) -> ProjectionX.
        b[500..504].copy_from_slice(&emif_node.to_le_bytes());

        let ds = read_bytes(b).unwrap();
        assert_eq!(ds.crs().epsg, Some(32617));

        // Case 2: direct `Emif_String` appears on `Layer_1`, while `ProjectionX` is nested inside
        // a metadata container child of `Layer_1`.
        let mut b2 = imagine(2, 2, 2, 2, 1, &packed_block(0, &[1, 2, 3, 4]));
        let wgs_off2 = b2.len() as u32;
        b2.extend_from_slice(wgs84);
        let utm_off2 = b2.len() as u32;
        b2.extend_from_slice(utm17n);
        let nested_proj = push_test_node(&mut b2, 0, 0, utm_off2, utm17n.len() as u32, b"ProjectionX", b"Eprj_MapProjection842");
        let container = push_test_node(&mut b2, 0, nested_proj, 0, 0, b"MetaBox", b"MetaContainer");
        let emif_node2 = push_test_node(&mut b2, container, 0, wgs_off2, wgs84.len() as u32, b"Comment", b"Emif_String");
        b2[500..504].copy_from_slice(&emif_node2.to_le_bytes());

        let ds2 = read_bytes(b2).unwrap();
        assert_eq!(ds2.crs().epsg, Some(32617));
    }

    #[test]
    fn rrd_name_entry_splits_at_paren_colon_preserving_filename_parens() {
        assert_eq!(
            parse_rrd_name_entry("scene (2025).img(:Layer_1:_ss_4_)"),
            Some(("scene (2025).img".to_string(), ":Layer_1:_ss_4_".to_string()))
        );
        assert_eq!(parse_rrd_name_entry("a(b)(c).rrd(:Layer_2:_ss_2_)"), Some(("a(b)(c).rrd".to_string(), ":Layer_2:_ss_2_".to_string())));
        assert_eq!(parse_rrd_name_entry("scene (2025).img"), None);
        assert_eq!(parse_rrd_name_entry("scene.img(:Layer_1:_ss_4_"), None);
    }

    #[test]
    fn nested_crs_search_caps_sibling_reads_at_visit_budget() {
        // Control fixture: same HFA structure with an empty `BigMeta` container (0 dummy
        // siblings), measuring baseline non-walk header/root/layer/container bytes read.
        let mut control = imagine(2, 2, 2, 2, 1, &packed_block(0, &[1, 2, 3, 4]));
        let empty_container = push_test_node(&mut control, 0, 0, 0, 0, b"BigMeta", b"MetaContainer");
        control[300..304].copy_from_slice(&empty_container.to_le_bytes());

        HFA_BYTES_READ.with(|c| c.set(0));
        let control_lazy = open_lazy_bytes(control).unwrap();
        let baseline_bytes = HFA_BYTES_READ.with(|c| c.get());
        assert!(control_lazy.crs().epsg.is_none() && control_lazy.crs().wkt.is_none());

        // Attach a metadata container with 5,000 sibling dummy nodes under root (600 KB of node
        // headers) and no CRS anywhere. `read_pe_string` must stop reading siblings at the 4,096
        // visit budget instead of collecting all 5,000 siblings first.
        let mut b = imagine(2, 2, 2, 2, 1, &packed_block(0, &[1, 2, 3, 4]));
        let mut first_dummy = 0u32;
        for _ in 0..5_000 {
            first_dummy = push_test_node(&mut b, first_dummy, 0, 0, 0, b"Dummy", b"DummyKind");
        }
        let container = push_test_node(&mut b, 0, first_dummy, 0, 0, b"BigMeta", b"MetaContainer");
        // Link `container` as the next sibling of `Layer_1` (node at 300).
        b[300..304].copy_from_slice(&container.to_le_bytes());

        HFA_BYTES_READ.with(|c| c.set(0));
        let lazy = open_lazy_bytes(b).unwrap();
        let bytes_read = HFA_BYTES_READ.with(|c| c.get());
        assert!(lazy.crs().epsg.is_none() && lazy.crs().wkt.is_none());
        let walk_bytes = bytes_read.checked_sub(baseline_bytes).expect("walk fixture should read at least as many bytes as control");
        assert!(
            walk_bytes > 0 && walk_bytes <= 4_096 * NODE_HEADER_LEN as u64,
            "nested CRS walk read {walk_bytes} additional bytes (total {bytes_read}, baseline {baseline_bytes}), exceeding 4,096 * NODE_HEADER_LEN"
        );
    }

    #[test]
    fn whole_image_byte_decode_skips_corrupt_internal_subsample() {
        let mut b = imagine(2, 2, 2, 2, 1, &packed_block(10, &[1, 2, 3, 4]));
        // Add an internal `Eimg_Layer_SubSample` child under `Layer_1` with an out-of-bounds child
        // pointer so overview discovery fails, while base tiles remain valid.
        let bad_sub = push_test_node(&mut b, 0, 999_999, 0, 0, b"_ss_2_", b"Eimg_Layer_SubSample");
        b[500..504].copy_from_slice(&bad_sub.to_le_bytes());

        // Whole-image byte decoding skips optional overview discovery and reads base pixels.
        let ds = crate::memory::open_raster_bytes(b.clone(), "bad_ovr.img").unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![11.0, 12.0, 13.0, 14.0]);

        // Lazy byte opening still runs internal overview discovery and surfaces the error.
        assert!(crate::memory::open_raster_lazy_bytes(b, "bad_ovr.img").is_err());
    }

    #[test]
    fn malformed_descriptor_table_degrades_cleanly() {
        // A 1 x 1 Imagine file whose Edsc_Table child points past EOF must still open.
        let mut b = imagine(1, 1, 1, 1, 1, &packed_block(10, &[7]));
        // Link Edsc_Table at offset 1700 as sibling of Edms_State (node at 500).
        b[500..504].copy_from_slice(&1700u32.to_le_bytes());
        // Node at 1700: child = 0xDEAD_BEEF (out of bounds), kind = "Edsc_Table".
        b[1712..1716].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let kind = b"Edsc_Table";
        b[1788..1788 + kind.len()].copy_from_slice(kind);
        b[1724..1724 + 16].copy_from_slice(b"Descriptor_Table");
        let ds = read_temp_file(&b).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![17.0]);
        assert!(ds.color_table.is_empty());
        assert!(ds.band_rat(1).is_none());
        let lazy = open_lazy_bytes(b).unwrap();
        assert!(lazy.color_table().is_empty());
        assert!(lazy.band_rat(1).is_none());
    }

    #[test]
    fn oversized_descriptor_table_is_refused_with_resource_limit() {
        // A 1 x 1 Imagine file with 100 zero-width string columns each declaring 1,000,000 rows:
        // refused with ResourceLimit before allocating 100M cells.
        let mut b = imagine(1, 1, 1, 1, 1, &packed_block(10, &[7]));
        let table_at = 2048usize;
        let cols_base = 2304usize;
        let col_stride = 160usize;
        let col_count = 100usize;
        let data_at = cols_base + col_count * col_stride;
        b.resize(data_at + 32, 0);
        // Link Edsc_Table as sibling of Edms_State (node at 500).
        b[500..504].copy_from_slice(&(table_at as u32).to_le_bytes());
        // Edsc_Table node: first child at cols_base.
        b[table_at + 12..table_at + 16].copy_from_slice(&(cols_base as u32).to_le_bytes());
        b[table_at + 24..table_at + 24 + 16].copy_from_slice(b"Descriptor_Table");
        b[table_at + 88..table_at + 88 + 10].copy_from_slice(b"Edsc_Table");
        // Shared Edsc_Column data block: col_rows = 1_000_000, data_ptr = 0, raw_type = 3 (String), max_chars = 0.
        b[data_at..data_at + 4].copy_from_slice(&1_000_000u32.to_le_bytes());
        b[data_at + 8..data_at + 10].copy_from_slice(&3u16.to_le_bytes());
        for i in 0..col_count {
            let at = cols_base + i * col_stride;
            let next = if i + 1 < col_count { (at + col_stride) as u32 } else { 0 };
            b[at..at + 4].copy_from_slice(&next.to_le_bytes());
            b[at + 16..at + 20].copy_from_slice(&(data_at as u32).to_le_bytes());
            let name = format!("Col{i}");
            b[at + 24..at + 24 + name.len()].copy_from_slice(name.as_bytes());
            b[at + 88..at + 88 + 11].copy_from_slice(b"Edsc_Column");
        }
        let err = read_temp_file(&b).unwrap_err();
        assert!(matches!(err, Error::ResourceLimit(_)), "{err:?}");
        let err_lazy = open_lazy_bytes(b).unwrap_err();
        assert!(matches!(err_lazy, Error::ResourceLimit(_)), "{err_lazy:?}");
    }

    #[test]
    fn hfa_color_scaling_matches_gdal_truncation() {
        // Matches GDAL 3.13.3 `HFARasterBand` / `HFARasterAttributeTable`: `min(255, int(v * 256))`
        // for finite `0..=1` components (so 0.1 -> 25, not 26).
        assert_eq!(scale_hfa_color(0.0), 0);
        assert_eq!(scale_hfa_color(0.1), 25);
        assert_eq!(scale_hfa_color(0.5), 128);
        assert_eq!(scale_hfa_color(1.0 / 256.0), 1);
        assert_eq!(scale_hfa_color(255.0 / 256.0), 255);
        assert_eq!(scale_hfa_color(0.999), 255);
        assert_eq!(scale_hfa_color(1.0), 255);
        assert_eq!(scale_hfa_color(1.5), 255);
        assert_eq!(scale_hfa_color(-0.1), 0);
        assert_eq!(scale_hfa_color(f64::NAN), 0);
        assert_eq!(scale_hfa_color(f64::INFINITY), 0);
        assert_eq!(scale_hfa_color(f64::NEG_INFINITY), 0);
        for n in 0u8..=255 {
            assert_eq!(scale_hfa_color(f64::from(n) / 255.0), n);
        }

        // End-to-end check: fractional 0.1 in an HFA descriptor table scales to 25 in both
        // the band color table and the band RAT (eager and lazy paths).
        let mut b = imagine(1, 1, 1, 1, 1, &packed_block(0, &[0]));
        let table_at = 2048usize;
        let cols_base = 2304usize;
        let col_stride = 160usize;
        let col_names = ["Red", "Green", "Blue", "Opacity"];
        let col_values: [[f64; 2]; 4] = [[0.1, 1.0], [0.5, 0.0], [0.0, 0.1], [1.0, 0.5]];
        let headers_base = cols_base + col_names.len() * col_stride;
        let data_base = headers_base + col_names.len() * 32;
        b.resize(data_base + col_names.len() * 16, 0);

        b[500..504].copy_from_slice(&(table_at as u32).to_le_bytes());
        b[table_at + 12..table_at + 16].copy_from_slice(&(cols_base as u32).to_le_bytes());
        b[table_at + 24..table_at + 24 + 16].copy_from_slice(b"Descriptor_Table");
        b[table_at + 88..table_at + 88 + 10].copy_from_slice(b"Edsc_Table");
        for (i, name) in col_names.iter().enumerate() {
            let at = cols_base + i * col_stride;
            let hdr = headers_base + i * 32;
            let dat = data_base + i * 16;
            let next = if i + 1 < col_names.len() { (at + col_stride) as u32 } else { 0 };
            b[at..at + 4].copy_from_slice(&next.to_le_bytes());
            b[at + 16..at + 20].copy_from_slice(&(hdr as u32).to_le_bytes());
            b[at + 24..at + 24 + name.len()].copy_from_slice(name.as_bytes());
            b[at + 88..at + 88 + 11].copy_from_slice(b"Edsc_Column");
            // Edsc_Column data header: num_rows = 2, data_ptr = dat, raw_type = 1 (Real f64).
            b[hdr..hdr + 4].copy_from_slice(&2u32.to_le_bytes());
            b[hdr + 4..hdr + 8].copy_from_slice(&(dat as u32).to_le_bytes());
            b[hdr + 8..hdr + 10].copy_from_slice(&1u16.to_le_bytes());
            b[dat..dat + 8].copy_from_slice(&col_values[i][0].to_le_bytes());
            b[dat + 8..dat + 16].copy_from_slice(&col_values[i][1].to_le_bytes());
        }

        let expected_ct = vec![[25, 128, 0, 255], [255, 0, 25, 128]];
        let expected_rows = vec![
            vec![RatValue::Integer(25), RatValue::Integer(128), RatValue::Integer(0), RatValue::Integer(255)],
            vec![RatValue::Integer(255), RatValue::Integer(0), RatValue::Integer(25), RatValue::Integer(128)],
        ];
        let ds = read_temp_file(&b).unwrap();
        assert_eq!(ds.color_table, expected_ct);
        assert_eq!(ds.band_rat(1).unwrap().rows, expected_rows);

        let lazy = open_lazy_bytes(b).unwrap();
        assert_eq!(lazy.color_table(), expected_ct.as_slice());
        assert_eq!(lazy.band_rat(1).unwrap().rows, expected_rows);
    }
}
