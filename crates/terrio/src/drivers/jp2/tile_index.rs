// SPDX-FileCopyrightText: Copyright (c) 2005, Frank Warmerdam <warmerdam@pobox.com>
// SPDX-FileCopyrightText: Copyright (c) 2010-2015, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2015, European Union Satellite Centre
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     gcore/gdaljp2metadata.cpp (GDALGetJPEG2000Reversibility)

//! On-demand JPEG 2000 tile-part indexing (ISO/IEC 15444-1) and virtual tile-subset streaming.
//!
//! `openjp2`'s area decoder (`opj_decode`) walks every tile-part's `SOT` header up to `EOC`
//! (and ignores `TLM` markers) even when decoding only the first tile. To avoid O(tiles) range
//! requests on remote stores, we parse `TLM` markers from the main header when present, or scan
//! `SOT` headers only until every tile intersecting the requested window is complete (`TNsot`),
//! cache the discovered byte offsets, and feed `openjp2` a virtual stream containing only the
//! header and the requested tile's tile-parts followed by `EOC`.
//!
//! Some writers declare fewer tile-parts in `TNsot` than they write, so the count alone does not
//! end a tile: a tile-part belongs to the tile its `Isot` names. The `SOT` after the last scanned
//! tile-part is read too, and the scan goes on to `EOC` once a file's tiles have their parts apart
//! from each other or one part more than declared was met. A file on disk or in memory, whose
//! headers cost next to nothing, is walked to `EOC` at its first window. `openjp2` gets the true
//! count.

use super::codec;
use crate::Result;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};

const MARKER_SOC: u8 = 0x4f;
const MARKER_COD: u8 = 0x52;
const MARKER_TLM: u8 = 0x55;
const MARKER_PLM: u8 = 0x57;
const MARKER_PPM: u8 = 0x60;
const MARKER_COM: u8 = 0x64;
const MARKER_SOT: u8 = 0x90;
const MARKER_SOD: u8 = 0x93;
const MARKER_EOC: u8 = 0xd9;

/// Matches the initial 16 KiB range request (`http::FIRST_READ`) so header inspection stays
/// inside the first cached block whenever the header fits in it.
const FIRST_READ_WINDOW: u64 = 16_384;
#[cfg(remote)]
const _: () = assert!(FIRST_READ_WINDOW == crate::http::FIRST_READ);
/// Maximum main header bytes cached in memory for virtual tile-subset streams.
const MAX_MAIN_HEADER_BYTES: usize = 16 << 20;
/// Maximum bytes inspected into the first tile-part header for reversibility metadata.
const MAX_REVERSIBILITY_BYTES: usize = 1 << 20;

/// One tile-part in the original codestream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TilePart {
    /// File offset where the tile-part's `SOT` marker (`0xFF 0x90`) starts.
    pub offset: u64,
    /// Byte length of the tile-part (`Psot`, or `codestream_end - offset` when `Psot == 0`).
    pub len: u64,
    /// True when the tile-part declared `Psot == 0` and extends to `codestream_end`
    /// (so it already covers the codestream tail/EOC and no synthetic `EOC` should follow).
    pub ends_at_codestream_end: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct TileEntry {
    /// Discovered tile-parts in codestream order (`TPsot = 0, 1, ...`).
    pub(super) parts: Vec<TilePart>,
    /// The number of tile-parts the tile's `SOT` headers declare (`TNsot`), once one does (`> 0`):
    /// the tile has at least these, and can have more.
    expected_parts: Option<u8>,
    /// Whether every `TilePart` in `parts` has been verified against its on-disk `SOT` header.
    verified: bool,
}

impl TileEntry {
    /// Whether the tile has all its parts: at the codestream's end (`eof`), as many as declared
    /// or more; before it, as many as declared when the file's counts can be relied on
    /// (`counts_hold`).
    fn is_complete(&self, eof: bool, counts_hold: bool) -> bool {
        match self.expected_parts {
            Some(n) => (eof || counts_hold) && self.parts.len() >= n as usize,
            None => eof && !self.parts.is_empty(),
        }
    }
}

/// Cached header prefix and codestream bounds used to build virtual single-tile streams.
#[derive(Debug, Clone)]
pub(super) struct CodestreamLayout {
    /// Minimal JP2 boxes before `jp2c` that `openjp2` consumes; empty for raw J2K.
    pub jp2_prefix: Vec<u8>,
    /// Main header (`SOC` .. first `SOT`) with optional index markers (`TLM`, `PLM`) stripped.
    pub main_header: Vec<u8>,
    /// File offset of the first `SOT` marker.
    pub first_sot: u64,
    /// Exclusive file offset of the codestream end (`jp2c` end for JP2, file len for J2K).
    pub codestream_end: u64,
    /// Total tile count (`tw * th`).
    pub num_tiles: u32,
}

/// What a single pass over the codestream's header markers reveals.
#[derive(Debug, Default)]
pub(super) struct InspectedCodestream {
    /// Main header (`SOC` .. first `SOT`) without `TLM`/`PLM`, when cleanly parsed.
    pub stripped_main_header: Option<Vec<u8>>,
    /// File offset of the first `SOT` marker, when found.
    pub first_sot: Option<u64>,
    /// Whether the main header holds a `PPM` marker (packed packet headers across tiles).
    pub has_ppm: bool,
    /// Bodies of `TLM` marker segments (bytes after `Ltlm`: `[Ztlm, Stlm, entries...]`).
    pub tlm_segments: Vec<Vec<u8>>,
    /// Compression reversibility string (GDAL 3.13.3's `GDALGetJPEG2000Reversibility`).
    pub reversibility: Option<&'static str>,
}

/// Mutable tile-part index cached on a [`super::Jp2Window`].
pub(super) struct TileIndex {
    tiles: HashMap<u32, TileEntry>,
    scan_pos: u64,
    from_tlm: bool,
    eof: bool,
    /// Whether a tile ends with the tile-parts it declares. `false` once a tile was found to have
    /// more, or to have its parts apart from each other, where one more can come after any other
    /// tile's, and from the start for a file walked whole: the scan then goes on to the end of the
    /// codestream.
    counts_hold: bool,
    /// Whether any `SOT` header disagreed with a tile's declared `TNsot` (differing counts or a
    /// tile-part beyond the declared count), even if that header's `Psot` was damaged.
    wrong_counts: bool,
    /// The position whose `SOT` was last looked at by [`TileIndex::look_past`].
    looked_at: Option<u64>,
    disabled: bool,
}

/// Result of resolving a set of tiles from [`TileIndex`].
pub(super) struct ResolvedTiles {
    /// Tile-parts for each requested tile, aligned with the requested `tile_ids`.
    pub per_tile: Vec<Vec<TilePart>>,
    /// Indices into `per_tile` whose `TLM`-derived offsets still need `SOT` verification.
    pub unverified: Vec<usize>,
    /// The end of the last scanned tile-part, when the `SOT` there has not been looked at yet
    /// ([`TileIndex::look_past`]).
    pub next_sot: Option<u64>,
}

impl TileIndex {
    /// Builds the initial tile-part index from any `TLM` markers parsed from the main header,
    /// or an empty on-demand `SOT` scanner starting at `layout.first_sot`. With `walk`, a scan goes
    /// through all of the codestream's tile-parts rather than to the last one declared.
    pub(super) fn new(layout: &CodestreamLayout, tlm_segments: &[Vec<u8>], walk: bool) -> Self {
        if let Some(tiles) = parse_tlm_segments(tlm_segments, layout.first_sot, layout.codestream_end, layout.num_tiles) {
            let scan_pos = layout.codestream_end;
            Self { tiles, scan_pos, from_tlm: true, eof: true, counts_hold: !walk, wrong_counts: false, looked_at: None, disabled: false }
        } else {
            let scan_pos = layout.first_sot;
            Self {
                tiles: HashMap::new(),
                scan_pos,
                from_tlm: false,
                eof: false,
                counts_hold: !walk,
                wrong_counts: false,
                looked_at: None,
                disabled: false,
            }
        }
    }

    pub(super) fn disable(&mut self) {
        self.disabled = true;
    }

    #[cfg(test)]
    pub(super) fn is_disabled(&self) -> bool {
        self.disabled
    }

    #[cfg(test)]
    pub(super) fn is_from_tlm(&self) -> bool {
        self.from_tlm
    }

    /// Discards a `TLM`-derived index and resets to on-demand `SOT` scanning from `first_sot`.
    pub(super) fn invalidate_tlm(&mut self, first_sot: u64) {
        if self.from_tlm {
            self.tiles.clear();
            self.scan_pos = first_sot;
            self.from_tlm = false;
            self.eof = false;
        }
    }

    /// Marks tiles verified (and updates any `ends_at_codestream_end` flags discovered from
    /// `Psot == 0` headers) if the index is still backed by `TLM`.
    pub(super) fn mark_verified(&mut self, verified_tiles: &[(u32, Vec<TilePart>)]) {
        if !self.from_tlm {
            return;
        }
        for (tile_id, parts) in verified_tiles {
            if let Some(entry) = self.tiles.get_mut(tile_id)
                && entry.parts.len() == parts.len()
            {
                entry.parts.clone_from(parts);
                entry.verified = true;
            }
        }
    }

    /// Looks at the `SOT` after the last scanned tile-part, once. Returns `true` when it is one
    /// more part of a tile that already has all it declares: the counts of the file are wrong, and
    /// the tiles must be resolved again. Anything else there is left for a scan to judge.
    pub(super) fn look_past(&mut self, r: &mut dyn codec::ReadSeek, layout: &CodestreamLayout) -> Result<bool> {
        if self.disabled || self.eof || !self.counts_hold || self.looked_at == Some(self.scan_pos) {
            return Ok(false);
        }
        let mut buf = [0u8; 12];
        if layout.codestream_end.saturating_sub(self.scan_pos) >= buf.len() as u64 {
            r.seek(SeekFrom::Start(self.scan_pos))?;
            match r.read_exact(&mut buf) {
                Ok(()) => {}
                // The file is shorter than its boxes say: there is no tile-part here.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => buf = [0; 12],
                Err(e) => return Err(e.into()),
            }
        }
        self.looked_at = Some(self.scan_pos);
        let isot = u16::from_be_bytes([buf[4], buf[5]]) as u32;
        if buf[..4] == [0xff, MARKER_SOT, 0, 10]
            && let Some(entry) = self.tiles.get(&isot)
            && entry.is_complete(false, true)
            && entry.parts.len() == buf[10] as usize
        {
            self.wrong_counts = true;
            self.counts_hold = false;
        }
        Ok(!self.counts_hold)
    }

    /// Whether [`TileIndex::resolve`] would still give `per_tile` for `tile_ids`: `false` when
    /// another read has since found more tile-parts, or that there can be more.
    pub(super) fn still_gives(&self, tile_ids: &[u32], per_tile: &[Vec<TilePart>]) -> bool {
        !self.disabled
            && (self.eof || self.counts_hold)
            && tile_ids.iter().zip(per_tile).all(|(id, parts)| self.tiles.get(id).is_some_and(|e| e.parts.len() == parts.len()))
    }

    /// Resolves the tile-part spans for every tile in `tile_ids`, scanning `SOT` markers on
    /// `open_stream` only as far as needed to complete those tiles.
    pub(super) fn resolve(
        &mut self,
        tile_ids: &[u32],
        layout: &CodestreamLayout,
        open_stream: impl FnOnce() -> Result<Box<dyn codec::ReadSeek>>,
    ) -> Result<Option<ResolvedTiles>> {
        if self.disabled || tile_ids.is_empty() {
            return Ok(None);
        }
        if tile_ids.iter().any(|&id| id >= layout.num_tiles) {
            return Ok(None);
        }
        // If TLM is active but omits a requested tile, fall back to SOT scanning.
        if self.from_tlm && tile_ids.iter().any(|id| self.tiles.get(id).is_none_or(|e| e.parts.is_empty())) {
            self.invalidate_tlm(layout.first_sot);
        }
        if !self.eof {
            let pending: HashSet<u32> =
                tile_ids.iter().copied().filter(|id| !self.tiles.get(id).is_some_and(|e| e.is_complete(false, self.counts_hold))).collect();
            if !pending.is_empty() {
                let mut stream = open_stream()?;
                self.scan_until(stream.as_mut(), pending, layout)?;
                if self.disabled {
                    return Ok(None);
                }
            }
        }
        let mut per_tile = Vec::with_capacity(tile_ids.len());
        let mut unverified = Vec::new();
        for (idx, tile_id) in tile_ids.iter().enumerate() {
            let Some(entry) = self.tiles.get(tile_id) else {
                return Ok(None);
            };
            if !entry.is_complete(self.eof, self.counts_hold) {
                return Ok(None);
            }
            if !entry.verified {
                unverified.push(idx);
            }
            per_tile.push(entry.parts.clone());
        }
        let next_sot = (!self.eof && self.counts_hold && self.looked_at != Some(self.scan_pos)).then_some(self.scan_pos);
        Ok(Some(ResolvedTiles { per_tile, unverified, next_sot }))
    }

    /// Ends the scan at a tile-part of `tile` that cannot be indexed. In a scan that goes only as far
    /// as the declared counts, or once a tile was found to have more parts than it declares, the
    /// index is of no use then. In one that goes on to `EOC` and has met no such tile, the tiles
    /// before the damage that have all they declare are kept, as a scan that ended at them would
    /// have given them, and any other is left to the decoder of the whole codestream.
    fn stop_at_damage(&mut self, tile: Option<u32>) {
        if self.counts_hold || self.wrong_counts {
            self.disabled = true;
            return;
        }
        self.tiles.retain(|id, e| Some(*id) != tile && e.is_complete(false, true));
        self.eof = true;
    }

    /// Scans `SOT` markers sequentially from `self.scan_pos` until every tile in `pending`
    /// is complete or `EOC` / `codestream_end` is reached: only at that end when the file's counts
    /// don't hold.
    fn scan_until(&mut self, r: &mut dyn codec::ReadSeek, mut pending: HashSet<u32>, layout: &CodestreamLayout) -> Result<()> {
        while !self.eof && (!self.counts_hold || !pending.is_empty()) {
            let avail = layout.codestream_end.saturating_sub(self.scan_pos);
            if avail < 2 {
                self.eof = true;
                break;
            }
            let want = avail.min(12) as usize;
            let mut buf = [0u8; 12];
            r.seek(SeekFrom::Start(self.scan_pos))?;
            r.read_exact(&mut buf[..want])?;
            if buf[0] != 0xff {
                self.stop_at_damage(None);
                return Ok(());
            }
            if buf[1] == MARKER_EOC {
                self.eof = true;
                break;
            }
            if buf[1] != MARKER_SOT || want < 12 {
                self.stop_at_damage(None);
                return Ok(());
            }
            let lsot = u16::from_be_bytes([buf[2], buf[3]]);
            let isot = u16::from_be_bytes([buf[4], buf[5]]) as u32;
            let psot = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as u64;
            let tpsot = buf[10];
            let tnsot = buf[11];
            if lsot != 10 || isot >= layout.num_tiles {
                self.stop_at_damage(None);
                return Ok(());
            }
            let entry = self.tiles.entry(isot).or_insert_with(|| TileEntry { parts: Vec::new(), expected_parts: None, verified: true });
            // TPsot goes to 254, so that TNsot can count the parts.
            if entry.parts.len() != tpsot as usize || tpsot == u8::MAX {
                self.stop_at_damage(Some(isot));
                return Ok(());
            }
            // TNsot is a claim, not a bound: a part past it still belongs to the tile.
            let declared = entry.expected_parts;
            if tnsot > 0 {
                entry.expected_parts = Some(declared.map_or(tnsot, |prev| prev.max(tnsot)));
                if declared.is_some_and(|prev| prev != tnsot) {
                    self.wrong_counts = true;
                }
            }
            if entry.expected_parts.is_some_and(|n| tpsot >= n) {
                self.wrong_counts = true;
            }
            let apart = entry.parts.last().is_some_and(|p| p.offset.saturating_add(p.len) != self.scan_pos);
            if psot == 0 {
                // ISO/IEC 15444-1 A.4.2: Psot == 0 marks the last tile-part of the codestream.
                let part_len = layout.codestream_end.saturating_sub(self.scan_pos);
                if part_len < 12 {
                    self.stop_at_damage(Some(isot));
                    return Ok(());
                }
                if self.wrong_counts || apart {
                    self.counts_hold = false;
                }
                entry.parts.push(TilePart { offset: self.scan_pos, len: part_len, ends_at_codestream_end: true });
                self.scan_pos = layout.codestream_end;
                self.eof = true;
                break;
            }
            if psot < 12 {
                self.stop_at_damage(Some(isot));
                return Ok(());
            }
            let Some(next_pos) = self.scan_pos.checked_add(psot) else {
                self.stop_at_damage(Some(isot));
                return Ok(());
            };
            if next_pos > layout.codestream_end {
                self.stop_at_damage(Some(isot));
                return Ok(());
            }
            if self.wrong_counts || apart {
                self.counts_hold = false;
            }
            entry.parts.push(TilePart { offset: self.scan_pos, len: psot, ends_at_codestream_end: false });
            if entry.is_complete(false, self.counts_hold) {
                pending.remove(&isot);
            }
            self.scan_pos = next_pos;
        }
        Ok(())
    }
}

/// Keeps only the top-level JP2 boxes before `jp2c` that `openjp2` parses (`jP  `, `ftyp`,
/// `jp2h`, and any top-level image header boxes), omitting metadata boxes such as `uuid` or
/// `xml ` from the in-memory prefix used by [`TileSubsetStream`].
pub(super) fn jp2_codec_prefix(boxes_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= boxes_bytes.len() {
        let len = u32::from_be_bytes([boxes_bytes[i], boxes_bytes[i + 1], boxes_bytes[i + 2], boxes_bytes[i + 3]]) as usize;
        let typ = [boxes_bytes[i + 4], boxes_bytes[i + 5], boxes_bytes[i + 6], boxes_bytes[i + 7]];
        let (header, total) = match len {
            0 => (8, boxes_bytes.len() - i),
            1 if i + 16 <= boxes_bytes.len() => {
                (16, u64::from_be_bytes(boxes_bytes[i + 8..i + 16].try_into().unwrap_or_default()) as usize)
            }
            _ => (8, len),
        };
        if total < header || i.checked_add(total).is_none_or(|end| end > boxes_bytes.len()) {
            break;
        }
        if matches!(&typ, b"jP  " | b"ftyp" | b"jp2h" | b"ihdr" | b"colr" | b"bpcc" | b"pclr" | b"cmap" | b"cdef") {
            out.extend_from_slice(&boxes_bytes[i..i + total]);
        }
        i += total;
    }
    out
}

/// Inspects the codestream main header (and first tile-part header up to `SOD`) in one pass.
///
/// Keeps the initial read inside the first 16 KiB block when both `SOC` bytes fit inside it,
/// so opening a remote JP2 whose header fits in the first block triggers no extra range request.
/// Returns `Err` only on I/O failures; malformed or non-codestream bytes yield a default result.
pub(super) fn inspect_codestream_header(r: &mut dyn codec::ReadSeek, start: u64, end: u64) -> Result<InspectedCodestream> {
    let available = end.saturating_sub(start);
    if available < 2 {
        return Ok(InspectedCodestream::default());
    }
    let most = available.min(MAX_MAIN_HEADER_BYTES as u64) as usize;
    let first_window = if start < FIRST_READ_WINDOW { (FIRST_READ_WINDOW - start) as usize } else { FIRST_READ_WINDOW as usize };
    // Always read at least the two SOC bytes so a `jp2c` payload starting at
    // `FIRST_READ_WINDOW - 1` is not mistaken for an invalid one-byte marker.
    let mut n = most.min(first_window.max(2));
    let mut cs: Vec<u8> = Vec::new();
    loop {
        let held = cs.len();
        cs.resize(n, 0);
        r.seek(SeekFrom::Start(start + held as u64))?;
        r.read_exact(&mut cs[held..])?;

        let mut transformation: Option<u8> = None;
        let mut comment: Option<String> = None;
        let mut has_ppm = false;
        let mut tlm_segments: Vec<Vec<u8>> = Vec::new();
        let mut stripped_main_header: Option<Vec<u8>> = None;
        let mut first_sot: Option<u64> = None;
        let mut need_at_least: Option<usize> = None;
        let mut ended = false;

        if cs.len() >= 2 && cs[0] == 0xff && cs[1] == MARKER_SOC {
            let mut main_buf = vec![0xff, MARKER_SOC];
            let mut in_main_header = true;
            let mut pos = 2usize;
            while pos + 2 <= cs.len() && cs[pos] == 0xff {
                let marker = cs[pos + 1];
                if marker == MARKER_SOD || marker == MARKER_EOC {
                    ended = true;
                    break;
                }
                if in_main_header && marker == MARKER_SOT {
                    first_sot = Some(start + pos as u64);
                    stripped_main_header = Some(std::mem::take(&mut main_buf));
                    in_main_header = false;
                }
                if matches!(marker, 0x30..=0x3f) {
                    if in_main_header {
                        main_buf.extend_from_slice(&cs[pos..pos + 2]);
                    }
                    pos += 2;
                    continue;
                }
                if pos + 4 > cs.len() {
                    need_at_least = Some(pos + 4);
                    break;
                }
                let seg = u16::from_be_bytes([cs[pos + 2], cs[pos + 3]]) as usize;
                if seg < 2 {
                    ended = true;
                    break;
                }
                let seg_end = pos + 2 + seg;
                if seg_end > cs.len() {
                    if !in_main_header && pos >= MAX_REVERSIBILITY_BYTES {
                        ended = true;
                    } else if n < most {
                        need_at_least = Some(seg_end);
                    } else {
                        if in_main_header {
                            stripped_main_header = None;
                        }
                        ended = true;
                    }
                    break;
                }
                let body = &cs[pos + 4..seg_end];
                match marker {
                    MARKER_COD => transformation = body.get(9).copied(),
                    MARKER_COM => comment = body.get(2..).map(|t| String::from_utf8_lossy(t).into_owned()),
                    MARKER_PPM if in_main_header => has_ppm = true,
                    MARKER_TLM if in_main_header => tlm_segments.push(body.to_vec()),
                    _ => {}
                }
                if in_main_header && marker != MARKER_TLM && marker != MARKER_PLM {
                    main_buf.extend_from_slice(&cs[pos..seg_end]);
                }
                pos = seg_end;
                if !in_main_header && pos >= MAX_REVERSIBILITY_BYTES {
                    ended = true;
                    break;
                }
            }
            if !ended && pos + 2 > cs.len() && need_at_least.is_none() {
                need_at_least = Some(pos + 2);
            }
            ended |= pos < cs.len() && cs[pos] != 0xff;
        } else {
            ended = true;
        }

        if ended || n == most {
            return Ok(InspectedCodestream {
                stripped_main_header,
                first_sot,
                has_ppm,
                tlm_segments,
                reversibility: reversibility_from_markers(transformation, comment.as_deref()),
            });
        }
        let grown = (n.max(FIRST_READ_WINDOW as usize)).saturating_mul(4);
        let target = need_at_least.map_or(grown, |need| need.max(grown));
        let target_end = start.saturating_add(target as u64).next_multiple_of(FIRST_READ_WINDOW);
        let aligned = target_end.saturating_sub(start).min(most as u64) as usize;
        n = aligned.max(n + 1).min(most);
    }
}

/// Maps the last `COD` wavelet transformation and optional `COM` comment before `SOD` to the
/// reversibility string reported by GDAL 3.13.3 (`GDALGetJPEG2000Reversibility` in
/// `gcore/gdaljp2metadata.cpp`): 9-7 is `"LOSSY"`, 5-3 is `"LOSSLESS (possibly)"` unless a
/// Kakadu or OpenJPEG writer comment confirms lossless or lossy settings.
fn reversibility_from_markers(transformation: Option<u8>, comment: Option<&str>) -> Option<&'static str> {
    match transformation {
        Some(0) => Some("LOSSY"),
        Some(1) => {
            Some(match comment {
                Some(c) if c.starts_with("Kdu-Layer-Info: log_2{Delta-D(squared-error)/Delta-L(bytes)}, L(bytes)") => {
                    if c.contains("-192.0,") { "LOSSLESS" } else { "LOSSY" }
                }
                Some(c) if c.starts_with("Kdu-Layer-Info: log_2{Delta-D(MSE)/[2^16*Delta-L(bytes)]}, L(bytes)") => {
                    if c.contains("-256.0,") { "LOSSLESS" } else { "LOSSY" }
                }
                Some(c) if c.starts_with("Created by OpenJPEG") && c.contains("LOSSLESS settings used") => "LOSSLESS",
                Some(c) if c.starts_with("Created by OpenJPEG") && c.contains("LOSSY settings used") => "LOSSY",
                _ => "LOSSLESS (possibly)",
            })
        }
        _ => None,
    }
}

/// Parses one or more `TLM` marker bodies (bytes following `Ltlm`: `[Ztlm, Stlm, entries...]`)
/// per ISO/IEC 15444-1 section A.7.1, returning `None` if malformed or out of bounds.
pub(super) fn parse_tlm_segments(
    segments: &[Vec<u8>],
    first_sot: u64,
    codestream_end: u64,
    num_tiles: u32,
) -> Option<HashMap<u32, TileEntry>> {
    if segments.is_empty() || num_tiles == 0 {
        return None;
    }
    let mut ordered: Vec<(u8, &[u8])> = Vec::with_capacity(segments.len());
    for seg in segments {
        if seg.len() < 2 {
            return None;
        }
        ordered.push((seg[0], seg.as_slice()));
    }
    ordered.sort_by_key(|(z, _)| *z);
    if ordered.windows(2).any(|w| w[0].0 == w[1].0) {
        return None;
    }

    let mut tiles: HashMap<u32, TileEntry> = HashMap::new();
    let mut cursor = first_sot;
    let mut implicit_tile: u32 = 0;
    let mut total_parts: usize = 0;
    let mut saw_zero_padding = false;

    for (_, seg) in ordered {
        let stlm = seg[1];
        let st = (stlm >> 4) & 0x03;
        let sp = (stlm >> 6) & 0x01;
        // ISO/IEC 15444-1 Table A.33: ST == 3 and bits 7, 3..=0 are reserved.
        if st == 3 || (stlm & 0x8f) != 0 {
            return None;
        }
        let st_bytes = st as usize;
        let sp_bytes = if sp == 0 { 2usize } else { 4usize };
        let entry_size = st_bytes + sp_bytes;
        let body = &seg[2..];
        if body.len() % entry_size != 0 {
            return None;
        }
        for chunk in body.chunks_exact(entry_size) {
            let ptlm = if sp == 0 {
                u16::from_be_bytes([chunk[st_bytes], chunk[st_bytes + 1]]) as u64
            } else {
                u32::from_be_bytes([chunk[st_bytes], chunk[st_bytes + 1], chunk[st_bytes + 2], chunk[st_bytes + 3]]) as u64
            };
            if ptlm == 0 {
                saw_zero_padding = true;
                continue;
            }
            if saw_zero_padding || ptlm < 12 {
                return None;
            }
            let tile_idx = match st {
                0 => {
                    let idx = implicit_tile;
                    implicit_tile = implicit_tile.checked_add(1)?;
                    idx
                }
                1 => chunk[0] as u32,
                2 => u16::from_be_bytes([chunk[0], chunk[1]]) as u32,
                _ => unreachable!(),
            };
            if tile_idx >= num_tiles {
                return None;
            }
            let next = cursor.checked_add(ptlm)?;
            if next > codestream_end {
                return None;
            }
            let entry = tiles.entry(tile_idx).or_default();
            if entry.parts.len() >= u8::MAX as usize {
                return None;
            }
            entry.parts.push(TilePart { offset: cursor, len: ptlm, ends_at_codestream_end: false });
            cursor = next;
            total_parts += 1;
        }
    }

    if total_parts == 0 {
        return None;
    }
    if cursor.saturating_add(2) < codestream_end {
        return None;
    }
    for entry in tiles.values_mut() {
        entry.expected_parts = Some(entry.parts.len() as u8);
        entry.verified = false;
    }
    Some(tiles)
}

/// Checks that each `TLM`-derived [`TilePart`] of `tile_idx` starts with a matching `SOT`
/// marker header (`Isot`, `Psot`, `TPsot`). Returns `Ok(false)` on any mismatch so the caller can
/// invalidate a corrupt `TLM` and fall back to `SOT` scanning. A `TNsot` below the parts the `TLM`
/// lists is a wrong count, as each part's own header confirms it is the tile's; one above says
/// that the `TLM` misses some.
pub(super) fn verify_tlm_tile(r: &mut dyn codec::ReadSeek, tile_idx: u32, parts: &mut [TilePart], codestream_end: u64) -> Result<bool> {
    let total_parts = parts.len();
    for (part_i, part) in parts.iter_mut().enumerate() {
        if part.len < 12 || part.offset.checked_add(part.len).is_none_or(|e| e > codestream_end) {
            return Ok(false);
        }
        r.seek(SeekFrom::Start(part.offset))?;
        let mut buf = [0u8; 12];
        r.read_exact(&mut buf)?;
        if buf[0] != 0xff || buf[1] != MARKER_SOT {
            return Ok(false);
        }
        let lsot = u16::from_be_bytes([buf[2], buf[3]]);
        let isot = u16::from_be_bytes([buf[4], buf[5]]) as u32;
        let psot = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]) as u64;
        let tpsot = buf[10] as usize;
        let tnsot = buf[11] as usize;
        if lsot != 10 || isot != tile_idx || tpsot != part_i {
            return Ok(false);
        }
        if tnsot > total_parts {
            return Ok(false);
        }
        if psot == 0 {
            let end = part.offset + part.len;
            if end == codestream_end {
                part.ends_at_codestream_end = true;
            } else if end + 2 == codestream_end {
                part.ends_at_codestream_end = false;
            } else {
                return Ok(false);
            }
        } else if psot != part.len {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A seekable virtual JPEG 2000 stream containing only the header prefix, the tile-parts of
/// one selected tile (read directly from the underlying stream without copying), and `EOC`.
pub(super) struct TileSubsetStream<'a> {
    r: &'a mut dyn codec::ReadSeek,
    prefix: Vec<u8>,
    segments: Vec<(u64, u64)>,
    /// The `TNsot` each segment's first header is read with ([`with_part_count`]).
    part_count: u8,
    suffix: &'static [u8],
    total_len: u64,
    pos: u64,
    inner_pos: Option<u64>,
    had_io_error: bool,
}

/// Puts `count` in the `TNsot` of a tile-part's header, given bytes of the tile-part from `rel` on:
/// `openjp2` ends a tile at the count its headers declare.
pub(super) fn with_part_count(bytes: &mut [u8], rel: u64, count: u8) {
    const TNSOT: u64 = 11;
    if let Some(tnsot) = TNSOT.checked_sub(rel).and_then(|at| bytes.get_mut(at as usize)) {
        *tnsot = count;
    }
}

impl<'a> TileSubsetStream<'a> {
    /// The stream of the tile whose tile-parts `parts` hold, `part_count` in number.
    pub(super) fn new(
        r: &'a mut dyn codec::ReadSeek,
        j2k: bool,
        layout: &CodestreamLayout,
        parts: &[TilePart],
        part_count: u8,
    ) -> Option<Self> {
        if parts.is_empty() {
            return None;
        }
        let append_eoc = !parts.last().is_some_and(|p| p.ends_at_codestream_end);
        let suffix: &'static [u8] = if append_eoc { &[0xff, MARKER_EOC] } else { &[] };
        let mut parts_len = 0u64;
        let mut segments = Vec::with_capacity(parts.len());
        for p in parts {
            parts_len = parts_len.checked_add(p.len)?;
            segments.push((p.offset, p.len));
        }
        let prefix = if j2k {
            layout.main_header.clone()
        } else {
            let jp2c_payload = (layout.main_header.len() as u64).checked_add(parts_len)?.checked_add(suffix.len() as u64)?;
            let jp2c_total = jp2c_payload.checked_add(8)?;
            let jp2c_total_u32 = u32::try_from(jp2c_total).ok()?;
            let mut buf = Vec::with_capacity(layout.jp2_prefix.len() + 8 + layout.main_header.len());
            buf.extend_from_slice(&layout.jp2_prefix);
            buf.extend_from_slice(&jp2c_total_u32.to_be_bytes());
            buf.extend_from_slice(b"jp2c");
            buf.extend_from_slice(&layout.main_header);
            buf
        };
        let total_len = (prefix.len() as u64).checked_add(parts_len)?.checked_add(suffix.len() as u64)?;
        Some(Self { r, prefix, segments, part_count, suffix, total_len, pos: 0, inner_pos: None, had_io_error: false })
    }

    pub(super) fn total_len(&self) -> u64 {
        self.total_len
    }

    /// Whether the underlying stream returned a non-interrupted I/O error during reads.
    pub(super) fn had_io_error(&self) -> bool {
        self.had_io_error
    }
}

impl Read for TileSubsetStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }
        let prefix_len = self.prefix.len() as u64;
        if self.pos < prefix_len {
            let start = self.pos as usize;
            let n = buf.len().min(self.prefix.len() - start);
            buf[..n].copy_from_slice(&self.prefix[start..start + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        let mut cursor = prefix_len;
        for &(file_off, seg_len) in &self.segments {
            let seg_end = cursor + seg_len;
            if self.pos < seg_end {
                let rel = self.pos - cursor;
                let file_pos = file_off + rel;
                let avail = (seg_end - self.pos).min(buf.len() as u64) as usize;
                if self.inner_pos != Some(file_pos) {
                    self.inner_pos = None;
                    if let Err(e) = self.r.seek(SeekFrom::Start(file_pos)) {
                        if e.kind() != io::ErrorKind::Interrupted {
                            self.had_io_error = true;
                        }
                        return Err(e);
                    }
                }
                let n = match self.r.read(&mut buf[..avail]) {
                    Ok(n) => n,
                    Err(e) => {
                        self.inner_pos = None;
                        if e.kind() != io::ErrorKind::Interrupted {
                            self.had_io_error = true;
                        }
                        return Err(e);
                    }
                };
                with_part_count(&mut buf[..n], rel, self.part_count);
                self.inner_pos = Some(file_pos + n as u64);
                self.pos += n as u64;
                return Ok(n);
            }
            cursor = seg_end;
        }
        if self.pos < self.total_len {
            let start = (self.pos - cursor) as usize;
            let n = buf.len().min(self.suffix.len() - start);
            buf[..n].copy_from_slice(&self.suffix[start..start + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        Ok(0)
    }
}

impl Seek for TileSubsetStream<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = crate::sparse::seek_position(self.pos, self.total_len, pos)?;
        Ok(self.pos)
    }
}
