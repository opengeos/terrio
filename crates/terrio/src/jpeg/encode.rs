// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1994-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1994-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Modified 2003-2008 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 1999-2006, MIYASAKA Masaru.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2009-2012, 2015, 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2019, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, 2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2011, 2014-2015, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2009-2011, 2014-2016, 2018-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2009-2011, 2018, 2023-2024, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2022, 2024-2025, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, Matthieu Darbois.
// SPDX-FileCopyrightText: Copyright (C) 2018, Matthias Räncker.
// SPDX-FileCopyrightText: Copyright (C) 2020, Arm Limited.
// SPDX-FileCopyrightText: Copyright (C) 2022, Felix Hanau.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jccolor.c
//     src/jcsample.c
//     src/jfdctint.c
//     src/jcdctmgr.c
//     src/jchuff.c
//     src/jcparam.c
//     src/jccoefct.c

//! Pure-Rust baseline 8-bit JPEG encoder with deterministic SIMD kernels.
//!
//! Produces baseline (SOF0) 8-bit Huffman-coded JPEG streams for:
//! - 1-band grayscale (`Gray`)
//! - 3-band RGB converted to YCbCr (`RgbInterleaved` / `RgbPlanar`, 4:2:0 averaged chroma or 4:4:4)
//! - 1- to 4-band raw unsampled components (`RawInterleaved`, libjpeg `JCS_UNKNOWN`)
//!
//! Supports both standard ITU-T T.81 Annex K Huffman tables (single-pass) and optimal per-image
//! Huffman tables (two-pass via a compact token buffer). Every SIMD path executes the exact same
//! integer arithmetic as the scalar path, guaranteeing byte-for-byte identical output across CPUs.

use std::fmt;

use super::encode_simd::{
    QuantTable, SimdBackend, ZIGZAG, fdct_quant_1block, fdct_quant_2blocks, rgb_interleaved_420_pair, rgb_interleaved_444_row,
    rgb_planar_420_pair, rgb_planar_444_row, zigzag_and_mask,
};

/// Input pixel layout for baseline JPEG encoding.
pub(crate) enum EncodeInput<'a> {
    /// 1-band 8-bit grayscale, row-major (`width * height` bytes).
    Gray(&'a [u8]),
    /// 3-band 8-bit RGB, pixel-interleaved (`width * height * 3` bytes), converted to YCbCr.
    RgbInterleaved(&'a [u8]),
    /// 3-band 8-bit RGB, planar / band-sequential (`r`, `g`, `b`, each `width * height` bytes),
    /// converted to YCbCr.
    RgbPlanar { r: &'a [u8], g: &'a [u8], b: &'a [u8] },
    /// 1 to 4 pixel-interleaved 8-bit raw components written with no color transform (4:4:4,
    /// component IDs `0..components`, as libjpeg writes `JCS_UNKNOWN`).
    RawInterleaved { data: &'a [u8], components: u8 },
}

/// Chroma subsampling mode for YCbCr encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Subsampling {
    /// 4:2:0 (2x2 luma, 1x1 averaged chroma, libjpeg `h2v2_downsample`).
    S420,
    /// 4:4:4 (1x1 all components).
    S444,
}

/// Quantization table selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuantTables {
    /// Standard ITU-T T.81 Annex K luminance (table 0) and chrominance (table 1) tables scaled
    /// by quality as libjpeg scales them. Grayscale writes only table 0.
    Standard,
    /// Standard Annex K luminance table (table 0) only, shared by every component.
    LumaOnly,
}

/// Encoding options for [`encode`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct EncodeOptions {
    pub quality: u8,
    pub subsampling: Subsampling,
    pub quant_tables: QuantTables,
    pub optimize_huffman: bool,
    pub write_jfif: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self { quality: 75, subsampling: Subsampling::S420, quant_tables: QuantTables::Standard, optimize_huffman: false, write_jfif: true }
    }
}

/// Failure during baseline JPEG encoding.
#[derive(Debug)]
pub(crate) enum EncodeError {
    InvalidInput(String),
    Resource(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::Resource(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for EncodeError {}

impl EncodeError {
    /// Converts an encoding failure into a [`crate::Error`], preserving allocation refusals as
    /// [`crate::Error::ResourceLimit`].
    pub(crate) fn into_error(self, context: &str) -> crate::Error {
        match self {
            Self::Resource(msg) => crate::Error::ResourceLimit(msg),
            Self::InvalidInput(msg) => crate::Error::InvalidData(format!("{context}: {msg}")),
        }
    }
}

/// ITU-T T.81 Table K.1: standard luminance quantization table (natural order).
const ANNEX_K_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22,
    37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// ITU-T T.81 Table K.2: standard chrominance quantization table (natural order).
const ANNEX_K_CHROMA: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Scales an Annex K quantization table by `quality` (1..=100) as libjpeg `jpeg_quality_scaling`
/// does for baseline 8-bit tables.
pub(crate) fn scale_quant_table(base: &[u16; 64], quality: u8) -> [u16; 64] {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut out = [0u16; 64];
    for i in 0..64 {
        out[i] = ((u32::from(base[i]) * scale + 50) / 100).clamp(1, 255) as u16;
    }
    out
}

// ─── Standard Annex K Huffman tables ────────────────────────────────────────────────────────────

const STD_DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const STD_DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const STD_DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const STD_AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91,
    0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a,
    0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53,
    0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
    0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9,
    0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2,
    0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

const STD_AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const STD_AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14,
    0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17,
    0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a,
    0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78,
    0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3,
    0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
    0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2,
    0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// A canonical JPEG Huffman table definition (`bits` counts for lengths 1..=16 and `vals`).
struct HuffmanSpec {
    bits: [u8; 16],
    vals: Vec<u8>,
}

/// Precomputed encoding lookup table: for each symbol `sym`, stores
/// `((huff_code as u64) << nbits) | (((huff_len + nbits) as u64) << 32)`, where
/// `nbits = sym & 0x0F`. Combining the Huffman code with its value-bit length allows emitting a
/// symbol and its extra bits in a single `BitWriter::put_bits` call.
type CombinedLut = [u64; 256];

const fn build_combined_lut_const(bits: &[u8; 16], vals: &[u8]) -> CombinedLut {
    let mut lut = [0u64; 256];
    let mut code = 0u32;
    let mut idx = 0usize;
    let mut len = 1u32;
    while len <= 16 {
        let count = bits[(len - 1) as usize] as usize;
        let mut i = 0;
        while i < count {
            let sym = vals[idx] as usize;
            let nbits = (sym & 0x0F) as u32;
            let total_len = len + nbits;
            lut[sym] = ((code as u64) << nbits) | ((total_len as u64) << 32);
            code += 1;
            idx += 1;
            i += 1;
        }
        code <<= 1;
        len += 1;
    }
    lut
}

const STD_DC_LUMA_LUT: CombinedLut = build_combined_lut_const(&STD_DC_LUMA_BITS, &STD_DC_LUMA_VALS);
const STD_AC_LUMA_LUT: CombinedLut = build_combined_lut_const(&STD_AC_LUMA_BITS, &STD_AC_LUMA_VALS);
const STD_DC_CHROMA_LUT: CombinedLut = build_combined_lut_const(&STD_DC_CHROMA_BITS, &STD_DC_CHROMA_VALS);
const STD_AC_CHROMA_LUT: CombinedLut = build_combined_lut_const(&STD_AC_CHROMA_BITS, &STD_AC_CHROMA_VALS);

fn build_combined_lut(spec: &HuffmanSpec) -> CombinedLut {
    build_combined_lut_const(&spec.bits, &spec.vals)
}

/// Builds an optimal length-limited (`<= 16` bits) canonical JPEG Huffman table from symbol
/// frequencies (ITU-T T.81 Annex K.2 / libjpeg `jpeg_gen_optimal_table`).
fn build_optimal_huffman(freq: &[u64; 256]) -> HuffmanSpec {
    let mut counts = [0u64; 257];
    counts[..256].copy_from_slice(freq);
    // Pseudo-symbol 256 reserves the all-1s code word so no real symbol gets an all-1s code.
    counts[256] = 1;

    let mut active = [0u16; 257];
    let mut n_active = 0usize;
    for (sym, &c) in counts.iter().enumerate() {
        if c > 0 {
            active[n_active] = sym as u16;
            n_active += 1;
        }
    }
    if n_active <= 1 {
        return HuffmanSpec { bits: [0; 16], vals: Vec::new() };
    }

    let mut codesize = [0u8; 257];
    let mut others = [-1i16; 257];

    while n_active > 1 {
        let mut i1 = 0usize;
        let mut i2 = 1usize;
        let (mut f1, mut s1) = (counts[active[0] as usize], active[0]);
        let (mut f2, mut s2) = (counts[active[1] as usize], active[1]);
        if f2 < f1 || (f2 == f1 && s2 > s1) {
            std::mem::swap(&mut i1, &mut i2);
            std::mem::swap(&mut f1, &mut f2);
            std::mem::swap(&mut s1, &mut s2);
        }
        for (idx, &s) in active[..n_active].iter().enumerate().skip(2) {
            let f = counts[s as usize];
            if f < f1 || (f == f1 && s > s1) {
                i2 = i1;
                f2 = f1;
                s2 = s1;
                i1 = idx;
                f1 = f;
                s1 = s;
            } else if f < f2 || (f == f2 && s > s2) {
                i2 = idx;
                f2 = f;
                s2 = s;
            }
        }

        let c1 = s1 as usize;
        let c2 = s2 as usize;
        counts[c1] = counts[c1].saturating_add(counts[c2]);
        counts[c2] = 0;

        let mut cur = c1;
        codesize[cur] += 1;
        while others[cur] >= 0 {
            cur = others[cur] as usize;
            codesize[cur] += 1;
        }
        others[cur] = c2 as i16;
        cur = c2;
        codesize[cur] += 1;
        while others[cur] >= 0 {
            cur = others[cur] as usize;
            codesize[cur] += 1;
        }

        n_active -= 1;
        active[i2] = active[n_active];
    }

    // For `u64` frequencies the worst-case Fibonacci Huffman tree reaches depth ~92; 128 entries
    // safely bound every reachable depth.
    let mut bits = [0u16; 128];
    for &sz in &codesize {
        if sz > 0 {
            bits[sz as usize] += 1;
        }
    }

    // Annex K.2 Figure K.3: fold codes deeper than 16 bits up into <= 16 bits.
    for i in (17..bits.len()).rev() {
        while bits[i] > 0 {
            let mut j = i - 2;
            while bits[j] == 0 {
                j -= 1;
            }
            bits[i] -= 2;
            bits[i - 1] += 1;
            bits[j + 1] += 2;
            bits[j] -= 1;
        }
    }

    // Remove the pseudo-symbol 256 from the deepest occupied level.
    let mut deepest = 16;
    while deepest > 0 && bits[deepest] == 0 {
        deepest -= 1;
    }
    bits[deepest] -= 1;

    let mut out_bits = [0u8; 16];
    for k in 0..16 {
        out_bits[k] = bits[k + 1] as u8;
    }

    let mut vals = Vec::with_capacity(256);
    for len in 1..=(bits.len() - 1) as u8 {
        for (sym, &sz) in codesize[..256].iter().enumerate() {
            if sz == len {
                vals.push(sym as u8);
            }
        }
    }
    HuffmanSpec { bits: out_bits, vals }
}

// ─── Fast 64-bit JPEG bitstream writer with SWAR 0xFF detection ─────────────────────────────────

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: u64,
    count: u32,
}

impl<'a> BitWriter<'a> {
    #[inline]
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self { out, buf: 0, count: 0 }
    }

    #[inline(always)]
    fn put_bits(&mut self, bits: u64, len: u32) -> Result<(), EncodeError> {
        debug_assert!(len > 0 && len <= 27);
        let next = self.count + len;
        if next < 64 {
            self.buf = (self.buf << len) | bits;
            self.count = next;
        } else {
            let rem = 64 - self.count;
            let shift = len - rem;
            let word = (self.buf << rem) | (bits >> shift);
            self.flush_u64(word)?;
            self.buf = bits;
            self.count = shift;
        }
        Ok(())
    }

    #[inline(always)]
    fn put_symbol(&mut self, lut: &CombinedLut, sym: u8, extra: u16) -> Result<(), EncodeError> {
        let entry = lut[usize::from(sym)];
        let bits = (entry & 0xFFFF_FFFF) | u64::from(extra);
        let len = (entry >> 32) as u32;
        self.put_bits(bits, len)
    }

    #[cold]
    #[inline(never)]
    fn grow_out(&mut self) -> Result<(), EncodeError> {
        let extra = self.out.len().clamp(4096, 16 * 1024 * 1024);
        crate::dataset::fallible::reserve(self.out, extra, "the JPEG output").map_err(|e| EncodeError::Resource(e.to_string()))
    }

    #[inline(always)]
    fn flush_u64(&mut self, word: u64) -> Result<(), EncodeError> {
        if self.out.capacity() - self.out.len() < 16 {
            self.grow_out()?;
        }
        let inv = !word;
        let has_ff = (inv.wrapping_sub(0x0101_0101_0101_0101) & !inv & 0x8080_8080_8080_8080) != 0;
        if !has_ff {
            self.out.extend_from_slice(&word.to_be_bytes());
        } else {
            self.flush_u64_stuffed(word);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn flush_u64_stuffed(&mut self, word: u64) {
        for b in word.to_be_bytes() {
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0x00);
            }
        }
    }

    fn finish(mut self) -> Result<(), EncodeError> {
        if self.out.capacity() - self.out.len() < 18 {
            self.grow_out()?;
        }
        if self.count == 0 {
            return Ok(());
        }
        let valid = self.buf & ((1u64 << self.count) - 1);
        let full_bytes = (self.count / 8) as usize;
        let rem_bits = self.count % 8;
        let bytes = (valid << (64 - self.count)).to_be_bytes();
        for &b in &bytes[..full_bytes] {
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0x00);
            }
        }
        if rem_bits > 0 {
            let pad = (1u8 << (8 - rem_bits)) - 1;
            let last = bytes[full_bytes] | pad;
            self.out.push(last);
            if last == 0xFF {
                self.out.push(0x00);
            }
        }
        self.buf = 0;
        self.count = 0;
        Ok(())
    }
}

/// Branchless JPEG signed-coefficient encoding: returns `(nbits, extra_bits)` for any `val` in
/// `-2047..=2047` (including `0 -> (0, 0)`).
#[inline(always)]
fn encode_coeff(val: i16) -> (u8, u16) {
    let mask = val >> 15;
    let abs_val = ((val ^ mask) - mask) as u16;
    let nbits = (16 - abs_val.leading_zeros()) as u8;
    let extra = val.wrapping_add(mask) as u16 & ((1u16 << nbits) - 1);
    (nbits, extra)
}

/// Entropy sink for quantized blocks: either writes directly to `BitWriter` (standard tables)
/// or records compact `u32` tokens + frequency histograms for two-pass optimized Huffman coding.
enum EntropySink<'a> {
    Direct {
        bw: BitWriter<'a>,
        luts: [CombinedLut; 4],
    },
    /// Token layout: `(table_idx << 24) | (sym << 16) | extra_bits`, where
    /// `table_idx` is `0 = DC0`, `1 = AC0`, `2 = DC1`, `3 = AC1`.
    Optimize {
        tokens: Vec<u32>,
        freq: [[u64; 256]; 4],
    },
}

#[cold]
#[inline(never)]
fn grow_tokens(tokens: &mut Vec<u32>) -> Result<(), EncodeError> {
    let extra = tokens.len().clamp(4096, 8 * 1024 * 1024);
    crate::dataset::fallible::reserve(tokens, extra, "JPEG Huffman tokens").map_err(|e| EncodeError::Resource(e.to_string()))
}

impl EntropySink<'_> {
    /// Emits a libjpeg-turbo dummy block (DC difference 0, all-zero AC -> EOB) for a 4:2:0 luma
    /// block that lies wholly outside the image (`jccoefct.c`).
    #[inline]
    fn emit_dummy_block(&mut self, is_chroma: bool) -> Result<(), EncodeError> {
        let dc_tbl = if is_chroma { 2usize } else { 0usize };
        let ac_tbl = dc_tbl + 1;
        match self {
            EntropySink::Direct { bw, luts } => {
                bw.put_symbol(&luts[dc_tbl], 0x00, 0)?;
                bw.put_symbol(&luts[ac_tbl], 0x00, 0)
            }
            EntropySink::Optimize { tokens, freq } => {
                if tokens.capacity() - tokens.len() < 2 {
                    grow_tokens(tokens)?;
                }
                freq[dc_tbl][0] += 1;
                freq[ac_tbl][0] += 1;
                tokens.push((dc_tbl as u32) << 24);
                tokens.push((ac_tbl as u32) << 24);
                Ok(())
            }
        }
    }

    #[inline(always)]
    fn emit_block(&mut self, backend: SimdBackend, nat: &[i16; 64], dc_pred: &mut i16, is_chroma: bool) -> Result<(), EncodeError> {
        let mut zz = [0i16; 64];
        let nz_mask = zigzag_and_mask(backend, nat, &mut zz);

        let dc = zz[0];
        let dc_diff = dc.wrapping_sub(*dc_pred);
        *dc_pred = dc;
        let (dc_cat, dc_extra) = encode_coeff(dc_diff);
        let dc_tbl = if is_chroma { 2usize } else { 0usize };
        let ac_tbl = dc_tbl + 1;

        match self {
            EntropySink::Direct { bw, luts } => {
                bw.put_symbol(&luts[dc_tbl], dc_cat, dc_extra)?;
                let ac_lut = &luts[ac_tbl];
                let mut ac_mask = nz_mask >> 1;
                let mut pos = 0u32;
                while ac_mask != 0 {
                    let tz = ac_mask.trailing_zeros();
                    let mut run = tz;
                    while run >= 16 {
                        bw.put_symbol(ac_lut, 0xF0, 0)?;
                        run -= 16;
                    }
                    pos += tz;
                    let val = zz[(pos + 1) as usize];
                    let (nbits, extra) = encode_coeff(val);
                    bw.put_symbol(ac_lut, ((run as u8) << 4) | nbits, extra)?;
                    pos += 1;
                    ac_mask >>= tz + 1;
                }
                if pos < 63 {
                    bw.put_symbol(ac_lut, 0x00, 0)?;
                }
                Ok(())
            }
            EntropySink::Optimize { tokens, freq } => {
                // At most 64 tokens per 8x8 block (1 DC + up to 63 AC).
                if tokens.capacity() - tokens.len() < 64 {
                    grow_tokens(tokens)?;
                }
                let dc_tag = (dc_tbl as u32) << 24;
                let ac_tag = (ac_tbl as u32) << 24;
                freq[dc_tbl][usize::from(dc_cat)] += 1;
                tokens.push(dc_tag | (u32::from(dc_cat) << 16) | u32::from(dc_extra));

                let ac_freq = &mut freq[ac_tbl];
                let mut ac_mask = nz_mask >> 1;
                let mut pos = 0u32;
                while ac_mask != 0 {
                    let tz = ac_mask.trailing_zeros();
                    let mut run = tz;
                    while run >= 16 {
                        ac_freq[0xF0] += 1;
                        tokens.push(ac_tag | (0xF0u32 << 16));
                        run -= 16;
                    }
                    pos += tz;
                    let val = zz[(pos + 1) as usize];
                    let (nbits, extra) = encode_coeff(val);
                    let sym = ((run as u8) << 4) | nbits;
                    ac_freq[usize::from(sym)] += 1;
                    tokens.push(ac_tag | (u32::from(sym) << 16) | u32::from(extra));
                    pos += 1;
                    ac_mask >>= tz + 1;
                }
                if pos < 63 {
                    ac_freq[0x00] += 1;
                    tokens.push(ac_tag);
                }
                Ok(())
            }
        }
    }
}

// ─── JPEG marker writers ────────────────────────────────────────────────────────────────────────

fn write_jfif_app0(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00]);
}

fn write_dqt(out: &mut Vec<u8>, table_id: u8, qt: &QuantTable) {
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, table_id]);
    for &nat_idx in &ZIGZAG {
        out.push(qt.q[nat_idx] as u8);
    }
}

fn write_sof0(out: &mut Vec<u8>, width: u16, height: u16, components: &[(u8, u8, u8)]) {
    let len = (8 + 3 * components.len()) as u16;
    out.extend_from_slice(&[0xFF, 0xC0]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(8);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.push(components.len() as u8);
    for &(id, sampling, q_id) in components {
        out.extend_from_slice(&[id, sampling, q_id]);
    }
}

fn write_dht(out: &mut Vec<u8>, class_and_id: u8, bits: &[u8; 16], vals: &[u8]) {
    let len = (2 + 1 + 16 + vals.len()) as u16;
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(class_and_id);
    out.extend_from_slice(bits);
    out.extend_from_slice(vals);
}

fn write_sos(out: &mut Vec<u8>, components: &[(u8, u8)]) {
    let len = (6 + 2 * components.len()) as u16;
    out.extend_from_slice(&[0xFF, 0xDA]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(components.len() as u8);
    for &(id, td_ta) in components {
        out.extend_from_slice(&[id, td_ta]);
    }
    out.extend_from_slice(&[0x00, 0x3F, 0x00]);
}

// ─── Public entry point ─────────────────────────────────────────────────────────────────────────

/// Encodes `input` into a baseline 8-bit JPEG stream using the best SIMD backend detected on the
/// current CPU (producing identical bytes to the scalar backend).
pub(crate) fn encode(input: EncodeInput<'_>, width: u16, height: u16, options: EncodeOptions) -> Result<Vec<u8>, EncodeError> {
    encode_with_backend(input, width, height, options, SimdBackend::detect())
}

pub(super) fn encode_with_backend(
    input: EncodeInput<'_>,
    width: u16,
    height: u16,
    options: EncodeOptions,
    backend: SimdBackend,
) -> Result<Vec<u8>, EncodeError> {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 {
        return Err(EncodeError::InvalidInput(format!("JPEG dimensions must be non-zero, got {w}x{h}")));
    }
    let npix = w.checked_mul(h).ok_or_else(|| EncodeError::InvalidInput(format!("JPEG dimensions {w}x{h} overflow pixel count")))?;

    // Validate input lengths with overflow-checked multiplication (important on 32-bit targets).
    match &input {
        EncodeInput::Gray(data) if data.len() != npix => {
            return Err(EncodeError::InvalidInput(format!("JPEG gray buffer has {} bytes, expected {npix}", data.len())));
        }
        EncodeInput::RgbInterleaved(data) => {
            let expected =
                npix.checked_mul(3).ok_or_else(|| EncodeError::InvalidInput(format!("JPEG RGB dimensions {w}x{h} overflow byte count")))?;
            if data.len() != expected {
                return Err(EncodeError::InvalidInput(format!("JPEG RGB buffer has {} bytes, expected {expected}", data.len())));
            }
        }
        EncodeInput::RgbPlanar { r, g, b } if r.len() != npix || g.len() != npix || b.len() != npix => {
            return Err(EncodeError::InvalidInput(format!(
                "JPEG planar RGB buffers have ({}, {}, {}) bytes, expected {npix}",
                r.len(),
                g.len(),
                b.len()
            )));
        }
        EncodeInput::RawInterleaved { data, components } => {
            let n = usize::from(*components);
            if !(1..=4).contains(&n) {
                return Err(EncodeError::InvalidInput(format!("JPEG supports 1 to 4 raw components, got {n}")));
            }
            let expected = npix
                .checked_mul(n)
                .ok_or_else(|| EncodeError::InvalidInput(format!("JPEG raw dimensions {w}x{h}x{n} overflow byte count")))?;
            if data.len() != expected {
                return Err(EncodeError::InvalidInput(format!(
                    "JPEG raw buffer has {} bytes, expected {expected} for {w}x{h}x{n}",
                    data.len()
                )));
            }
        }
        _ => {}
    }

    let luma_qt = QuantTable::from_natural(scale_quant_table(&ANNEX_K_LUMA, options.quality));
    let is_ycbcr = matches!(input, EncodeInput::RgbInterleaved(_) | EncodeInput::RgbPlanar { .. });
    let has_chroma_tables = is_ycbcr && options.quant_tables == QuantTables::Standard;
    let chroma_qt = if has_chroma_tables { QuantTable::from_natural(scale_quant_table(&ANNEX_K_CHROMA, options.quality)) } else { luma_qt };
    let use_chroma_huff = is_ycbcr;

    // Frame and scan component descriptors.
    let mut sof_comps = Vec::with_capacity(4);
    let mut sos_comps = Vec::with_capacity(4);
    match &input {
        EncodeInput::Gray(_) => {
            sof_comps.push((1u8, 0x11u8, 0u8));
            sos_comps.push((1u8, 0x00u8));
        }
        EncodeInput::RgbInterleaved(_) | EncodeInput::RgbPlanar { .. } => {
            let y_samp = if options.subsampling == Subsampling::S420 { 0x22 } else { 0x11 };
            let c_q = if has_chroma_tables { 1 } else { 0 };
            sof_comps.push((1, y_samp, 0));
            sof_comps.push((2, 0x11, c_q));
            sof_comps.push((3, 0x11, c_q));
            sos_comps.push((1, 0x00));
            sos_comps.push((2, 0x11));
            sos_comps.push((3, 0x11));
        }
        EncodeInput::RawInterleaved { components, .. } => {
            for id in 0..*components {
                sof_comps.push((id, 0x11, 0));
                sos_comps.push((id, 0x00));
            }
        }
    }

    // Reserve a reasonable output capacity to avoid repeated reallocations.
    let est_out = (npix / 2).clamp(1024, 64 * 1024 * 1024);
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, est_out, "the JPEG output").map_err(|e| EncodeError::Resource(e.to_string()))?;

    // SOI + optional JFIF + DQT + SOF0.
    out.extend_from_slice(&[0xFF, 0xD8]);
    if options.write_jfif {
        write_jfif_app0(&mut out);
    }
    write_dqt(&mut out, 0, &luma_qt);
    if has_chroma_tables {
        write_dqt(&mut out, 1, &chroma_qt);
    }
    write_sof0(&mut out, width, height, &sof_comps);

    if !options.optimize_huffman {
        write_dht(&mut out, 0x00, &STD_DC_LUMA_BITS, &STD_DC_LUMA_VALS);
        write_dht(&mut out, 0x10, &STD_AC_LUMA_BITS, &STD_AC_LUMA_VALS);
        if use_chroma_huff {
            write_dht(&mut out, 0x01, &STD_DC_CHROMA_BITS, &STD_DC_CHROMA_VALS);
            write_dht(&mut out, 0x11, &STD_AC_CHROMA_BITS, &STD_AC_CHROMA_VALS);
        }
        write_sos(&mut out, &sos_comps);
        let mut sink = EntropySink::Direct {
            bw: BitWriter::new(&mut out),
            luts: [STD_DC_LUMA_LUT, STD_AC_LUMA_LUT, STD_DC_CHROMA_LUT, STD_AC_CHROMA_LUT],
        };
        encode_mcu_strips(backend, &input, w, h, options.subsampling, &luma_qt, &chroma_qt, &mut sink)?;
        if let EntropySink::Direct { bw, .. } = sink {
            bw.finish()?;
        }
        out.extend_from_slice(&[0xFF, 0xD9]);
        return Ok(out);
    }

    // Two-pass optimized Huffman coding: collect compact tokens & symbol frequencies in Pass 1.
    let est_blocks = match &input {
        EncodeInput::Gray(_) => w.div_ceil(8) * h.div_ceil(8),
        EncodeInput::RgbInterleaved(_) | EncodeInput::RgbPlanar { .. } => {
            if options.subsampling == Subsampling::S420 {
                w.div_ceil(16) * h.div_ceil(16) * 6
            } else {
                w.div_ceil(8) * h.div_ceil(8) * 3
            }
        }
        EncodeInput::RawInterleaved { components, .. } => w.div_ceil(8) * h.div_ceil(8) * usize::from(*components),
    };
    let mut tokens = Vec::new();
    let est_tokens = est_blocks.saturating_mul(8).min(8 * 1024 * 1024);
    crate::dataset::fallible::reserve(&mut tokens, est_tokens, "JPEG Huffman tokens").map_err(|e| EncodeError::Resource(e.to_string()))?;

    let mut sink = EntropySink::Optimize { tokens, freq: [[0u64; 256]; 4] };
    encode_mcu_strips(backend, &input, w, h, options.subsampling, &luma_qt, &chroma_qt, &mut sink)?;

    let EntropySink::Optimize { tokens, freq } = sink else { unreachable!() };
    let dc0 = build_optimal_huffman(&freq[0]);
    let ac0 = build_optimal_huffman(&freq[1]);
    write_dht(&mut out, 0x00, &dc0.bits, &dc0.vals);
    write_dht(&mut out, 0x10, &ac0.bits, &ac0.vals);
    let mut luts = [build_combined_lut(&dc0), build_combined_lut(&ac0), [0u64; 256], [0u64; 256]];
    if use_chroma_huff {
        let dc1 = build_optimal_huffman(&freq[2]);
        let ac1 = build_optimal_huffman(&freq[3]);
        write_dht(&mut out, 0x01, &dc1.bits, &dc1.vals);
        write_dht(&mut out, 0x11, &ac1.bits, &ac1.vals);
        luts[2] = build_combined_lut(&dc1);
        luts[3] = build_combined_lut(&ac1);
    }
    write_sos(&mut out, &sos_comps);

    // Pass 2: tight flat loop writing all tokens into the bitstream.
    let mut bw = BitWriter::new(&mut out);
    for &tok in &tokens {
        let tbl = (tok >> 24) as usize;
        let sym = ((tok >> 16) & 0xFF) as usize;
        let extra = u64::from(tok & 0xFFFF);
        let entry = luts[tbl][sym];
        bw.put_bits((entry & 0xFFFF_FFFF) | extra, (entry >> 32) as u32)?;
    }
    bw.finish()?;
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn encode_mcu_strips(
    backend: SimdBackend,
    input: &EncodeInput<'_>,
    w: usize,
    h: usize,
    subsampling: Subsampling,
    luma_qt: &QuantTable,
    chroma_qt: &QuantTable,
    sink: &mut EntropySink<'_>,
) -> Result<(), EncodeError> {
    match input {
        EncodeInput::Gray(data) => encode_gray(backend, data, w, h, luma_qt, sink),
        EncodeInput::RgbPlanar { r, g, b } => match subsampling {
            Subsampling::S420 => encode_ycbcr_420(backend, w, h, luma_qt, chroma_qt, sink, |sy0, sy1, y_top, y_bot, cb_row, cr_row| {
                rgb_planar_420_pair(
                    backend,
                    &r[sy0 * w..(sy0 + 1) * w],
                    &g[sy0 * w..(sy0 + 1) * w],
                    &b[sy0 * w..(sy0 + 1) * w],
                    &r[sy1 * w..(sy1 + 1) * w],
                    &g[sy1 * w..(sy1 + 1) * w],
                    &b[sy1 * w..(sy1 + 1) * w],
                    w,
                    y_top,
                    y_bot,
                    cb_row,
                    cr_row,
                );
            }),
            Subsampling::S444 => encode_ycbcr_444(backend, w, h, luma_qt, chroma_qt, sink, |sy, y_row, cb_row, cr_row| {
                rgb_planar_444_row(
                    backend,
                    &r[sy * w..(sy + 1) * w],
                    &g[sy * w..(sy + 1) * w],
                    &b[sy * w..(sy + 1) * w],
                    w,
                    y_row,
                    cb_row,
                    cr_row,
                );
            }),
        },
        EncodeInput::RgbInterleaved(data) => {
            let row_bytes = w * 3;
            match subsampling {
                Subsampling::S420 => encode_ycbcr_420(backend, w, h, luma_qt, chroma_qt, sink, |sy0, sy1, y_top, y_bot, cb_row, cr_row| {
                    rgb_interleaved_420_pair(
                        backend,
                        &data[sy0 * row_bytes..(sy0 + 1) * row_bytes],
                        &data[sy1 * row_bytes..(sy1 + 1) * row_bytes],
                        w,
                        y_top,
                        y_bot,
                        cb_row,
                        cr_row,
                    );
                }),
                Subsampling::S444 => encode_ycbcr_444(backend, w, h, luma_qt, chroma_qt, sink, |sy, y_row, cb_row, cr_row| {
                    rgb_interleaved_444_row(backend, &data[sy * row_bytes..(sy + 1) * row_bytes], w, y_row, cb_row, cr_row);
                }),
            }
        }
        EncodeInput::RawInterleaved { data, components } => encode_raw_interleaved(backend, data, *components, w, h, luma_qt, sink),
    }
}

fn alloc_strip(len: usize) -> Result<Vec<i16>, EncodeError> {
    crate::dataset::fallible::filled(len, 0i16, "a JPEG MCU strip").map_err(|e| EncodeError::Resource(e.to_string()))
}

fn fill_level_shifted_row(src: &[u8], dst: &mut [i16]) {
    let w = src.len();
    for (d, &s) in dst[..w].iter_mut().zip(src.iter()) {
        *d = i16::from(s) - 128;
    }
    if w < dst.len() {
        let last = dst[w - 1];
        dst[w..].fill(last);
    }
}

fn encode_gray(
    backend: SimdBackend,
    data: &[u8],
    w: usize,
    h: usize,
    qt: &QuantTable,
    sink: &mut EntropySink<'_>,
) -> Result<(), EncodeError> {
    let mcu_cols = w.div_ceil(8);
    let padded_w = mcu_cols * 8;
    let mut strip = alloc_strip(8 * padded_w)?;
    let mut dc_pred = 0i16;
    let mut blk_a = [0i16; 64];
    let mut blk_b = [0i16; 64];

    for y0 in (0..h).step_by(8) {
        for r in 0..8 {
            let sy = (y0 + r).min(h - 1);
            fill_level_shifted_row(&data[sy * w..(sy + 1) * w], &mut strip[r * padded_w..(r + 1) * padded_w]);
        }
        let mut bx = 0;
        while bx + 1 < mcu_cols {
            fdct_quant_2blocks(backend, &strip, padded_w, bx * 8, &strip, padded_w, (bx + 1) * 8, qt, &mut blk_a, &mut blk_b);
            sink.emit_block(backend, &blk_a, &mut dc_pred, false)?;
            sink.emit_block(backend, &blk_b, &mut dc_pred, false)?;
            bx += 2;
        }
        if bx < mcu_cols {
            fdct_quant_1block(backend, &strip, padded_w, bx * 8, qt, &mut blk_a);
            sink.emit_block(backend, &blk_a, &mut dc_pred, false)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_ycbcr_420(
    backend: SimdBackend,
    w: usize,
    h: usize,
    luma_qt: &QuantTable,
    chroma_qt: &QuantTable,
    sink: &mut EntropySink<'_>,
    mut fill_pair: impl FnMut(usize, usize, &mut [i16], &mut [i16], &mut [i16], &mut [i16]),
) -> Result<(), EncodeError> {
    let mcu_cols = w.div_ceil(16);
    let padded_w = mcu_cols * 16;
    let chroma_w = mcu_cols * 8;
    let mut y_strip = alloc_strip(16 * padded_w)?;
    let mut cb_strip = alloc_strip(8 * chroma_w)?;
    let mut cr_strip = alloc_strip(8 * chroma_w)?;
    let mut dc_pred = [0i16; 3];
    let mut blk_a = [0i16; 64];
    let mut blk_b = [0i16; 64];

    for y0 in (0..h).step_by(16) {
        for pair in 0..8 {
            let sy0 = (y0 + pair * 2).min(h - 1);
            let sy1 = (y0 + pair * 2 + 1).min(h - 1);
            let (y_top, y_rest) = y_strip[(pair * 2) * padded_w..].split_at_mut(padded_w);
            let y_bot = &mut y_rest[..padded_w];
            let cb_row = &mut cb_strip[pair * chroma_w..(pair + 1) * chroma_w];
            let cr_row = &mut cr_strip[pair * chroma_w..(pair + 1) * chroma_w];
            fill_pair(sy0, sy1, y_top, y_bot, cb_row, cr_row);
        }
        let has_bottom_luma = y0 + 8 < h;
        let y_bot_strip = &y_strip[8 * padded_w..];
        for mcu_x in 0..mcu_cols {
            let y_col = mcu_x * 16;
            let c_col = mcu_x * 8;
            let has_right_luma = y_col + 8 < w;

            // Y0, Y1 (top 8x16). Any 8x8 luma block wholly outside the image is emitted as a
            // libjpeg-turbo dummy block (DC diff 0, all-zero AC).
            if has_right_luma {
                fdct_quant_2blocks(backend, &y_strip, padded_w, y_col, &y_strip, padded_w, y_col + 8, luma_qt, &mut blk_a, &mut blk_b);
                sink.emit_block(backend, &blk_a, &mut dc_pred[0], false)?;
                sink.emit_block(backend, &blk_b, &mut dc_pred[0], false)?;
            } else {
                fdct_quant_1block(backend, &y_strip, padded_w, y_col, luma_qt, &mut blk_a);
                sink.emit_block(backend, &blk_a, &mut dc_pred[0], false)?;
                sink.emit_dummy_block(false)?;
            }

            // Y2, Y3 (bottom 8x16).
            if has_bottom_luma {
                if has_right_luma {
                    fdct_quant_2blocks(
                        backend,
                        y_bot_strip,
                        padded_w,
                        y_col,
                        y_bot_strip,
                        padded_w,
                        y_col + 8,
                        luma_qt,
                        &mut blk_a,
                        &mut blk_b,
                    );
                    sink.emit_block(backend, &blk_a, &mut dc_pred[0], false)?;
                    sink.emit_block(backend, &blk_b, &mut dc_pred[0], false)?;
                } else {
                    fdct_quant_1block(backend, y_bot_strip, padded_w, y_col, luma_qt, &mut blk_a);
                    sink.emit_block(backend, &blk_a, &mut dc_pred[0], false)?;
                    sink.emit_dummy_block(false)?;
                }
            } else {
                sink.emit_dummy_block(false)?;
                sink.emit_dummy_block(false)?;
            }

            // Cb, Cr.
            fdct_quant_2blocks(backend, &cb_strip, chroma_w, c_col, &cr_strip, chroma_w, c_col, chroma_qt, &mut blk_a, &mut blk_b);
            sink.emit_block(backend, &blk_a, &mut dc_pred[1], true)?;
            sink.emit_block(backend, &blk_b, &mut dc_pred[2], true)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_ycbcr_444(
    backend: SimdBackend,
    w: usize,
    h: usize,
    luma_qt: &QuantTable,
    chroma_qt: &QuantTable,
    sink: &mut EntropySink<'_>,
    mut fill_row: impl FnMut(usize, &mut [i16], &mut [i16], &mut [i16]),
) -> Result<(), EncodeError> {
    let mcu_cols = w.div_ceil(8);
    let padded_w = mcu_cols * 8;
    let mut y_strip = alloc_strip(8 * padded_w)?;
    let mut cb_strip = alloc_strip(8 * padded_w)?;
    let mut cr_strip = alloc_strip(8 * padded_w)?;
    let mut dc_pred = [0i16; 3];
    let mut blk_y = [0i16; 64];
    let mut blk_cb = [0i16; 64];
    let mut blk_cr = [0i16; 64];

    for y0 in (0..h).step_by(8) {
        for r in 0..8 {
            let sy = (y0 + r).min(h - 1);
            fill_row(
                sy,
                &mut y_strip[r * padded_w..(r + 1) * padded_w],
                &mut cb_strip[r * padded_w..(r + 1) * padded_w],
                &mut cr_strip[r * padded_w..(r + 1) * padded_w],
            );
        }
        for mcu_x in 0..mcu_cols {
            let col = mcu_x * 8;
            fdct_quant_1block(backend, &y_strip, padded_w, col, luma_qt, &mut blk_y);
            fdct_quant_2blocks(backend, &cb_strip, padded_w, col, &cr_strip, padded_w, col, chroma_qt, &mut blk_cb, &mut blk_cr);
            sink.emit_block(backend, &blk_y, &mut dc_pred[0], false)?;
            sink.emit_block(backend, &blk_cb, &mut dc_pred[1], true)?;
            sink.emit_block(backend, &blk_cr, &mut dc_pred[2], true)?;
        }
    }
    Ok(())
}

fn encode_raw_interleaved(
    backend: SimdBackend,
    data: &[u8],
    components: u8,
    w: usize,
    h: usize,
    qt: &QuantTable,
    sink: &mut EntropySink<'_>,
) -> Result<(), EncodeError> {
    let n = usize::from(components);
    let mcu_cols = w.div_ceil(8);
    let padded_w = mcu_cols * 8;
    let row_bytes = w * n;
    let mut strips: Vec<Vec<i16>> = (0..n).map(|_| alloc_strip(8 * padded_w)).collect::<Result<_, _>>()?;
    let mut dc_pred = [0i16; 4];
    let mut blk_a = [0i16; 64];
    let mut blk_b = [0i16; 64];

    for y0 in (0..h).step_by(8) {
        for r in 0..8 {
            let sy = (y0 + r).min(h - 1);
            let src = &data[sy * row_bytes..(sy + 1) * row_bytes];
            let off = r * padded_w;
            for x in 0..w {
                let p = x * n;
                for c in 0..n {
                    strips[c][off + x] = i16::from(src[p + c]) - 128;
                }
            }
            if w < padded_w {
                for strip in &mut strips {
                    let last = strip[off + w - 1];
                    strip[off + w..off + padded_w].fill(last);
                }
            }
        }
        for mcu_x in 0..mcu_cols {
            let col = mcu_x * 8;
            let mut c = 0;
            while c + 1 < n {
                fdct_quant_2blocks(backend, &strips[c], padded_w, col, &strips[c + 1], padded_w, col, qt, &mut blk_a, &mut blk_b);
                sink.emit_block(backend, &blk_a, &mut dc_pred[c], false)?;
                sink.emit_block(backend, &blk_b, &mut dc_pred[c + 1], false)?;
                c += 2;
            }
            if c < n {
                fdct_quant_1block(backend, &strips[c], padded_w, col, qt, &mut blk_a);
                sink.emit_block(backend, &blk_a, &mut dc_pred[c], false)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jpeg::encode_simd::quantize_scalar;

    fn all_backends() -> Vec<SimdBackend> {
        let mut backends = vec![SimdBackend::Scalar];
        #[cfg(target_arch = "x86_64")]
        {
            backends.push(SimdBackend::Sse2);
            if std::arch::is_x86_feature_detected!("avx2") {
                backends.push(SimdBackend::Avx2);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            backends.push(SimdBackend::Neon);
        }
        backends
    }

    fn synthetic_rgb(w: usize, h: usize, seed: u64) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = w * h;
        let mut r = vec![0u8; n];
        let mut g = vec![0u8; n];
        let mut b = vec![0u8; n];
        let mut interleaved = vec![0u8; n * 3];
        let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        for y in 0..h {
            for x in 0..w {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let i = y * w + x;
                let noise = (state >> 56) as u8;
                let rv = ((x * 5 + y * 3) as u8).wrapping_add(noise >> 2);
                let gv = ((x * 2 + y * 7) as u8).wrapping_add((state >> 48) as u8 >> 2);
                let bv = ((x ^ y) as u8).wrapping_mul(11).wrapping_add((state >> 40) as u8 >> 2);
                r[i] = rv;
                g[i] = gv;
                b[i] = bv;
                interleaved[i * 3] = rv;
                interleaved[i * 3 + 1] = gv;
                interleaved[i * 3 + 2] = bv;
            }
        }
        (r, g, b, interleaved)
    }

    /// Reciprocal multiply-shift quantization matches exact integer division for every
    /// quantization value `1..=255` and every FDCT output `-8192..=8192`.
    #[test]
    fn reciprocal_quantization_is_exact_over_full_domain() {
        for q in 1u16..=255 {
            let qt = QuantTable::from_natural([q; 64]);
            let half_d = qt.half_d[0];
            let recip = qt.recip[0];
            let shift_mul = qt.shift_mul[0];
            for v in -8192i16..=8192 {
                let sign = v >> 15;
                let abs_v = ((v ^ sign) - sign) as u16;
                let t = abs_v.wrapping_add(half_d as u16);
                let hi = ((u32::from(t) * u32::from(recip)) >> 16) as u16;
                let qabs = ((u32::from(hi) * u32::from(shift_mul)) >> 16) as i16;
                let got = (qabs ^ sign).wrapping_sub(sign);
                let expected = quantize_scalar(v, q);
                assert_eq!(got, expected, "mismatch at q={q}, v={v}");
            }
        }
    }

    /// Every SIMD backend (AVX2, SSE2, NEON) produces the exact same JPEG bytes as the scalar
    /// backend across dimensions, qualities, subsampling modes, Huffman modes, and edge patterns.
    #[test]
    fn simd_backends_are_bit_identical_to_scalar() {
        let backends = all_backends();
        let dims = [(1u16, 1u16), (7, 9), (8, 8), (15, 17), (16, 16), (17, 31), (33, 19), (64, 48)];
        let qualities = [1u8, 10, 50, 75, 85, 95, 100];

        for &(w, h) in &dims {
            let (r, g, b, inter) = synthetic_rgb(usize::from(w), usize::from(h), u64::from(w) * 131 + u64::from(h));
            for &quality in &qualities {
                for &subsampling in &[Subsampling::S420, Subsampling::S444] {
                    for &optimize_huffman in &[false, true] {
                        let opts =
                            EncodeOptions { quality, subsampling, quant_tables: QuantTables::Standard, optimize_huffman, write_jfif: true };
                        let ref_planar =
                            encode_with_backend(EncodeInput::RgbPlanar { r: &r, g: &g, b: &b }, w, h, opts, SimdBackend::Scalar).unwrap();
                        let ref_inter = encode_with_backend(EncodeInput::RgbInterleaved(&inter), w, h, opts, SimdBackend::Scalar).unwrap();
                        assert_eq!(ref_planar, ref_inter, "planar vs interleaved differed for {w}x{h} q{quality}");

                        for &backend in &backends[1..] {
                            let got_planar =
                                encode_with_backend(EncodeInput::RgbPlanar { r: &r, g: &g, b: &b }, w, h, opts, backend).unwrap();
                            let got_inter = encode_with_backend(EncodeInput::RgbInterleaved(&inter), w, h, opts, backend).unwrap();
                            assert_eq!(
                                got_planar, ref_planar,
                                "planar {backend:?} != scalar for {w}x{h} q{quality} {subsampling:?} opt={optimize_huffman}"
                            );
                            assert_eq!(
                                got_inter, ref_inter,
                                "interleaved {backend:?} != scalar for {w}x{h} q{quality} {subsampling:?} opt={optimize_huffman}"
                            );
                        }

                        // Grayscale.
                        let ref_gray = encode_with_backend(EncodeInput::Gray(&r), w, h, opts, SimdBackend::Scalar).unwrap();
                        for &backend in &backends[1..] {
                            let got_gray = encode_with_backend(EncodeInput::Gray(&r), w, h, opts, backend).unwrap();
                            assert_eq!(got_gray, ref_gray, "gray {backend:?} != scalar for {w}x{h} q{quality} opt={optimize_huffman}");
                        }
                    }
                }
            }
        }

        // Extreme patterns: all-0, all-255, and 0/255 checkerboard (tests Pass 2 i16 bounds).
        for (name, r, g, b) in [
            ("zeros", vec![0u8; 64 * 64], vec![0u8; 64 * 64], vec![0u8; 64 * 64]),
            ("ones", vec![255u8; 64 * 64], vec![255u8; 64 * 64], vec![255u8; 64 * 64]),
            (
                "checker",
                (0..64 * 64).map(|i| if (i / 64 + i % 64) % 2 == 0 { 255 } else { 0 }).collect(),
                (0..64 * 64).map(|i| if (i / 64) % 2 == 0 { 255 } else { 0 }).collect(),
                (0..64 * 64).map(|i| if (i % 64) % 2 == 0 { 0 } else { 255 }).collect(),
            ),
            ("pure_blue", vec![0u8; 64 * 64], vec![0u8; 64 * 64], vec![255u8; 64 * 64]),
            ("pure_yellow", vec![255u8; 64 * 64], vec![255u8; 64 * 64], vec![0u8; 64 * 64]),
        ] {
            for &quality in &[1u8, 85, 100] {
                let opts = EncodeOptions {
                    quality,
                    subsampling: Subsampling::S420,
                    quant_tables: QuantTables::Standard,
                    optimize_huffman: true,
                    write_jfif: true,
                };
                let ref_bytes =
                    encode_with_backend(EncodeInput::RgbPlanar { r: &r, g: &g, b: &b }, 64, 64, opts, SimdBackend::Scalar).unwrap();
                for &backend in &backends[1..] {
                    let got = encode_with_backend(EncodeInput::RgbPlanar { r: &r, g: &g, b: &b }, 64, 64, opts, backend).unwrap();
                    assert_eq!(got, ref_bytes, "{name} {backend:?} != scalar at q{quality}");
                }
                // Decodes cleanly with both terrio and jpeg-decoder.
                let t_img = crate::jpeg::decode_file(&ref_bytes).unwrap();
                assert_eq!((t_img.width, t_img.height, t_img.components), (64, 64, 3));
                let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&ref_bytes));
                let jd_data = dec.decode().unwrap();
                assert_eq!(jd_data.len(), 64 * 64 * 3);
            }
        }
    }

    /// Raw 1-, 2-, 3-, and 4-component encoding matches across all SIMD backends and decodes
    /// cleanly with terrio's decoder.
    #[test]
    fn raw_interleaved_components_bit_identical_and_decodable() {
        let backends = all_backends();
        let (w, h) = (25u16, 19u16);
        for components in 1u8..=4 {
            let data: Vec<u8> =
                (0..usize::from(w) * usize::from(h) * usize::from(components)).map(|i| ((i * 53 + 17) % 256) as u8).collect();
            let opts = EncodeOptions {
                quality: 85,
                subsampling: Subsampling::S444,
                quant_tables: QuantTables::LumaOnly,
                optimize_huffman: false,
                write_jfif: false,
            };
            let ref_bytes =
                encode_with_backend(EncodeInput::RawInterleaved { data: &data, components }, w, h, opts, SimdBackend::Scalar).unwrap();
            for &backend in &backends[1..] {
                let got = encode_with_backend(EncodeInput::RawInterleaved { data: &data, components }, w, h, opts, backend).unwrap();
                assert_eq!(got, ref_bytes, "raw {components}-comp {backend:?} != scalar");
            }
            let decoded = crate::jpeg::decode(&ref_bytes, crate::jpeg::Color::Raw).unwrap();
            assert_eq!((decoded.width, decoded.height, decoded.components), (usize::from(w), usize::from(h), usize::from(components)));
        }
    }

    /// Annex K.2 length-limiting produces valid canonical codes of length <= 16 even for
    /// Fibonacci-skewed symbol frequencies whose unconstrained Huffman tree exceeds depth 32.
    #[test]
    fn optimal_huffman_limits_deep_trees_to_16_bits() {
        for count in [30usize, 40] {
            let mut freq = [0u64; 256];
            let (mut a, mut b) = (1u64, 1u64);
            for slot in freq.iter_mut().take(count) {
                *slot = a;
                let next = a + b;
                a = b;
                b = next;
            }
            let spec = build_optimal_huffman(&freq);
            let total: usize = spec.bits.iter().map(|&c| usize::from(c)).sum();
            assert_eq!(total, count);
            assert_eq!(spec.vals.len(), count);
            // Verify Kraft inequality (< 2^16 because pseudo-symbol 256 reserved the all-1s code).
            let kraft: u32 = spec.bits.iter().enumerate().map(|(i, &c)| u32::from(c) << (15 - i)).sum();
            assert!(kraft < (1 << 16), "Kraft sum {kraft} must stay strictly below 2^16 (count={count})");
        }
    }

    /// Invalid dimensions, buffer lengths, and raw component counts return `EncodeError::InvalidInput`.
    #[test]
    fn invalid_inputs_are_rejected() {
        let opts = EncodeOptions::default();
        assert!(encode(EncodeInput::Gray(&[]), 0, 8, opts).is_err());
        assert!(encode(EncodeInput::Gray(&[]), 8, 0, opts).is_err());
        assert!(encode(EncodeInput::Gray(&[0; 10]), 4, 4, opts).is_err());
        assert!(encode(EncodeInput::RgbInterleaved(&[0; 10]), 4, 4, opts).is_err());
        assert!(encode(EncodeInput::RgbPlanar { r: &[0; 16], g: &[0; 15], b: &[0; 16] }, 4, 4, opts).is_err());
        assert!(encode(EncodeInput::RawInterleaved { data: &[0; 80], components: 5 }, 4, 4, opts).is_err());
    }
}
