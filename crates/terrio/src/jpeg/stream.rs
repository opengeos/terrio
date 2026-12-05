// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Modified 2002-2009 by Guido Vollbeding.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2009-2011, 2016, 2019, 2022-2024, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2013, Linaro Limited.
// SPDX-FileCopyrightText: Copyright (C) 2015, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 1994-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright 2009 Pierre Ossman <ossman@cendio.se> for Cendio AB
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2019-2020, 2022-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2015, 2020, Google, Inc.
// SPDX-FileCopyrightText: Copyright (C) 1991-1996, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 2010, 2015-2016, 2022, 2024-2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2019-2020, Arm Limited.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdmaster.c
//     src/jdcoefct.c
//     src/jdsample.c

//! The row-streaming decoder: DCT-scaled output layouts (`jdmaster.c`), active scans, MCU rows of
//! coefficients and samples held in O(width) memory, and the lazy window reader built on them.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct CompScale {
    pub(super) dct: usize,
    pub(super) comp_w: usize,
    pub(super) comp_h: usize,
    pub(super) hs: usize,
    pub(super) vs: usize,
    pub(super) stride: usize,
    pub(super) rows_per_mcu: usize,
}

#[derive(Debug, Clone)]
pub(super) struct ScaledLayout {
    pub(super) scale_denom: usize,
    pub(super) min_dct: usize,
    pub(super) out_width: usize,
    pub(super) mcu_out_h: usize,
    pub(super) needs_vertical_neighbor: bool,
    pub(super) comps: Vec<CompScale>,
}

impl ScaledLayout {
    pub(super) fn new(header: &JpegHeader, scale_denom: usize) -> Self {
        let min_dct = 8 / scale_denom;
        let out_width = header.width.div_ceil(scale_denom);
        let mut comps = Vec::with_capacity(header.comps.len());
        for c in &header.comps {
            // Double square `DCT_scaled_size` only when the doubled group divides the output MCU
            // sampling group evenly on both axes so `hs` and `vs` remain exact integers.
            let mut dct = min_dct;
            while dct < 8 && (header.hmax * min_dct).is_multiple_of(c.h * dct * 2) && (header.vmax * min_dct).is_multiple_of(c.v * dct * 2)
            {
                dct *= 2;
            }
            let comp_w = (header.width * c.h * dct).div_ceil(header.hmax * 8);
            let comp_h = (header.height * c.v * dct).div_ceil(header.vmax * 8);
            let hs = (header.hmax * min_dct) / (c.h * dct);
            let vs = (header.vmax * min_dct) / (c.v * dct);
            let stride = header.mcux * c.h * dct;
            let rows_per_mcu = c.v * dct;
            comps.push(CompScale { dct, comp_w, comp_h, hs, vs, stride, rows_per_mcu });
        }
        let mcu_out_h = header.vmax * min_dct;
        // libjpeg-turbo (`jdsample.c`) disables fancy upsampling for the entire frame when
        // `min_DCT_scaled_size == 1`, falling back to replication (no neighbor rows needed).
        let needs_vertical_neighbor = min_dct > 1 && comps.iter().any(|c| c.vs == 2);
        Self { scale_denom, min_dct, out_width, mcu_out_h, needs_vertical_neighbor, comps }
    }
}

pub(super) struct ActiveScan {
    pub(super) meta: ScanMeta,
    pub(super) bits: StreamBits,
    pub(super) pred: Vec<i32>,
    pub(super) eobrun: u32,
    pub(super) done: usize,
}

impl ActiveScan {
    pub(super) fn new(meta: ScanMeta, comp_count: usize, buf_cap: usize) -> Result<Self> {
        let bits = StreamBits::new(meta.data_offset, buf_cap)?;
        Ok(Self { meta, bits, pred: vec![0i32; comp_count], eobrun: 0, done: 0 })
    }

    pub(super) fn reset(&mut self) {
        self.bits.reset(self.meta.data_offset);
        self.pred.fill(0);
        self.eobrun = 0;
        self.done = 0;
    }

    /// Starts an MCU: processes a restart marker when an interval ends, then returns whether to
    /// decode the MCU. As libjpeg-turbo 3.2.1's `decode_mcu` functions (`src/jdhuff.c`,
    /// `src/jdphuff.c`), an MCU that starts with the reader out of data is not decoded: its
    /// blocks keep their coefficients (zero in a sequential scan) and the predictors and EOB
    /// run are left as they are.
    pub(super) fn start_mcu(&mut self, handle: &mut SourceHandle<'_>) -> Result<bool> {
        if self.meta.restart_interval > 0 && self.done > 0 && self.done.is_multiple_of(self.meta.restart_interval) {
            self.bits.restart(handle)?;
            self.pred.fill(0);
            self.eobrun = 0;
        }
        Ok(!self.bits.insufficient)
    }
}

pub(super) fn alloc_coef_row(header: &JpegHeader) -> Result<Vec<Vec<[i16; 64]>>> {
    header
        .comps
        .iter()
        .map(|c| {
            let blocks = crate::dataset::fallible::len(&[header.mcux, c.h, c.v], "a JPEG coefficient row")
                .map_err(|e| DecodeError::Resource(e.to_string()))?;
            let mut v = Vec::new();
            crate::dataset::fallible::reserve(&mut v, blocks, "a JPEG coefficient row")
                .map_err(|e| DecodeError::Resource(e.to_string()))?;
            v.resize(blocks, [0i16; 64]);
            Ok(v)
        })
        .collect()
}

/// Decodes one MCU row `my` of a progressive JPEG across all active scans into `coef_row`.
pub(super) fn decode_prog_coef_row(
    header: &JpegHeader,
    scans: &mut [ActiveScan],
    handle: &mut SourceHandle<'_>,
    my: usize,
    coef_row: &mut [Vec<[i16; 64]>],
) -> Result<()> {
    let mcux = header.mcux;
    for comp in coef_row.iter_mut() {
        comp.fill([0i16; 64]);
    }
    for scan in scans.iter_mut() {
        let single = scan.meta.comps.len() == 1;
        let (ss, se, ah, al) = (scan.meta.ss, scan.meta.se, scan.meta.ah, scan.meta.al);
        if ss == 0 {
            // DC scan (first or refine, interleaved or single-component).
            if single {
                let (ci, td, _) = scan.meta.comps[0];
                let dct = if ah == 0 { Some(scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone()) } else { None };
                let c = &header.comps[ci];
                let bw = mcux * c.h;
                let by_start = my * c.v;
                let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
                for by in by_start..by_end {
                    for bx in 0..scan.meta.units_x {
                        if scan.start_mcu(handle)? {
                            let mut discard = [0i16; 64];
                            let blk = if bx < bw { &mut coef_row[ci][(by - by_start) * bw + bx] } else { &mut discard };
                            if let Some(dct) = dct.as_deref() {
                                decode_prog_dc_first(&mut scan.bits, handle, dct, &mut scan.pred[ci], al, blk)?;
                            } else {
                                decode_prog_dc_refine(&mut scan.bits, handle, al, blk)?;
                            }
                        }
                        scan.done += 1;
                    }
                }
            } else {
                let tables: Vec<Option<Arc<Huffman>>> = scan
                    .meta
                    .comps
                    .iter()
                    .map(
                        |&(_, td, _)| {
                            if ah == 0 { Ok(Some(scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone())) } else { Ok(None) }
                        },
                    )
                    .collect::<Result<_>>()?;
                for ux in 0..mcux {
                    let decode = scan.start_mcu(handle)?;
                    for (si, &(ci, _, _)) in scan.meta.comps.iter().enumerate().filter(|_| decode) {
                        let c = &header.comps[ci];
                        let bw = mcux * c.h;
                        for v in 0..c.v {
                            for h in 0..c.h {
                                let blk = &mut coef_row[ci][v * bw + ux * c.h + h];
                                if let Some(dct) = tables[si].as_deref() {
                                    decode_prog_dc_first(&mut scan.bits, handle, dct, &mut scan.pred[ci], al, blk)?;
                                } else {
                                    decode_prog_dc_refine(&mut scan.bits, handle, al, blk)?;
                                }
                            }
                        }
                    }
                    scan.done += 1;
                }
            }
        } else {
            // AC scan (always single-component).
            let (ci, _, ta) = scan.meta.comps[0];
            let act = scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone();
            let c = &header.comps[ci];
            let bw = mcux * c.h;
            let by_start = my * c.v;
            let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
            for by in by_start..by_end {
                for bx in 0..scan.meta.units_x {
                    if scan.start_mcu(handle)? {
                        let mut discard = [0i16; 64];
                        let blk = if bx < bw { &mut coef_row[ci][(by - by_start) * bw + bx] } else { &mut discard };
                        if ah == 0 {
                            decode_prog_ac_first(&mut scan.bits, handle, &act, ss, se, al, &mut scan.eobrun, blk)?;
                        } else {
                            decode_prog_ac_refine(&mut scan.bits, handle, &act, ss, se, al, &mut scan.eobrun, blk)?;
                        }
                    }
                    scan.done += 1;
                }
            }
        }
    }
    Ok(())
}

/// Stateful MCU-row streaming JPEG decoder for a single resolution (`scale_denom` in `{1, 2, 4, 8}`).
/// Holds at most two MCU rows of decoded component samples plus (for progressive streams) one MCU
/// row of DCT coefficients (or up to three when block smoothing is active) — O(width) memory
/// independent of image height.
pub(crate) struct JpegStreamReader<'a> {
    pub(super) header: JpegHeader,
    pub(super) layout: ScaledLayout,
    pub(super) comp_qt: Vec<[u16; 64]>,
    pub(super) handle: SourceHandle<'a>,
    pub(super) scans: Vec<ActiveScan>,
    /// Bottom component row of `curr_my - 1`, for fancy vertical upsampling across MCU boundaries.
    pub(super) prev_last: Vec<Vec<u8>>,
    /// Decoded component samples of `curr_my`.
    pub(super) curr: Vec<Vec<u8>>,
    /// Decoded component samples of `curr_my + 1`, when vertical fancy upsampling needs it.
    pub(super) next: Vec<Vec<u8>>,
    pub(super) curr_my: Option<usize>,
    pub(super) next_loaded: bool,
    pub(super) stream_next_my: usize,
    /// Single MCU row of DCT coefficients, allocated for unsmoothed progressive streams.
    pub(super) coef_row: Vec<Vec<[i16; 64]>>,
    /// Sliding 5-block-row smoothing state, allocated only for progressive streams with omitted
    /// or unrefined low-frequency AC bands.
    pub(super) smooth: Option<SmoothState>,
    /// Per-component upsampled row buffers (`out_width` each) and scratch.
    pub(super) row_bufs: Vec<Vec<u8>>,
    pub(super) upsample_scratch: Vec<u8>,
}

impl JpegStreamReader<'static> {
    pub(super) fn open(
        source: &JpegSource,
        header: &JpegHeader,
        indexed_scans: Option<&ScanIndex>,
        scale_denom: usize,
    ) -> Result<(Self, Option<ScanIndex>)> {
        Self::open_handle(source.open()?, header, indexed_scans, scale_denom)
    }
}

impl<'a> JpegStreamReader<'a> {
    pub(super) fn open_handle(
        mut handle: SourceHandle<'a>,
        header: &JpegHeader,
        indexed_scans: Option<&ScanIndex>,
        scale_denom: usize,
    ) -> Result<(Self, Option<ScanIndex>)> {
        let (all_scans, comp_qt, newly_indexed) = match indexed_scans {
            Some((s, q)) => (s.clone(), q.clone(), None),
            None => {
                let (s, q) = header.index_scans(&mut handle)?;
                (s.clone(), q.clone(), Some((s, q)))
            }
        };
        let layout = ScaledLayout::new(header, scale_denom);
        // Track final transmitted precision across ALL scans before filtering AC scans for 1/8
        // overviews, so DC-only progressive streams still apply DC smoothing at 1/8 scale while
        // full-precision progressive streams keep the direct zero-overhead IDCT path.
        let smooth = if header.progressive {
            let coef_bits = progressive_coef_bits(header.comps.len(), &all_scans);
            if smoothing_active(header, &comp_qt, &coef_bits) { Some(SmoothState::new(header, coef_bits)?) } else { None }
        } else {
            None
        };
        // For progressive 1/8 overviews, AC scans for components using 1x1 DC-only IDCT are not needed.
        let needed_scans: Vec<ScanMeta> = all_scans
            .into_iter()
            .filter(|s| !header.progressive || s.ss == 0 || s.comps.iter().any(|&(ci, _, _)| layout.comps[ci].dct > 1))
            .collect();
        let buf_cap = if needed_scans.len() <= 1 {
            64 * 1024
        } else if needed_scans.len() <= 16 {
            4 * 1024
        } else {
            1024
        };
        let mut scans = Vec::new();
        crate::dataset::fallible::reserve(&mut scans, needed_scans.len(), "JPEG scan readers")
            .map_err(|e| DecodeError::Resource(e.to_string()))?;
        for m in needed_scans {
            scans.push(ActiveScan::new(m, header.comps.len(), buf_cap)?);
        }

        let prev_last = if layout.needs_vertical_neighbor {
            layout.comps.iter().map(|c| zeroed(&[c.stride], "a JPEG row")).collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let curr = layout.comps.iter().map(|c| zeroed(&[c.stride, c.rows_per_mcu], "a JPEG MCU row")).collect::<Result<Vec<_>>>()?;
        let next = if layout.needs_vertical_neighbor {
            layout.comps.iter().map(|c| zeroed(&[c.stride, c.rows_per_mcu], "a JPEG MCU row")).collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let coef_row = if header.progressive && smooth.is_none() { alloc_coef_row(header)? } else { Vec::new() };
        let row_bufs = header.comps.iter().map(|_| zeroed(&[layout.out_width], "a JPEG output row")).collect::<Result<Vec<_>>>()?;

        Ok((
            Self {
                header: header.clone(),
                layout,
                comp_qt,
                handle,
                scans,
                prev_last,
                curr,
                next,
                curr_my: None,
                next_loaded: false,
                stream_next_my: 0,
                coef_row,
                smooth,
                row_bufs,
                upsample_scratch: Vec::new(),
            },
            newly_indexed,
        ))
    }

    pub(crate) fn scale_denom(&self) -> usize {
        self.layout.scale_denom
    }

    pub(super) fn reset(&mut self) {
        for s in &mut self.scans {
            s.reset();
        }
        if let Some(smooth) = &mut self.smooth {
            smooth.reset();
        }
        self.curr_my = None;
        self.next_loaded = false;
        self.stream_next_my = 0;
    }

    /// Decodes MCU row `my` from the active scan cursors. When `dst_is_next` is true, writes IDCT
    /// output into `self.next`; otherwise into `self.curr`. When `run_idct` is false, advances the
    /// entropy streams without running IDCT.
    pub(super) fn decode_mcu_row(&mut self, my: usize, dst_is_next: bool, run_idct: bool) -> Result<()> {
        let mcux = self.header.mcux;
        if !self.header.progressive {
            let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
            let mut block = [0i32; 64];
            for scan in &mut self.scans {
                let single = scan.meta.comps.len() == 1;
                if single {
                    let (ci, td, ta) = scan.meta.comps[0];
                    let dct = scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone();
                    let act = scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone();
                    let c = &self.header.comps[ci];
                    let cs = &self.layout.comps[ci];
                    let by_start = my * c.v;
                    let by_end = ((my + 1) * c.v).min(scan.meta.units_y);
                    for by in by_start..by_end {
                        for bx in 0..scan.meta.units_x {
                            if scan.start_mcu(&mut self.handle)? {
                                decode_baseline_block(&mut scan.bits, &mut self.handle, &dct, &act, &mut scan.pred[ci], &mut block)?;
                            } else {
                                block.fill(0);
                            }
                            if run_idct && bx < mcux * c.h {
                                let at = (by - by_start) * cs.dct * cs.stride + bx * cs.dct;
                                idct_scaled(cs.dct, &block, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                            }
                            scan.done += 1;
                        }
                    }
                } else {
                    let tables: Vec<(Arc<Huffman>, Arc<Huffman>)> = scan
                        .meta
                        .comps
                        .iter()
                        .map(|&(_, td, ta)| {
                            Ok((
                                scan.meta.dc[td].as_ref().ok_or("missing DC table")?.clone(),
                                scan.meta.ac[ta].as_ref().ok_or("missing AC table")?.clone(),
                            ))
                        })
                        .collect::<Result<_>>()?;
                    for ux in 0..mcux {
                        let decode = scan.start_mcu(&mut self.handle)?;
                        for (si, &(ci, _, _)) in scan.meta.comps.iter().enumerate() {
                            let c = &self.header.comps[ci];
                            let cs = &self.layout.comps[ci];
                            let (dct, act) = (&tables[si].0, &tables[si].1);
                            for v in 0..c.v {
                                for h in 0..c.h {
                                    if decode {
                                        decode_baseline_block(&mut scan.bits, &mut self.handle, dct, act, &mut scan.pred[ci], &mut block)?;
                                    } else {
                                        block.fill(0);
                                    }
                                    if run_idct {
                                        let bx = ux * c.h + h;
                                        let at = v * cs.dct * cs.stride + bx * cs.dct;
                                        idct_scaled(cs.dct, &block, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                                    }
                                }
                            }
                        }
                        scan.done += 1;
                    }
                }
            }
            return Ok(());
        }

        if let Some(mut smooth) = self.smooth.take() {
            let res = self.decode_smoothed_mcu_row(&mut smooth, my, dst_is_next, run_idct);
            self.smooth = Some(smooth);
            return res;
        }

        // Unsmoothed progressive stream: accumulate all scans for MCU row `my` into the
        // single-MCU-row coefficient buffer, then IDCT if needed.
        decode_prog_coef_row(&self.header, &mut self.scans, &mut self.handle, my, &mut self.coef_row)?;
        if run_idct {
            let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
            for (ci, c) in self.header.comps.iter().enumerate() {
                let cs = &self.layout.comps[ci];
                let bw = mcux * c.h;
                for v in 0..c.v {
                    for bx in 0..bw {
                        let coef_i32 = self.coef_row[ci][v * bw + bx].map(i32::from);
                        let at = v * cs.dct * cs.stride + bx * cs.dct;
                        idct_scaled(cs.dct, &coef_i32, &self.comp_qt[ci], &mut dst[ci][at..], cs.stride);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn decode_smoothed_mcu_row(&mut self, smooth: &mut SmoothState, my: usize, dst_is_next: bool, run_idct: bool) -> Result<()> {
        let mcuy = self.header.mcuy;
        let last_my = mcuy - 1;
        // Drop MCU rows earlier than `my`, recording their DC values into `prev_dc` and recycling
        // their coefficient buffers.
        while smooth.ring.front().is_some_and(|&(row_my, _)| row_my < my) {
            let (_, buf) = smooth.ring.pop_front().expect("checked");
            smooth.push_prev_dc(&self.header, &buf);
            smooth.spare.push(buf);
        }
        // When skipping rows before the target, decode only up to `my` (still recording `prev_dc`).
        // When running IDCT on `my`, look ahead up to 2 MCU rows so 5x5 DC neighbors are available.
        let need_through = if run_idct { (my + 2).min(last_my) } else { my };
        while smooth.decoded_next_my <= need_through {
            let dec_my = smooth.decoded_next_my;
            let mut buf = match smooth.spare.pop() {
                Some(b) => b,
                None => alloc_coef_row(&self.header)?,
            };
            decode_prog_coef_row(&self.header, &mut self.scans, &mut self.handle, dec_my, &mut buf)?;
            smooth.decoded_next_my += 1;
            if dec_my < my {
                smooth.push_prev_dc(&self.header, &buf);
                smooth.spare.push(buf);
            } else {
                smooth.ring.push_back((dec_my, buf));
            }
        }
        if !run_idct {
            if smooth.ring.front().is_some_and(|&(row_my, _)| row_my == my) {
                let (_, buf) = smooth.ring.pop_front().expect("checked");
                smooth.push_prev_dc(&self.header, &buf);
                smooth.spare.push(buf);
            }
            return Ok(());
        }

        debug_assert_eq!(smooth.ring.front().map(|&(m, _)| m), Some(my));
        let dst = if dst_is_next { &mut self.next } else { &mut self.curr };
        for (ci, c) in self.header.comps.iter().enumerate() {
            let cs = &self.layout.comps[ci];
            let bw = self.header.mcux * c.h;
            let width_in_blocks = (self.header.width * c.h).div_ceil(self.header.hmax).div_ceil(8);
            let height_in_blocks = (self.header.height * c.v).div_ceil(self.header.vmax).div_ceil(8);
            let block_rows = if my < last_my {
                c.v
            } else {
                let rem = height_in_blocks % c.v;
                if rem == 0 { c.v } else { rem }
            };
            // libjpeg-turbo's `decompress_smooth_data` indexes block rows with the current iMCU
            // row's `block_rows`, not the component's `height_in_blocks`: `image_block_rows =
            // block_rows * total_iMCU_rows` and `image_block_row = output_iMCU_row * block_rows +
            // block_row`. In a partial last iMCU row (`height_in_blocks % v != 0`) these are not
            // true block-row indices, but they choose libjpeg's (and so GDAL's) 5x5 DC neighbours;
            // keep them as they are. `smoothing_partial_last_mcu_row_matches_libjpeg` pins this.
            let image_block_rows = block_rows * mcuy;
            let last_col = width_in_blocks - 1;
            let bits = &smooth.coef_bits[ci];
            let change_dc = bits[1..10].iter().all(|&b| b == -1);
            let qt = &self.comp_qt[ci];

            for block_row in 0..block_rows {
                let image_block_row = my * block_rows + block_row;
                let rel = block_row as isize;
                let prev_rel = if image_block_row > 0 { rel - 1 } else { rel };
                let prev_prev_rel = if image_block_row > 1 { rel - 2 } else { prev_rel };
                let next_rel = if image_block_row + 1 < image_block_rows { rel + 1 } else { rel };
                let next_next_rel = if image_block_row + 2 < image_block_rows { rel + 2 } else { next_rel };
                let row_rels = [prev_prev_rel, prev_rel, rel, next_rel, next_next_rel];

                for bx in 0..width_in_blocks {
                    let cols = [bx.saturating_sub(2), bx.saturating_sub(1), bx, (bx + 1).min(last_col), (bx + 2).min(last_col)];
                    let mut dc = [[0i64; 5]; 5];
                    for (ri, &r_rel) in row_rels.iter().enumerate() {
                        for (ci_col, &col) in cols.iter().enumerate() {
                            dc[ri][ci_col] = smooth.dc_at(&self.header, ci, r_rel, col);
                        }
                    }
                    let blk = &smooth.ring[0].1[ci][block_row * bw + bx];
                    let workspace = smooth_block(blk, &dc, qt, bits, change_dc);
                    let at = block_row * cs.dct * cs.stride + bx * cs.dct;
                    idct_scaled(cs.dct, &workspace, qt, &mut dst[ci][at..], cs.stride);
                }
            }
        }
        Ok(())
    }

    pub(super) fn save_last_row(&mut self, from_next: bool) {
        if !self.layout.needs_vertical_neighbor {
            return;
        }
        let src = if from_next { &self.next } else { &self.curr };
        for (ci, cs) in self.layout.comps.iter().enumerate() {
            let start = (cs.rows_per_mcu - 1) * cs.stride;
            self.prev_last[ci].copy_from_slice(&src[ci][start..start + cs.stride]);
        }
    }

    pub(super) fn ensure_mcu_row(&mut self, target_my: usize) -> Result<()> {
        if self.curr_my == Some(target_my) {
            if self.layout.needs_vertical_neighbor && !self.next_loaded && target_my + 1 < self.header.mcuy {
                self.decode_mcu_row(target_my + 1, true, true)?;
                self.next_loaded = true;
                self.stream_next_my = target_my + 2;
            }
            return Ok(());
        }
        if self.curr_my.is_some_and(|m| target_my < m) {
            self.reset();
        }
        // Adjacent forward step where `self.next` already holds `target_my`.
        if self.next_loaded && self.curr_my.is_some_and(|m| m + 1 == target_my) {
            self.save_last_row(false);
            std::mem::swap(&mut self.curr, &mut self.next);
            self.curr_my = Some(target_my);
            self.next_loaded = false;
            if self.layout.needs_vertical_neighbor && target_my + 1 < self.header.mcuy {
                self.decode_mcu_row(target_my + 1, true, true)?;
                self.next_loaded = true;
                self.stream_next_my = target_my + 2;
            }
            return Ok(());
        }
        // Forward jump where `self.next` already holds `target_my - 1`.
        if self.next_loaded && self.curr_my.is_some_and(|m| m + 2 == target_my) {
            self.save_last_row(true);
            self.next_loaded = false;
        }
        while self.stream_next_my < target_my {
            let my = self.stream_next_my;
            let need_prev = self.layout.needs_vertical_neighbor && my + 1 == target_my;
            self.decode_mcu_row(my, false, need_prev)?;
            if need_prev {
                self.save_last_row(false);
            }
            self.stream_next_my += 1;
        }
        if self.layout.needs_vertical_neighbor && self.curr_my.is_some_and(|m| m + 1 == target_my) && !self.next_loaded {
            self.save_last_row(false);
        }
        self.decode_mcu_row(target_my, false, true)?;
        self.curr_my = Some(target_my);
        self.stream_next_my = target_my + 1;
        self.next_loaded = false;
        if self.layout.needs_vertical_neighbor && target_my + 1 < self.header.mcuy {
            self.decode_mcu_row(target_my + 1, true, true)?;
            self.next_loaded = true;
            self.stream_next_my = target_my + 2;
        }
        Ok(())
    }

    /// Reads a band-major pixel window `(x, y, w, h)` of `bands` (1-based) at this reader's scale
    /// into `out` (length `w * h * bands.len()`).
    pub(super) fn read_window_into(&mut self, x: usize, y: usize, w: usize, h: usize, bands: &[usize], out: &mut [u8]) -> Result<()> {
        let win_n = w * h;
        let n_comps = self.header.comps.len();
        let color = self.header.color;
        let out_width = self.layout.out_width;
        let mcu_out_h = self.layout.mcu_out_h;
        let min_dct = self.layout.min_dct;

        for out_r in 0..h {
            let gy = y + out_r;
            let my = gy / mcu_out_h;
            self.ensure_mcu_row(my)?;

            // Upsample each component into its row slice (borrowing `curr` directly when 1x1).
            for ci in 0..n_comps {
                let cs = &self.layout.comps[ci];
                let prev = if self.layout.needs_vertical_neighbor { self.prev_last[ci].as_slice() } else { &[] };
                let curr = self.curr[ci].as_slice();
                let next = if self.layout.needs_vertical_neighbor { self.next[ci].as_slice() } else { &[] };
                upsample_mcu_row(cs, min_dct, my, gy, out_width, prev, curr, next, &mut self.row_bufs[ci], &mut self.upsample_scratch);
            }
            let dst_off = out_r * w;
            if n_comps == 3 && color == Color::Rgb {
                let (cy, cb, cr) = (&self.row_bufs[0][x..x + w], &self.row_bufs[1][x..x + w], &self.row_bufs[2][x..x + w]);
                if bands == [1, 2, 3] {
                    let (r_band, rest) = out.split_at_mut(win_n);
                    let (g_band, b_band) = rest.split_at_mut(win_n);
                    let r_dst = &mut r_band[dst_off..dst_off + w];
                    let g_dst = &mut g_band[dst_off..dst_off + w];
                    let b_dst = &mut b_band[dst_off..dst_off + w];
                    for dx in 0..w {
                        let rgb = ycc(cy[dx], cb[dx], cr[dx]);
                        r_dst[dx] = rgb[0];
                        g_dst[dx] = rgb[1];
                        b_dst[dx] = rgb[2];
                    }
                } else {
                    for dx in 0..w {
                        let rgb = ycc(cy[dx], cb[dx], cr[dx]);
                        for (bi, &b1) in bands.iter().enumerate() {
                            out[bi * win_n + dst_off + dx] = rgb[b1 - 1];
                        }
                    }
                }
            } else {
                for (bi, &b1) in bands.iter().enumerate() {
                    out[bi * win_n + dst_off..bi * win_n + dst_off + w].copy_from_slice(&self.row_bufs[b1 - 1][x..x + w]);
                }
            }
        }
        Ok(())
    }
}

/// Decodes a baseline or progressive JPEG byte slice whole into an interleaved [`Image`] using
/// the row-streaming decoder without copying the compressed input bytes.
pub(super) fn decode_streaming_bytes(b: &[u8], color: Color) -> Result<Image> {
    let mut handle = SourceHandle::Slice(b);
    let header = JpegHeader::parse_handle(&mut handle, color)?;
    let (w, h, n) = (header.width, header.height, header.components);
    // Reserve the full output image fallibly before indexing/opening scans so a scanless header
    // declaring an unallocatable frame returns a typed resource refusal instead of falling back.
    let mut data = zeroed(&[w, h, n], "a JPEG image")?;
    let (mut reader, _) = JpegStreamReader::open_handle(handle, &header, None, 1)?;
    let mcu_out_h = reader.layout.mcu_out_h;
    let min_dct = reader.layout.min_dct;
    let resolved_color = header.color;
    for gy in 0..h {
        let my = gy / mcu_out_h;
        reader.ensure_mcu_row(my)?;
        for ci in 0..n {
            let cs = &reader.layout.comps[ci];
            let prev = if reader.layout.needs_vertical_neighbor { reader.prev_last[ci].as_slice() } else { &[] };
            let curr = reader.curr[ci].as_slice();
            let next = if reader.layout.needs_vertical_neighbor { reader.next[ci].as_slice() } else { &[] };
            upsample_mcu_row(cs, min_dct, my, gy, w, prev, curr, next, &mut reader.row_bufs[ci], &mut reader.upsample_scratch);
        }
        let row_out = &mut data[gy * w * n..(gy + 1) * w * n];
        if n == 1 {
            row_out.copy_from_slice(&reader.row_bufs[0]);
        } else if n == 3 && resolved_color == Color::Rgb {
            let (cy, cb, cr) = (&reader.row_bufs[0], &reader.row_bufs[1], &reader.row_bufs[2]);
            for (px, ((&yv, &cbv), &crv)) in row_out.as_chunks_mut::<3>().0.iter_mut().zip(cy.iter().zip(cb).zip(cr)) {
                *px = ycc(yv, cbv, crv);
            }
        } else {
            for (ci, row) in reader.row_bufs.iter().enumerate() {
                for (o, &v) in row_out[ci..].iter_mut().step_by(n).zip(row.iter()) {
                    *o = v;
                }
            }
        }
    }
    Ok(Image { width: w, height: h, components: n, data })
}

/// Cached scan index plus active MCU-row decoder for a lazy JPEG [`crate::cog::WindowSource`].
pub(crate) struct LazyJpegState {
    pub(super) source: JpegSource,
    pub(super) header: JpegHeader,
    pub(super) indexed_scans: Option<ScanIndex>,
    pub(super) active: Option<JpegStreamReader<'static>>,
}

impl LazyJpegState {
    pub(crate) fn new(source: JpegSource, header: JpegHeader) -> Self {
        Self { source, header, indexed_scans: None, active: None }
    }

    pub(crate) fn read_window(&mut self, scale_denom: usize, x: usize, y: usize, w: usize, h: usize, bands: &[usize]) -> Result<Vec<u8>> {
        // Allocate the requested window buffer fallibly before opening/validating the scan stream
        // so a scanless frame declaring an unallocatable size fails with a resource refusal.
        let win_n = crate::dataset::fallible::len(&[w, h], "the JPEG window").map_err(|e| DecodeError::Resource(e.to_string()))?;
        let mut out = zeroed(&[win_n, bands.len()], "the JPEG window")?;
        let need_open = self.active.as_ref().is_none_or(|r| r.scale_denom() != scale_denom);
        if need_open {
            let (reader, newly_indexed) = JpegStreamReader::open(&self.source, &self.header, self.indexed_scans.as_ref(), scale_denom)?;
            if let Some(idx) = newly_indexed {
                self.indexed_scans = Some(idx);
            }
            self.active = Some(reader);
        }
        let res = self.active.as_mut().expect("opened above").read_window_into(x, y, w, h, bands, &mut out);
        if let Err(e) = res {
            self.active = None;
            return Err(e);
        }
        Ok(out)
    }
}
