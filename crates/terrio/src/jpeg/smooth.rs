// SPDX-FileCopyrightText: Copyright (C) 1994-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2019-2020, 2022-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 1995-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2015-2016, 2018-2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdcoefct.c
//     src/jdphuff.c

//! libjpeg-turbo's progressive interblock smoothing (`jdcoefct.c`), with the coefficient precision
//! tracking it relies on (`jdphuff.c`).

use super::*;

/// Natural-order positions of DC and the first 9 zigzag AC coefficients used by libjpeg-turbo's
/// progressive block smoothing (`src/jdcoefct.c`).
pub(super) const SMOOTH_Q_POS: [usize; 10] = [0, 1, 8, 16, 9, 2, 3, 10, 17, 24];

/// Computes the final transmitted precision (`Al` in `0..=13`, or `-1` if omitted) of the first
/// 10 zigzag coefficients per component across all progressive scans (matching libjpeg-turbo's
/// `coef_bits` tracking in `src/jdphuff.c`).
pub(super) fn progressive_coef_bits(n_comps: usize, scans: &[ScanMeta]) -> Vec<[i8; 10]> {
    let mut bits = vec![[-1i8; 10]; n_comps];
    for scan in scans {
        let se = scan.se.min(9);
        if scan.ss > se {
            continue;
        }
        for &(ci, _, _) in &scan.comps {
            for b in &mut bits[ci][scan.ss..=se] {
                *b = scan.al as i8;
            }
        }
    }
    bits
}

/// Whether libjpeg-turbo's progressive interblock smoothing (`src/jdcoefct.c` `smoothing_ok`)
/// applies to this stream and can modify at least one coefficient.
pub(super) fn smoothing_active(header: &JpegHeader, comp_qt: &[[u16; 64]], coef_bits: &[[i8; 10]]) -> bool {
    if !header.progressive {
        return false;
    }
    let mut useful = false;
    for (qt, bits) in comp_qt.iter().zip(coef_bits.iter()) {
        // Verify DC and the first 9 AC quantizers are nonzero to avoid divide-by-zero.
        if SMOOTH_Q_POS.iter().any(|&pos| qt[pos] == 0) {
            return false;
        }
        // DC values must be at least partly known for every component.
        if bits[0] < 0 {
            return false;
        }
        // Positions 6..=9 are only estimated when `change_dc` is true (all 1..=9 == -1), which
        // already implies positions 1..=5 are nonzero. So smoothing alters output iff at least one
        // of positions 1..=5 was omitted or left unrefined (`Al > 0`).
        if bits[1..6].iter().any(|&b| b != 0) {
            useful = true;
        }
    }
    useful
}

#[inline]
pub(super) fn smooth_pred(num: i64, q: i64, al: i8) -> i16 {
    let mut pred = if num >= 0 { ((q << 7) + num) / (q << 8) } else { ((q << 7) - num) / (q << 8) };
    if al > 0 && pred >= (1i64 << al) {
        pred = (1i64 << al) - 1;
    }
    if num < 0 {
        pred = -pred;
    }
    pred as i16
}

/// Estimates missing or unrefined low-frequency AC coefficients (and DC when no AC band 1..=9 was
/// transmitted) from a 5x5 neighborhood of block DC values, reproducing libjpeg-turbo 3.2.1
/// `src/jdcoefct.c` (`decompress_smooth_data`).
#[allow(clippy::too_many_arguments)]
pub(super) fn smooth_block(block: &[i16; 64], dc: &[[i64; 5]; 5], qt: &[u16; 64], coef_bits: &[i8; 10], change_dc: bool) -> [i32; 64] {
    let mut w = *block;
    let [dc01, dc02, dc03, dc04, dc05] = dc[0];
    let [dc06, dc07, dc08, dc09, dc10] = dc[1];
    let [dc11, dc12, dc13, dc14, dc15] = dc[2];
    let [dc16, dc17, dc18, dc19, dc20] = dc[3];
    let [dc21, dc22, dc23, dc24, dc25] = dc[4];
    let q00 = i64::from(qt[0]);

    // AC01 (zigzag 1, natural 1)
    let al = coef_bits[1];
    if al != 0 && w[1] == 0 {
        let num = q00
            * if change_dc {
                -dc01 - dc02 + dc04 + dc05 - 3 * dc06 + 13 * dc07 - 13 * dc09 + 3 * dc10 - 3 * dc11 + 38 * dc12 - 38 * dc14 + 3 * dc15
                    - 3 * dc16
                    + 13 * dc17
                    - 13 * dc19
                    + 3 * dc20
                    - dc21
                    - dc22
                    + dc24
                    + dc25
            } else {
                -7 * dc11 + 50 * dc12 - 50 * dc14 + 7 * dc15
            };
        w[1] = smooth_pred(num, i64::from(qt[1]), al);
    }
    // AC10 (zigzag 2, natural 8)
    let al = coef_bits[2];
    if al != 0 && w[8] == 0 {
        let num = q00
            * if change_dc {
                -dc01 - 3 * dc02 - 3 * dc03 - 3 * dc04 - dc05 - dc06 + 13 * dc07 + 38 * dc08 + 13 * dc09 - dc10 + dc16
                    - 13 * dc17
                    - 38 * dc18
                    - 13 * dc19
                    + dc20
                    + dc21
                    + 3 * dc22
                    + 3 * dc23
                    + 3 * dc24
                    + dc25
            } else {
                -7 * dc03 + 50 * dc08 - 50 * dc18 + 7 * dc23
            };
        w[8] = smooth_pred(num, i64::from(qt[8]), al);
    }
    // AC20 (zigzag 3, natural 16)
    let al = coef_bits[3];
    if al != 0 && w[16] == 0 {
        let num = q00
            * if change_dc {
                dc03 + 2 * dc07 + 7 * dc08 + 2 * dc09 - 5 * dc12 - 14 * dc13 - 5 * dc14 + 2 * dc17 + 7 * dc18 + 2 * dc19 + dc23
            } else {
                -dc03 + 13 * dc08 - 24 * dc13 + 13 * dc18 - dc23
            };
        w[16] = smooth_pred(num, i64::from(qt[16]), al);
    }
    // AC11 (zigzag 4, natural 9)
    let al = coef_bits[4];
    if al != 0 && w[9] == 0 {
        let num = q00
            * if change_dc {
                -dc01 + dc05 + 9 * dc07 - 9 * dc09 - 9 * dc17 + 9 * dc19 + dc21 - dc25
            } else {
                dc10 + dc16 - 10 * dc17 + 10 * dc19 - dc02 - dc20 + dc22 - dc24 + dc04 - dc06 + 10 * dc07 - 10 * dc09
            };
        w[9] = smooth_pred(num, i64::from(qt[9]), al);
    }
    // AC02 (zigzag 5, natural 2)
    let al = coef_bits[5];
    if al != 0 && w[2] == 0 {
        let num = q00
            * if change_dc {
                2 * dc07 - 5 * dc08 + 2 * dc09 + dc11 + 7 * dc12 - 14 * dc13 + 7 * dc14 + dc15 + 2 * dc17 - 5 * dc18 + 2 * dc19
            } else {
                -dc11 + 13 * dc12 - 24 * dc13 + 13 * dc14 - dc15
            };
        w[2] = smooth_pred(num, i64::from(qt[2]), al);
    }
    if change_dc {
        // AC03 (zigzag 6, natural 3)
        let al = coef_bits[6];
        if al != 0 && w[3] == 0 {
            let num = q00 * (dc07 - dc09 + 2 * dc12 - 2 * dc14 + dc17 - dc19);
            w[3] = smooth_pred(num, i64::from(qt[3]), al);
        }
        // AC12 (zigzag 7, natural 10)
        let al = coef_bits[7];
        if al != 0 && w[10] == 0 {
            let num = q00 * (dc07 - 3 * dc08 + dc09 - dc17 + 3 * dc18 - dc19);
            w[10] = smooth_pred(num, i64::from(qt[10]), al);
        }
        // AC21 (zigzag 8, natural 17)
        let al = coef_bits[8];
        if al != 0 && w[17] == 0 {
            let num = q00 * (dc07 - dc09 - 3 * dc12 + 3 * dc14 + dc17 - dc19);
            w[17] = smooth_pred(num, i64::from(qt[17]), al);
        }
        // AC30 (zigzag 9, natural 24)
        let al = coef_bits[9];
        if al != 0 && w[24] == 0 {
            let num = q00 * (dc07 + 2 * dc08 + dc09 - dc17 - 2 * dc18 - dc19);
            w[24] = smooth_pred(num, i64::from(qt[24]), al);
        }
        // DC (natural 0)
        let num = q00
            * (-2 * dc01 - 6 * dc02 - 8 * dc03 - 6 * dc04 - 2 * dc05 - 6 * dc06 + 6 * dc07 + 42 * dc08 + 6 * dc09 - 6 * dc10 - 8 * dc11
                + 42 * dc12
                + 152 * dc13
                + 42 * dc14
                - 8 * dc15
                - 6 * dc16
                + 6 * dc17
                + 42 * dc18
                + 6 * dc19
                - 6 * dc20
                - 2 * dc21
                - 6 * dc22
                - 8 * dc23
                - 6 * dc24
                - 2 * dc25);
        w[0] = smooth_pred(num, q00, -1);
    }
    w.map(i32::from)
}

/// Sliding 5-block-row DC/coefficient state allocated only for progressive streams that need
/// libjpeg-turbo's interblock smoothing (omitted or unrefined low-frequency AC coefficients).
pub(super) struct SmoothState {
    pub(super) coef_bits: Vec<[i8; 10]>,
    /// Next MCU row index to decode from the active entropy scan cursors.
    pub(super) decoded_next_my: usize,
    /// Sliding window of decoded MCU rows (`my`, optionally `my + 1`, `my + 2`), at most 3 entries.
    pub(super) ring: VecDeque<(usize, Vec<Vec<[i16; 64]>>)>,
    /// Recycled coefficient-row buffers popped from `ring`.
    pub(super) spare: Vec<Vec<Vec<[i16; 64]>>>,
    /// For each component, the DC values of the 2 block rows immediately before `ring[0]`
    /// (`[row - 2, row - 1]`).
    pub(super) prev_dc: Vec<[Vec<i16>; 2]>,
}

impl SmoothState {
    pub(super) fn new(header: &JpegHeader, coef_bits: Vec<[i8; 10]>) -> Result<Self> {
        let prev_dc = header
            .comps
            .iter()
            .map(|c| {
                let bw = crate::dataset::fallible::len(&[header.mcux, c.h], "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                let mut r0 = Vec::new();
                let mut r1 = Vec::new();
                crate::dataset::fallible::reserve(&mut r0, bw, "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                crate::dataset::fallible::reserve(&mut r1, bw, "a JPEG smoothing DC row")
                    .map_err(|e| DecodeError::Resource(e.to_string()))?;
                r0.resize(bw, 0);
                r1.resize(bw, 0);
                Ok([r0, r1])
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { coef_bits, decoded_next_my: 0, ring: VecDeque::with_capacity(3), spare: Vec::with_capacity(3), prev_dc })
    }

    pub(super) fn reset(&mut self) {
        while let Some((_, buf)) = self.ring.pop_front() {
            self.spare.push(buf);
        }
        self.decoded_next_my = 0;
        for pair in &mut self.prev_dc {
            pair[0].fill(0);
            pair[1].fill(0);
        }
    }

    pub(super) fn push_prev_dc(&mut self, header: &JpegHeader, mcu_row: &[Vec<[i16; 64]>]) {
        for (ci, c) in header.comps.iter().enumerate() {
            let bw = header.mcux * c.h;
            for v in 0..c.v {
                self.prev_dc[ci].swap(0, 1);
                let dst = &mut self.prev_dc[ci][1];
                let src = &mcu_row[ci][v * bw..(v + 1) * bw];
                for (d, blk) in dst.iter_mut().zip(src.iter()) {
                    *d = blk[0];
                }
            }
        }
    }

    /// Reads the DC value at block row offset `rel` (relative to `ring[0]`'s first block row, in
    /// `-2 .. 3 * c.v`) and column `bx` for component `ci`.
    #[inline]
    pub(super) fn dc_at(&self, header: &JpegHeader, ci: usize, rel: isize, bx: usize) -> i64 {
        let c = &header.comps[ci];
        let bw = header.mcux * c.h;
        if rel < 0 {
            let idx = (rel + 2) as usize;
            i64::from(self.prev_dc[ci][idx][bx])
        } else {
            let r = rel as usize;
            let ring_idx = r / c.v;
            let v = r % c.v;
            i64::from(self.ring[ring_idx].1[ci][v * bw + bx][0])
        }
    }
}
