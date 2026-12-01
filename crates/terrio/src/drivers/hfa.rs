// SPDX-FileCopyrightText: Copyright (c) 1999, Intergraph Corporation
// SPDX-FileCopyrightText: Copyright (c) 2007-2012, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     frmts/hfa/hfaband.cpp

//! ERDAS Imagine (`.img`, HFA) rasters: the node tree, raster layers in uncompressed or
//! run-length compressed blocks, nodata, the map info and the ESRI PE string that GDAL writes
//! for the CRS.

use super::common;
use crate::dataset::fallible;
use crate::formats::RasterDriver;
use crate::{
    BandMetadata, Error, RasterAttributeTable, RasterDataset, RatColumn, RatFieldType, RatFieldUsage, RatLinearBinning, RatTableType,
    RatValue, Result,
};
use std::path::Path;
use wbraster::DataType;
use wbraster::raster::RasterData;

fn bad(msg: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("Imagine: {msg}"))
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

struct File {
    b: Vec<u8>,
}

impl File {
    fn u16(&self, at: usize) -> Result<u16> {
        self.b.get(at..at.saturating_add(2)).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| bad("truncated"))
    }

    fn u32(&self, at: usize) -> Result<u32> {
        self.b.get(at..at.saturating_add(4)).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("truncated"))
    }

    fn f64(&self, at: usize) -> Result<f64> {
        self.b.get(at..at.saturating_add(8)).map(|s| f64::from_le_bytes(s.try_into().unwrap_or_default())).ok_or_else(|| bad("truncated"))
    }

    fn text(&self, at: usize, len: usize) -> String {
        let s = self.b.get(at..at.saturating_add(len)).unwrap_or_default();
        String::from_utf8_lossy(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())]).into_owned()
    }

    fn node(&self, at: u32) -> Result<Node> {
        let a = at as usize;
        let child_off = a.checked_add(12).ok_or_else(|| bad("truncated"))?;
        let data_off = a.checked_add(16).ok_or_else(|| bad("truncated"))?;
        let data_size_off = a.checked_add(20).ok_or_else(|| bad("truncated"))?;
        let name_off = a.checked_add(24).ok_or_else(|| bad("truncated"))?;
        let kind_off = a.checked_add(88).ok_or_else(|| bad("truncated"))?;
        Ok(Node {
            next: self.u32(a)?,
            child: self.u32(child_off)?,
            data: self.u32(data_off)?,
            data_size: self.u32(data_size_off)?,
            name: self.text(name_off, 64),
            kind: self.text(kind_off, 32),
        })
    }

    /// The children of a node, in order.
    fn children(&self, n: &Node) -> Result<Vec<Node>> {
        let mut out = Vec::new();
        let mut at = n.child;
        while at != 0 && out.len() < 100_000 {
            let c = self.node(at)?;
            at = c.next;
            out.push(c);
        }
        Ok(out)
    }
}

/// Whether the file is an Imagine file.
pub(crate) fn is_hfa(path: &Path) -> bool {
    let mut b = [0u8; 15];
    std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_ok() && &b == b"EHFA_HEADER_TAG"
}

/// Imagine pixel types: `(terrio type, bits per pixel)`.
fn pixel_type(ept: u16) -> Result<(DataType, usize)> {
    Ok(match ept {
        0 => (DataType::U8, 1),
        1 => (DataType::U8, 2),
        2 => (DataType::U8, 4),
        3 => (DataType::U8, 8),
        4 => (DataType::I8, 8),
        5 => (DataType::U16, 16),
        6 => (DataType::I16, 16),
        7 => (DataType::U32, 32),
        8 => (DataType::I32, 32),
        9 => (DataType::F32, 32),
        10 => (DataType::F64, 64),
        t => return Err(Error::Unsupported(format!("Imagine pixel type {t} (complex) is not supported"))),
    })
}

/// Reads `n` packed values of `bits` bits (1, 2 and 4 bits least significant first, 16 and 32
/// bits big-endian), as run-length compressed blocks store them.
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

/// The part of a block inside the raster: the block's row length, and its first `cols` columns
/// of its first `rows` rows. Blocks are decoded straight into the band through it, so a block
/// declaring more pixels than the raster holds costs no memory for the pixels outside it.
struct Visible {
    bw: usize,
    cols: usize,
    rows: usize,
}

impl Visible {
    /// Calls `f(row, col)` for each visible pixel of the block's pixels `start..end`.
    fn each(&self, start: usize, end: usize, mut f: impl FnMut(usize, usize)) {
        if start >= end || self.bw == 0 || self.cols == 0 {
            return;
        }
        let last = ((end - 1) / self.bw).min(self.rows.saturating_sub(1));
        for r in start / self.bw..=last {
            if r >= self.rows {
                break;
            }
            let row_start = r * self.bw;
            let c0 = start.saturating_sub(row_start);
            let c1 = (end - row_start).min(self.cols);
            for c in c0..c1 {
                f(r, c);
            }
        }
    }
}

/// Decodes a run-length compressed block of `n` values (integer types only), calling
/// `put(row, col, value)` for its pixels that `visible` keeps. Runs adding up to more than
/// `n` values are cut at the block's end, as GDAL 3.13.3 cuts them (it reads such a block,
/// logging "Repeat count too big" as a debug message only).
fn uncompress(src: &[u8], n: usize, visible: &Visible, mut put: impl FnMut(usize, usize, f64)) -> Result<()> {
    let i32_at = |k: usize| src.get(k..k + 4).map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| bad("truncated block"));
    let min = i32_at(0)? as f64;
    let runs = i32_at(4)?;
    let data_offset = i32_at(8)? as usize;
    let bits = *src.get(12).ok_or_else(|| bad("truncated block"))? as usize;
    let values = src.get(data_offset..).unwrap_or_default();
    if runs == -1 {
        let row_len = visible.bw;
        visible.each(0, n, |r, c| put(r, c, packed(values, r * row_len + c, bits) as f64 + min));
        return Ok(());
    }
    let mut c = 13usize;
    let mut done = 0usize;
    for r in 0..runs.max(0) as usize {
        let b0 = *src.get(c).ok_or_else(|| bad("truncated runs"))? as usize;
        let extra = b0 >> 6;
        let mut count = b0 & 0x3f;
        for k in 1..=extra {
            count = (count << 8) | *src.get(c + k).ok_or_else(|| bad("truncated runs"))? as usize;
        }
        c += 1 + extra;
        let end = done.saturating_add(count).min(n);
        let v = packed(values, r, bits) as f64 + min;
        visible.each(done, end, |row, col| put(row, col, v));
        done = end;
    }
    visible.each(done, n, |row, col| put(row, col, min));
    Ok(())
}

/// A little-endian value of `t` at the start of `b` (at least its size long).
fn sample(b: &[u8], t: DataType) -> f64 {
    let a = |k: usize| -> [u8; 8] {
        let mut out = [0u8; 8];
        out[..k].copy_from_slice(&b[..k]);
        out
    };
    match t {
        DataType::I8 => b[0] as i8 as f64,
        DataType::U16 => u16::from_le_bytes([b[0], b[1]]) as f64,
        DataType::I16 => i16::from_le_bytes([b[0], b[1]]) as f64,
        DataType::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        DataType::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        DataType::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
        DataType::F64 => f64::from_le_bytes(a(8)),
        DataType::U64 => u64::from_le_bytes(a(8)) as f64,
        DataType::I64 => i64::from_le_bytes(a(8)) as f64,
        DataType::U8 => b[0] as f64,
    }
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
fn read_descriptor_table(f: &File, children: &[Node], layer_type: u16) -> Result<(Vec<[u8; 4]>, Option<RasterAttributeTable>)> {
    let Some(table) = children.iter().find(|c| c.kind == "Edsc_Table") else {
        return Ok((Vec::new(), None));
    };
    let table_type = if layer_type == 0 { RatTableType::Thematic } else { RatTableType::Athematic };
    let Ok(table_children) = f.children(table) else {
        return Ok((Vec::new(), None));
    };
    let linear_binning = table_children.iter().find(|c| c.kind == "Edsc_BinFunction").and_then(|bf| {
        if bf.data == 0 || bf.data_size < 22 {
            return None;
        }
        let at = bf.data as usize;
        let num_bins = f.u32(at).ok()? as i32;
        let min_limit = f.f64(at.checked_add(6)?).ok()?;
        let max_limit = f.f64(at.checked_add(14)?).ok()?;
        let bin_limits_count = if bf.data_size >= 26 { f.u32(at.checked_add(22)?).ok().unwrap_or(0) } else { 0 };
        (num_bins > 1 && bin_limits_count == 0 && min_limit.is_finite() && max_limit.is_finite())
            .then(|| RatLinearBinning { row0_min: min_limit, bin_size: (max_limit - min_limit) / f64::from(num_bins - 1) })
    });

    enum ColKind {
        Int { data_ptr: usize },
        Real { data_ptr: usize, is_color: bool },
        Str { data_ptr: usize, max_chars: usize },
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
    for col in table_children.iter().filter(|c| c.kind == "Edsc_Column" && c.data != 0) {
        let cd = col.data as usize;
        let Ok(col_rows) = f.u32(cd).map(|v| v as usize) else { continue };
        let Ok(data_ptr) = cd.checked_add(4).ok_or_else(|| bad("truncated")).and_then(|o| f.u32(o)).map(|v| v as usize) else {
            continue;
        };
        let Ok(raw_type) = cd.checked_add(8).ok_or_else(|| bad("truncated")).and_then(|o| f.u16(o)) else { continue };
        let Ok(max_chars) = cd.checked_add(10).ok_or_else(|| bad("truncated")).and_then(|o| f.u32(o)).map(|v| v as usize) else {
            continue;
        };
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
                let Some(end) = data_ptr.checked_add(bytes) else { continue };
                if col_rows > 0 && (data_ptr == 0 || end > f.b.len()) {
                    continue;
                }
                (RatFieldType::Integer, ColKind::Int { data_ptr })
            }
            1 => {
                // Real (f64); color columns are scaled from 0..1 to 0..255 integers as GDAL does.
                let Some(bytes) = col_rows.checked_mul(8) else { continue };
                let Some(end) = data_ptr.checked_add(bytes) else { continue };
                if col_rows > 0 && (data_ptr == 0 || end > f.b.len()) {
                    continue;
                }
                let ft = if is_color { RatFieldType::Integer } else { RatFieldType::Real };
                (ft, ColKind::Real { data_ptr, is_color })
            }
            3 => {
                // String (fixed max_chars bytes per row, NUL-terminated)
                if max_chars > 0 {
                    let Some(bytes) = col_rows.checked_mul(max_chars) else { continue };
                    let Some(end) = data_ptr.checked_add(bytes) else { continue };
                    if col_rows > 0 && (data_ptr == 0 || end > f.b.len()) {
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

    // Pass 2: allocate row-oriented storage directly and fallibly (no intermediate column copy).
    let mut rows = Vec::new();
    fallible::reserve(&mut rows, num_rows, "Imagine descriptor table rows").map_err(|e| Error::ResourceLimit(e.to_string()))?;
    for r in 0..num_rows {
        let mut row = Vec::new();
        fallible::reserve(&mut row, specs.len(), "Imagine descriptor table row").map_err(|e| Error::ResourceLimit(e.to_string()))?;
        for spec in &specs {
            let val = if r >= spec.col_rows {
                spec.field_type.default_value()
            } else {
                match spec.kind {
                    ColKind::Int { data_ptr } => RatValue::Integer(f.u32(data_ptr + r * 4).map(|v| v as i32).unwrap_or(0)),
                    ColKind::Real { data_ptr, is_color } => {
                        let v = f.f64(data_ptr + r * 8).unwrap_or(0.0);
                        if is_color { RatValue::Integer(i32::from(scale_hfa_color(v))) } else { RatValue::Real(v) }
                    }
                    ColKind::Str { data_ptr, max_chars } => {
                        if max_chars == 0 {
                            RatValue::String(String::new())
                        } else {
                            RatValue::String(f.text(data_ptr + r * max_chars, max_chars))
                        }
                    }
                }
            };
            row.push(val);
        }
        rows.push(row);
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

/// Reads an Imagine file: every raster layer is a band.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let f = File { b: std::fs::read(path)? };
    if !f.b.starts_with(b"EHFA_HEADER_TAG") {
        return Err(bad("not an Imagine file"));
    }
    let header = f.u32(16)? as usize;
    let root = f.node(f.u32(header.checked_add(8).ok_or_else(|| bad("truncated"))?)?)?;
    let layers: Vec<Node> = f.children(&root)?.into_iter().filter(|n| n.kind == "Eimg_Layer").collect();
    let first = layers.first().ok_or_else(|| bad("no raster layer"))?;
    let d = first.data as usize;
    let (cols, rows) = (f.u32(d)? as usize, f.u32(d.checked_add(4).ok_or_else(|| bad("truncated"))?)? as usize);
    let (data_type, _) = pixel_type(f.u16(d.checked_add(10).ok_or_else(|| bad("truncated"))?)?)?;
    // What the header declares, before any block is read (see `crate::declared`).
    crate::declared::check(cols, rows, layers.len(), data_type, false)?;
    // Sizes come from the header: a raster no allocator can hold is refused before anything is
    // allocated (the bands' Float64 values, then their converted copy).
    let n = fallible::len(&[cols, rows], "the Imagine raster")?;
    let total = fallible::len(&[n, layers.len()], "the Imagine raster")?;
    // A resource refusal, which the GDAL fallback does not retry.
    fallible::check_usable(total.checked_mul(size_of::<f64>()), || format!("Imagine: a raster of {cols} x {rows} x {}", layers.len()))
        .map_err(Error::ResourceLimit)?;
    let mut values = Vec::new();
    let mut nodata = None;
    let mut map_info = None;
    let mut color_table = Vec::new();
    let mut band_metadata = Vec::with_capacity(layers.len());
    for (layer_idx, layer) in layers.iter().enumerate() {
        let d = layer.data as usize;
        if (f.u32(d)? as usize, f.u32(d + 4)? as usize) != (cols, rows) {
            return Err(Error::Unsupported("Imagine layers of different sizes are not supported".into()));
        }
        let layer_type = f.u16(d + 8)?;
        let (t, bits) = pixel_type(f.u16(d + 10)?)?;
        if t != data_type {
            return Err(Error::Unsupported("Imagine layers of different types are not supported".into()));
        }
        let (bw, bh) = (f.u32(d + 12)? as usize, f.u32(d + 16)? as usize);
        let children = f.children(layer)?;
        let (palette, rat) = read_descriptor_table(&f, &children, layer_type)?;
        let mut items = Vec::new();
        if let Some(lt) = match layer_type {
            0 => Some("thematic"),
            1 => Some("athematic"),
            _ => None,
        } {
            items.push(("LAYER_TYPE".to_string(), lt.to_string()));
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
            description: (!layer.name.is_empty()).then(|| layer.name.clone()),
            color_interp,
            items,
            color_table: band_color_table,
            rat,
            ..Default::default()
        });
        if let Some(nd) = children.iter().find(|c| c.kind == "Eimg_NonInitializedValue") {
            // A pointer (count, offset), then a base data header (rows, columns, type,
            // object type) and the value.
            let at = (nd.data as usize).checked_add(8).ok_or_else(|| bad("truncated"))?;
            let (vt, _) = pixel_type(f.u16(at.checked_add(8).ok_or_else(|| bad("truncated"))?)?)?;
            let v = at.checked_add(12).ok_or_else(|| bad("truncated"))?;
            nodata = Some(match vt {
                DataType::F64 => f.f64(v)?,
                DataType::F32 => f32::from_bits(f.u32(v)?) as f64,
                DataType::I32 => f.u32(v)? as i32 as f64,
                DataType::U32 => f.u32(v)? as f64,
                DataType::I16 => f.u16(v)? as i16 as f64,
                DataType::U16 => f.u16(v)? as f64,
                DataType::I8 => *f.b.get(v).ok_or_else(|| bad("truncated"))? as i8 as f64,
                _ => *f.b.get(v).ok_or_else(|| bad("truncated"))? as f64,
            });
        }
        if map_info.is_none() {
            map_info = children.iter().find(|c| c.kind == "Eprj_MapInfo").cloned();
        }
        let dms = children.iter().find(|c| c.kind == "Edms_State").ok_or_else(|| bad("a layer has no block index"))?;
        let s = dms.data as usize;
        let nblocks = f.u32(s)? as usize;
        let count = f.u32(s.checked_add(14).ok_or_else(|| bad("truncated"))?)? as usize;
        // GDAL 3.13.3's bounds: blocks of 1 to INT_MAX pixels (it reads a block of 46340 x 46340
        // pixels and refuses one of 46341 x 46341).
        let block_len = bw.checked_mul(bh).filter(|n| (1..=i32::MAX as usize).contains(n));
        let block_len = block_len.ok_or_else(|| bad(format!("a block of {bw} x {bh} pixels")))?;
        let (across, down) = (cols.div_ceil(bw), rows.div_ceil(bh));
        // GDAL 3.13.3 reads an entry for each of the raster's blocks and refuses an index with
        // fewer ("Cannot read blockinfo[1].offset" for a two-block raster indexing one): refused
        // here too, as are entries (14 bytes each) past the end of the file.
        let needed = across.checked_mul(down).filter(|b| *b <= nblocks.min(count));
        let needed = needed.ok_or_else(|| bad(format!("{} block entries for a raster of {across} x {down} blocks", nblocks.min(count))))?;
        if s.checked_add(22).and_then(|e| e.checked_add(needed.checked_mul(14)?)).is_none_or(|e| e > f.b.len()) {
            return Err(bad("the block index runs past the end of the file"));
        }
        let mut band = fallible::filled(n, nodata.unwrap_or(0.0), "an Imagine band")?;
        let size = data_type.size_bytes();
        for k in 0..needed {
            let e = s + 22 + 14 * k;
            let (offset, len, valid, compressed) = (f.u32(e + 2)? as usize, f.u32(e + 6)? as usize, f.u16(e + 10)?, f.u16(e + 12)?);
            if valid == 0 {
                continue;
            }
            let src = f.b.get(offset..offset.saturating_add(len)).ok_or_else(|| bad("block out of the file"))?;
            // Block (bx, by) starts at pixel (x0, y0) of the band; only its pixels inside the band
            // are decoded.
            let (x0, y0) = ((k % across) * bw, (k / across) * bh);
            let visible = Visible { bw, cols: bw.min(cols - x0), rows: bh.min(rows - y0) };
            let mut put = |r: usize, c: usize, v: f64| band[(y0 + r) * cols + x0 + c] = v;
            if compressed != 0 {
                if matches!(data_type, DataType::F32 | DataType::F64) {
                    return Err(Error::Unsupported("compressed floating-point Imagine blocks are not supported".into()));
                }
                uncompress(src, block_len, &visible, &mut put)?;
            } else if bits < 8 {
                visible.each(0, block_len, |r, c| put(r, c, packed(src, r * bw + c, bits) as f64));
            } else {
                if block_len.checked_mul(size).is_none_or(|b| src.len() < b) {
                    return Err(bad("short block"));
                }
                // Each visible sample decoded straight into the band: measured faster than a bulk
                // decode of the block through a Float64 buffer (Byte and Float32 rasters of 64 MB).
                visible.each(0, block_len, |r, c| {
                    let at = (r * bw + c) * size;
                    put(r, c, sample(&src[at..at + size], data_type));
                });
            }
        }
        if values.is_empty() {
            fallible::reserve(&mut values, total, "the Imagine raster")?;
        }
        values.extend(band);
    }

    let mut gt = common::NO_GEOTRANSFORM;
    if let Some(m) = map_info {
        // Projection name, upper-left pixel centre, lower-right pixel centre, pixel size, each a
        // pointer (count, offset) followed by its data.
        let mut at = m.data as usize;
        let name_len = f.u32(at)? as usize;
        at = at.checked_add(8).and_then(|x| x.checked_add(name_len)).ok_or_else(|| bad("truncated"))?;
        let (ulx, uly) =
            (f.f64(at.checked_add(8).ok_or_else(|| bad("truncated"))?)?, f.f64(at.checked_add(16).ok_or_else(|| bad("truncated"))?)?);
        at = at.checked_add(48).ok_or_else(|| bad("truncated"))?;
        let (pw, ph) =
            (f.f64(at.checked_add(8).ok_or_else(|| bad("truncated"))?)?, f.f64(at.checked_add(16).ok_or_else(|| bad("truncated"))?)?);
        gt = [ulx - pw / 2.0, pw, 0.0, uly + ph / 2.0, 0.0, -ph];
    }
    let data = RasterData::from_f64_vec(data_type, values);
    let crs = super::nodata::hfa_pe_string(path).unwrap_or_default();
    let raster = common::make_raster(cols, rows, layers.len(), data, gt, crs, nodata)?;
    let mut ds = RasterDataset::with_driver(raster, RasterDriver::HFA, nodata.is_some());
    ds.color_table = color_table;
    ds.band_metadata = band_metadata;
    Ok(ds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_run_length_blocks() {
        // min 10, 2 runs, values at offset 15, 8 bits: 3 x (10+1), 2 x (10+5).
        let mut b = Vec::new();
        b.extend(10i32.to_le_bytes());
        b.extend(2i32.to_le_bytes());
        b.extend(15i32.to_le_bytes());
        b.push(8);
        b.extend([3u8, 2]);
        b.extend([1u8, 5]);
        let mut out = vec![0.0; 5];
        uncompress(&b, 5, &Visible { bw: 5, cols: 5, rows: 1 }, |_, c, v| out[c] = v).unwrap();
        assert_eq!(out, vec![11.0, 11.0, 11.0, 15.0, 15.0]);
        // Runs past the block's 4 values are cut at its end, as GDAL cuts them.
        let mut out = vec![0.0; 4];
        uncompress(&b, 4, &Visible { bw: 4, cols: 4, rows: 1 }, |_, c, v| out[c] = v).unwrap();
        assert_eq!(out, vec![11.0, 11.0, 11.0, 15.0]);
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

    fn read_bytes(bytes: &[u8]) -> Result<RasterDataset> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("h.img");
        std::fs::write(&p, bytes).unwrap();
        read(&p)
    }

    #[test]
    fn a_raster_larger_than_memory_is_refused() {
        // 4294967295 x 4294967295 pixels in a 2 KB file: their count overflows the size of a
        // buffer of Float64 values (of their count on 32-bit targets): a resource refusal either way.
        let e = read_bytes(&imagine(u32::MAX, u32::MAX, 1, 1, 1, &packed_block(0, &[7]))).unwrap_err();
        assert!(e.is_resource_refusal(), "{e:?}");
        #[cfg(target_pointer_width = "64")]
        assert!(
            matches!(&e, Error::ResourceLimit(m) if m == "Imagine: a raster of 4294967295 x 4294967295 x 1: more bytes than the address space holds"),
            "{e:?}"
        );
        // 4096 x 4096 pixels in single-pixel blocks need 16777216 block entries, not 1: refused,
        // as GDAL 3.13.3 refuses a block index shorter than the raster's blocks.
        let e = read_bytes(&imagine(1 << 12, 1 << 12, 1, 1, 1, &packed_block(0, &[7]))).unwrap_err();
        assert!(e.to_string().contains("block entries"), "{e}");
    }

    #[test]
    fn oversized_blocks_are_refused_and_decoded_only_inside_the_raster() {
        // Blocks of 4294967295 x 4294967295 and 65536 x 65536 pixels: more than the INT_MAX pixels
        // GDAL 3.13.3 allows.
        for size in [u32::MAX, 1 << 16] {
            let e = read_bytes(&imagine(1, 1, size, size, 1, &packed_block(10, &[7]))).unwrap_err();
            assert!(e.to_string().contains("a block of"), "{e}");
        }
        // A 1 x 1 raster in a block of 4096 x 4096 pixels: only its first pixel is decoded.
        let ds = read_bytes(&imagine(1, 1, 4096, 4096, 1, &packed_block(10, &[7]))).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![17.0]);
        // A 2 x 2 raster in 2 x 1 blocks: the blocks of rows 0 and 1 both point to (11, 12).
        let ds = read_bytes(&imagine(2, 2, 2, 1, 2, &packed_block(10, &[1, 2]))).unwrap();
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
        let ds = read_bytes(&b).unwrap();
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
        let ds = read_bytes(&imagine(3, 2, 4, 2, 1, &block)).unwrap();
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
        let ds = read_bytes(&imagine(2, 1, 2, 1, 1, &block)).unwrap();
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
        // Node at 1700: data at 1900, kind = "Eimg_NonInitializedValue".
        b[1716..1720].copy_from_slice(&1900u32.to_le_bytes());
        let kind = b"Eimg_NonInitializedValue";
        b[1788..1788 + kind.len()].copy_from_slice(kind);
        // BaseData at 1908: pixel type 4 (I8) at +8 (1916), value -1i8 (0xFF) at +12 (1920).
        b[1916..1918].copy_from_slice(&4u16.to_le_bytes());
        b[1920] = 0xFF;
        let ds = read_bytes(&b).unwrap();
        assert_eq!(ds.nodata(), Some(-1.0));
        assert_eq!(ds.raster.data.to_f64_vec(), vec![-2.0]);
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
        let ds = read_bytes(&b).unwrap();
        assert_eq!(ds.raster.data.to_f64_vec(), vec![17.0]);
        assert!(ds.color_table.is_empty());
        assert!(ds.band_rat(1).is_none());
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
        let err = read_bytes(&b).unwrap_err();
        assert!(matches!(err, Error::ResourceLimit(_)), "{err:?}");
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
        // the band color table and the band RAT.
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

        let ds = read_bytes(&b).unwrap();
        assert_eq!(ds.color_table, vec![[25, 128, 0, 255], [255, 0, 25, 128]]);
        let rat = ds.band_rat(1).unwrap();
        assert_eq!(
            rat.rows,
            vec![
                vec![RatValue::Integer(25), RatValue::Integer(128), RatValue::Integer(0), RatValue::Integer(255)],
                vec![RatValue::Integer(255), RatValue::Integer(0), RatValue::Integer(25), RatValue::Integer(128)],
            ]
        );
    }
}
