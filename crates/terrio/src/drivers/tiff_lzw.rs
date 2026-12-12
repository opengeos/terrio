// SPDX-FileCopyrightText: Copyright (c) 2026 Terrio contributors
// SPDX-License-Identifier: MIT

//! Whole-chunk TIFF LZW: MSB, eight-bit alphabet, early change, twelve-bit codes.
//! Width and clear policy match weezl 0.2.1's TIFF encoder (including its final
//! EOI width adjustment). This is an independent implementation, not a port.

const TABLE_BITS: u32 = 14;
const TABLE_LEN: usize = 1 << TABLE_BITS;
const TABLE_MASK: usize = TABLE_LEN - 1;
const TABLE_SHIFT: u32 = 32 - TABLE_BITS;

const JUMP_BITS: u32 = 10;
const JUMP_LEN: usize = 1 << JUMP_BITS;
const JUMP_SHIFT: u32 = 64 - JUMP_BITS;
const JUMP_MIN_LEN: usize = 8;

/// An entry of the jump table, which is direct-mapped by a string's first eight bytes (its head):
/// the longest code of at least eight bytes with that head since a code of another head last took
/// the slot. A jump is correct with any code of the head; the longest only skips the most.
#[derive(Clone, Copy, Default)]
struct JumpEntry {
    head: u64,
    code: u16,
    len: u16,
    epoch: u32,
}

pub(super) struct Encoder {
    // Epoch-tagged direct lookup for two-byte transitions (`prefix < 256`):
    // `(epoch << 12) | code`. Avoids hashing single-byte prefixes and clears in O(1).
    pairs: Vec<u32>,
    epoch: u32,
    // Packed `(20-bit prefix/symbol key << 12) | 12-bit code` for `prefix >= 256`.
    // `key` is at least `258 << 8` (prefixes of the hash path are codes), so zero uniquely marks
    // an empty slot.
    table: Vec<u32>,
    successors: Vec<u8>,
    // The witness of each code, for jumps: where its string occurs in the chunk (`starts`) and its
    // prefix code (`parents`). Offsets use `usize` so chunks above 4 GiB remain valid.
    starts: Vec<usize>,
    parents: Vec<u16>,
    jump: Vec<JumpEntry>,
}

impl Encoder {
    const RETAINED_SCRATCH_BYTES: usize = 65536 * size_of::<u32>()
        + TABLE_LEN * size_of::<u32>()
        + 4096 * (size_of::<u8>() + size_of::<usize>() + size_of::<u16>())
        + JUMP_LEN * size_of::<JumpEntry>();
    // Pinned weezl 0.2.1: capacity <= 4096 Simple nodes (50 bytes), 256 Full
    // nodes (512 bytes), and 8192 two-byte keys. Include their largest old
    // allocation during growth (102400 bytes), boxed state and rounding.
    // These allocations coexist with our retained dictionary and witnesses.
    pub(super) const FALLBACK_SCRATCH_BYTES: usize = 512 << 10;
    pub(super) const SCRATCH_BYTES: usize = Self::RETAINED_SCRATCH_BYTES + Self::FALLBACK_SCRATCH_BYTES;

    #[cfg(test)]
    pub(super) fn allocated_scratch_bytes(&self) -> usize {
        self.pairs.capacity() * size_of::<u32>()
            + self.table.capacity() * size_of::<u32>()
            + self.successors.capacity() * size_of::<u8>()
            + self.starts.capacity() * size_of::<usize>()
            + self.parents.capacity() * size_of::<u16>()
            + self.jump.capacity() * size_of::<JumpEntry>()
    }

    pub(super) fn new() -> Self {
        Self {
            pairs: vec![0; 65536],
            epoch: 0,
            table: vec![0; TABLE_LEN],
            successors: vec![0; 4096],
            starts: Vec::new(),
            parents: Vec::new(),
            jump: Vec::new(),
        }
    }

    /// Starts an independent strip/tile. No dictionary state crosses chunks.
    pub(super) fn encode(&mut self, data: &[u8]) -> crate::Result<Vec<u8>> {
        self.encode_with_budget(data, data.len().saturating_mul(8).saturating_add(256))
    }

    fn encode_with_budget(&mut self, data: &[u8], budget: usize) -> crate::Result<Vec<u8>> {
        match self.encode_chunk(data, budget) {
            Some(bytes) => Ok(bytes),
            // Returning None drops the partial output before weezl allocates.
            // Restart the whole chunk so all dictionary and width quirks match.
            None => weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
                .encode(data)
                .map_err(|error| crate::Error::InvalidData(format!("LZW: {error}"))),
        }
    }

    #[inline(never)]
    fn encode_chunk(&mut self, data: &[u8], mut budget: usize) -> Option<Vec<u8>> {
        self.starts.resize(4096, 0);
        self.parents.resize(4096, 0);
        self.jump.resize(JUMP_LEN, JumpEntry::default());

        let mut epoch = advance_epoch(self.epoch, &mut self.pairs, &mut self.jump);
        self.epoch = epoch;
        let mut epoch_tag = epoch << 12;

        let pairs: &mut [u32; 65536] = self.pairs.as_mut_slice().try_into().expect("pairs length");
        let table: &mut [u32; TABLE_LEN] = self.table.as_mut_slice().try_into().expect("table length");
        let successors: &mut [u8; 4096] = self.successors.as_mut_slice().try_into().expect("successors length");
        let starts: &mut [usize; 4096] = self.starts.as_mut_slice().try_into().expect("starts length");
        let parents: &mut [u16; 4096] = self.parents.as_mut_slice().try_into().expect("parents length");
        let jump: &mut [JumpEntry; JUMP_LEN] = self.jump.as_mut_slice().try_into().expect("jump length");

        table.fill(0);
        successors.fill(0);

        let mut out = Bits::new();
        let mut width = 9u8;
        let mut next_bump = 512u16;
        let mut next = 258u16;
        let mut has_jump = false;
        out.put(256, width);

        let len = data.len();
        if len > 0 {
            let mut prefix = u16::from(data[0]);
            let mut start = 0usize;
            let mut cursor = 1usize;

            'outer: while cursor < len {
                if prefix < 256 {
                    let b = data[cursor];
                    let idx = (usize::from(prefix) << 8) | usize::from(b);
                    let p = pairs[idx];
                    if (p & !4095) != epoch_tag {
                        // Compatibility: weezl 0.2.1 consumes a code but omits the
                        // seventeenth successor when promoting a sparse tree node.
                        let count = &mut successors[usize::from(prefix)];
                        let omitted = *count == 16;
                        *count = count.saturating_add(1);
                        if next < 4096 && !omitted {
                            pairs[idx] = epoch_tag | u32::from(next);
                            let code = usize::from(next);
                            starts[code] = start;
                            parents[code] = prefix;
                        }
                        next += 1;
                        out.put(prefix, width);
                        if next == next_bump && width < 12 {
                            width += 1;
                            next_bump <<= 1;
                        } else if next > 4096 {
                            out.put(256, width);
                            table.fill(0);
                            successors.fill(0);
                            epoch = advance_epoch(epoch, pairs, jump);
                            self.epoch = epoch;
                            epoch_tag = epoch << 12;
                            has_jump = false;
                            next = 258;
                            width = 9;
                            next_bump = 512;
                        }
                        prefix = u16::from(b);
                        start = cursor;
                        cursor += 1;
                        if has_jump && len - start >= JUMP_MIN_LEN {
                            try_jump(data, start, epoch, jump, starts, parents, &mut prefix, &mut cursor);
                        }
                        continue 'outer;
                    }
                    prefix = (p & 4095) as u16;
                    cursor += 1;
                }

                // `prefix >= 258`, so `key = (prefix << 8) | symbol` is never zero.
                while cursor < len {
                    let symbol = data[cursor];
                    let key = (u32::from(prefix) << 8) | u32::from(symbol);
                    let mut slot = (key.wrapping_mul(0x9e3779b1) >> TABLE_SHIFT) as usize;
                    loop {
                        let entry = table[slot];
                        if entry >> 12 == key {
                            prefix = (entry & 4095) as u16;
                            cursor += 1;
                            break;
                        }
                        if entry == 0 {
                            // Weezl inserts entry 4096, then immediately clears; it
                            // can never be referenced and need not be stored.
                            let count = &mut successors[usize::from(prefix)];
                            let omitted = *count == 16;
                            *count = count.saturating_add(1);
                            if next < 4096 && !omitted {
                                table[slot] = (key << 12) | u32::from(next);
                                let code = usize::from(next);
                                let length = (cursor - start + 1) as u16;
                                starts[code] = start;
                                parents[code] = prefix;
                                if usize::from(length) >= JUMP_MIN_LEN {
                                    let head = u64::from_le_bytes(data[start..start + JUMP_MIN_LEN].try_into().unwrap());
                                    let h = (head.wrapping_mul(0x9e3779b97f4a7c15) >> JUMP_SHIFT) as usize;
                                    let prev = jump[h];
                                    if prev.epoch != epoch || length >= prev.len || prev.head != head {
                                        jump[h] = JumpEntry { head, code: next, len: length, epoch };
                                        has_jump = true;
                                    }
                                }
                            }
                            next += 1;
                            out.put(prefix, width);
                            if next == next_bump && width < 12 {
                                width += 1;
                                next_bump <<= 1;
                            } else if next > 4096 {
                                out.put(256, width);
                                table.fill(0);
                                successors.fill(0);
                                epoch = advance_epoch(epoch, pairs, jump);
                                self.epoch = epoch;
                                epoch_tag = epoch << 12;
                                has_jump = false;
                                next = 258;
                                width = 9;
                                next_bump = 512;
                            }
                            prefix = u16::from(symbol);
                            start = cursor;
                            cursor += 1;
                            if has_jump && len - start >= JUMP_MIN_LEN {
                                try_jump(data, start, epoch, jump, starts, parents, &mut prefix, &mut cursor);
                            }
                            continue 'outer;
                        }
                        budget = budget.checked_sub(1)?;
                        slot = (slot + 1) & TABLE_MASK;
                    }
                }
            }
            out.put(prefix, width);
            // The decoder adds one final entry before it reads EOI.
            if next >= next_bump - 1 && width < 12 {
                width += 1;
            }
        }
        out.put(257, width);
        let bytes = out.finish();
        #[cfg(test)]
        assert_eq!(
            bytes,
            weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(data).unwrap(),
            "writer LZW oracle"
        );
        Some(bytes)
    }
}

#[inline(always)]
fn advance_epoch(epoch: u32, pairs: &mut [u32], jump: &mut [JumpEntry]) -> u32 {
    let next = epoch.wrapping_add(1) & 0xFFFFF;
    if next == 0 {
        pairs.fill(0);
        jump.fill(JumpEntry::default());
        1
    } else {
        next
    }
}

/// Attempts to jump directly to a stored dictionary code (or one of its stored ancestors)
/// matching `data[start..]` using its eight-byte head.
///
/// Every stored code has all of its prefixes stored in the dictionary as well (omitted
/// seventeenth successors are never stored, so they have no descendants), so jumping to a
/// matching code or ancestor reaches the exact same `(prefix, cursor)` state as byte-by-byte
/// lookup.
// The tables are arguments: a struct of them made whole LZW writes 1-2% slower.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn try_jump(
    data: &[u8],
    start: usize,
    epoch: u32,
    jump: &[JumpEntry; JUMP_LEN],
    starts: &[usize; 4096],
    parents: &[u16; 4096],
    prefix: &mut u16,
    cursor: &mut usize,
) {
    let cur = u64::from_le_bytes(data[start..start + JUMP_MIN_LEN].try_into().unwrap());
    let h = (cur.wrapping_mul(0x9e3779b97f4a7c15) >> JUMP_SHIFT) as usize;
    let e = jump[h];
    if e.epoch != epoch || e.head != cur {
        return;
    }
    let clen = usize::from(e.len);
    if clen == JUMP_MIN_LEN {
        *prefix = e.code;
        *cursor = start + JUMP_MIN_LEN;
        return;
    }
    let limit = clen.min(data.len() - start);
    let witness = starts[usize::from(e.code)];
    // The witness is an earlier occurrence of the code's string (it may overlap this one, in a
    // run): `witness < start` and `limit <= data.len() - start`, so both slices are in `data`.
    let rest = &data[start + JUMP_MIN_LEN..start + limit];
    let earlier = &data[witness + JUMP_MIN_LEN..witness + limit];
    let matched = JUMP_MIN_LEN + common_prefix(rest, earlier);
    if matched == clen {
        *prefix = e.code;
        *cursor = start + clen;
    } else if clen - matched <= matched {
        // Bound parent walking by bytes consumed; otherwise the normal loop follows the same path.
        let mut ancestor = e.code;
        for _ in matched..clen {
            ancestor = parents[usize::from(ancestor)];
        }
        *prefix = ancestor;
        *cursor = start + matched;
    }
}

// Safe unaligned word comparisons, independent of the host byte order.
#[inline(always)]
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let limit = a.len().min(b.len());
    let mut matched = 0;
    while limit - matched >= 8 {
        let left = u64::from_le_bytes(a[matched..matched + 8].try_into().unwrap());
        let right = u64::from_le_bytes(b[matched..matched + 8].try_into().unwrap());
        let difference = left ^ right;
        if difference != 0 {
            return matched + (difference.trailing_zeros() / 8) as usize;
        }
        matched += 8;
    }
    while matched < limit && a[matched] == b[matched] {
        matched += 1;
    }
    matched
}

struct Bits {
    bytes: Vec<u8>,
    buf: [u8; 4096],
    pos: usize,
    pending: u64,
    count: u32,
}

impl Bits {
    #[inline]
    fn new() -> Self {
        Self { bytes: Vec::new(), buf: [0; 4096], pos: 0, pending: 0, count: 0 }
    }

    #[inline(always)]
    fn put(&mut self, code: u16, width: u8) {
        // `pending` is not masked: the shift drops bits already written off its top, and `as u32`
        // below keeps only the 32 bits being written (`count` stays under 44).
        self.pending = (self.pending << width) | u64::from(code);
        self.count += u32::from(width);
        if self.count >= 32 {
            self.count -= 32;
            let word = (self.pending >> self.count) as u32;
            self.buf[self.pos..self.pos + 4].copy_from_slice(&word.to_be_bytes());
            self.pos += 4;
            if self.pos == 4096 {
                self.bytes.extend_from_slice(&self.buf);
                self.pos = 0;
            }
        }
    }

    #[inline]
    fn finish(mut self) -> Vec<u8> {
        while self.count >= 8 {
            self.count -= 8;
            self.buf[self.pos] = (self.pending >> self.count) as u8;
            self.pos += 1;
        }
        if self.count != 0 {
            self.buf[self.pos] = (self.pending << (8 - self.count)) as u8;
            self.pos += 1;
        }
        if self.bytes.is_empty() {
            return self.buf[..self.pos].to_vec();
        }
        self.bytes.extend_from_slice(&self.buf[..self.pos]);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_heavy_chunk_matches_weezl_and_falls_back_when_budget_exhausted() {
        let input = include_bytes!("../../tests/fixtures/lzw/hash-collision-input.bin");
        let mut encoder = Encoder::new();
        let expected = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(input).unwrap();
        assert_eq!(encoder.encode(input).unwrap(), expected);
        // It exhausts the normal budget.
        assert!(encoder.encode_chunk(input, input.len() * 8 + 256).is_none());
        // Zero collision budget forces fallback to weezl on the same input.
        assert!(encoder.encode_chunk(input, 0).is_none());
        assert_eq!(encoder.encode_with_budget(input, 0).unwrap(), expected);
        assert!(Encoder::SCRATCH_BYTES >= encoder.allocated_scratch_bytes() + Encoder::FALLBACK_SCRATCH_BYTES);
    }

    #[test]
    fn collision_budget_restarts_and_preserves_reuse() {
        let mut state = 37u32;
        let random: Vec<_> = (0..65536)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let mut with_runs = random.clone();
        with_runs[4352..4384].fill(0);
        with_runs[8448..8480].fill(0);
        let mut encoder = Encoder::new();
        assert!(encoder.encode_chunk(&random, 0).is_none());
        assert!(encoder.encode_chunk(&with_runs, 0).is_none());
        for input in [&random, &with_runs] {
            let expected = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(input).unwrap();
            let fallback = encoder.encode_with_budget(input, 0).unwrap();
            assert_eq!(fallback, expected);
            assert_eq!(weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).decode(&fallback).unwrap(), *input);
            assert_eq!(encoder.encode(input).unwrap(), expected);
        }
        assert!(Encoder::SCRATCH_BYTES >= encoder.allocated_scratch_bytes() + Encoder::FALLBACK_SCRATCH_BYTES);
    }

    /// When the dictionary number wraps, the tables are cleared: entries of an earlier dictionary
    /// numbered 1, as the next one is, would otherwise be found.
    #[test]
    fn epoch_wraparound_clears_tables_and_matches_weezl() {
        let mut state = 37u32;
        let data: Vec<u8> = (0..3000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let mut encoder = Encoder::new();
        encoder.encode(&data).unwrap();
        assert_eq!(encoder.epoch, 1);
        encoder.epoch = 0xFFFFF;
        let expected = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(&data[1..]).unwrap();
        assert_eq!(encoder.encode(&data[1..]).unwrap(), expected);
        assert_eq!(encoder.epoch, 1);

        // The jump table too: a run makes strings of eight bytes and more, whose entries carry
        // dictionary 1. An empty chunk across the wrap, which writes no entry, must clear them.
        let mut encoder = Encoder::new();
        encoder.encode(&[7; 200]).unwrap();
        assert_eq!(encoder.epoch, 1);
        assert!(encoder.jump.iter().any(|e| e.epoch == 1));
        encoder.epoch = 0xFFFFF;
        encoder.encode(&[]).unwrap();
        assert_eq!(encoder.epoch, 1);
        assert!(encoder.jump.iter().all(|e| e.epoch != 1));
    }

    #[test]
    fn mixed_runs_copies_and_adversarial_prefixes_match_oracle() {
        let mut encoder = Encoder::new();
        for seed in 1..=512u32 {
            let mut state = seed;
            let mut random = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            };
            let mut data = Vec::new();
            for _ in 0..32 {
                let size = 1 + random() as usize % 4096;
                match random() % 4 {
                    0 => {
                        let period = 1 + random() as usize % 9;
                        let pattern: Vec<_> = (0..period).map(|_| random() as u8).collect();
                        data.extend((0..size).map(|i| pattern[i % period]));
                    }
                    1 => data.extend((0..size).map(|_| random() as u8)),
                    2 => {
                        let phase = random() as usize % 4;
                        let nodata = (-9999.0f32).to_le_bytes();
                        data.extend((0..size).map(|i| nodata[(i + phase) % 4]));
                    }
                    _ if !data.is_empty() => {
                        let from = random() as usize % data.len();
                        data.extend_from_within(from..(from + size).min(data.len()));
                    }
                    _ => {}
                }
            }
            let encoded = encoder.encode(&data).unwrap(); // Every completed call asserts the weezl oracle.
            assert_eq!(
                weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).decode(&encoded).unwrap(),
                data,
                "seed {seed}"
            );
        }
        for period in 1..=9 {
            for phase in 0..4 {
                let mut data: Vec<_> = (0..phase).map(|i| i as u8).collect();
                data.extend((0..65537).map(|i| (i % period) as u8));
                // Long shared prefixes with different tails force failed candidates
                // and ancestor recovery, including truncation at the end of input.
                for tail in 0..32u8 {
                    data.extend_from_within(phase..phase + 4096);
                    data.push(tail);
                }
                encoder.encode(&data).unwrap();
            }
        }
    }

    #[test]
    fn sparse_strips_do_not_retain_raw_sized_output_buffers() {
        let raw = vec![0; 217724];
        let out = Encoder::new().encode(&raw).unwrap();
        assert!(out.capacity() < raw.len() / 8);
    }

    #[test]
    fn randomized_streams_and_sparse_node_promotion_match() {
        let mut enc = Encoder::new();
        for seed in 1..=64u32 {
            let mut rng = seed;
            let mut data = Vec::new();
            // Repeated prefix zero with many successors explicitly exercises
            // weezl's omitted seventeenth edge, then later encounters it again.
            for _ in 0..3 {
                for b in 1..=255u8 {
                    data.extend([0, b]);
                }
            }
            for _ in 0..(seed as usize * 1733) {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                data.push(rng as u8);
            }
            let actual = enc.encode(&data).unwrap();
            let expected = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(&data).unwrap();
            assert!(actual == expected, "seed {seed}");
            assert_eq!(weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).decode(&actual).unwrap(), data);
        }
    }

    #[test]
    fn matches_weezl_and_decodes_across_widths_resets_and_chunk_boundaries() {
        let mut encoder = Encoder::new();
        let mut rng = 0x12345678u32;
        let random: Vec<u8> = (0..1_000_000)
            .map(|_| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                rng as u8
            })
            .collect();
        let patterns = [random, vec![0; 1_000_000], vec![255; 1_000_000], (0..1_000_000).map(|i| (i % 251) as u8).collect()];
        for data in &patterns {
            // All short lengths catch EOI at width changes; larger boundaries
            // cover typical strip sizes and repeated dictionary saturation.
            for n in (0..4096).chain([8191, 8192, 8193, 65535, 65536, 65537, 217723, 217724, 217725, 1_000_000]) {
                let input = &data[..n];
                let expected = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(input).unwrap();
                let actual = encoder.encode(input).unwrap();
                assert!(actual == expected, "length {n}, first difference {:?}", actual.iter().zip(&expected).position(|(a, b)| a != b));
                assert_eq!(weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).decode(&actual).unwrap(), input);
            }
        }
    }
}
