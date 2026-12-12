// SPDX-FileCopyrightText: Copyright (C) 1995-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2015-2016, 2018-2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1998, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 2012, 2015, 2022, 2024, 2026, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 1991-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 2009-2011, 2016, 2018-2019, 2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (C) 2018, Matthias Räncker.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdphuff.c
//     src/jdmarker.c (read_restart_marker, next_marker, jpeg_resync_to_restart)
//     src/jdhuff.c (jpeg_fill_bit_buffer, process_restart: the insufficient-data flag;
//       HUFF_DECODE: the lookahead table)

//! Huffman entropy decoding: the tables, the bit readers over a slice and over a
//! [`super::source::SourceHandle`], restart marker resynchronization (`jdmarker.c`), and the
//! sequential and progressive (`jdphuff.c`) block decoders.

use super::*;

/// A Huffman table, decoded with code length limits as in the JPEG specification (F.2.2.3).
#[derive(Debug, Clone)]
pub(super) struct Huffman {
    /// The largest code of each length (index 1..=16), -1 when none.
    pub(super) maxcode: [i32; 18],
    /// The index in `values` of each length's first code, minus that code.
    pub(super) valptr: [i32; 17],
    pub(super) values: Vec<u8>,
    /// Lookup of codes up to 8 bits: (length, value), length 0 when longer.
    pub(super) fast: Vec<(u8, u8)>,
    /// Lookup by the next [`COMBINED_BITS`] bits that decodes a whole symbol with its extra bits
    /// when both fit (see [`Huffman::new`]); 0 when they do not.
    pub(super) combined: Vec<u32>,
}

/// The bits [`Huffman::combined`] is indexed by.
pub(super) const COMBINED_BITS: u32 = 10;

impl Huffman {
    /// Builds the table; `ac` says whether its symbols are AC run/size bytes (`RRRRSSSS`) or DC
    /// sizes.
    ///
    /// An entry of [`Self::combined`] is `total_bits | (run + 1) << 8 | coefficient << 16`, with
    /// the coefficient a sign-extended `i16`: `total_bits` is the code's length plus the `SSSS`
    /// extra bits that follow it. The run field is 16 for a ZRL symbol (`0xF0`) and 0 for any
    /// other symbol without extra bits (end of block, as a sequential scan reads them: the
    /// progressive decoders do not use this table). DC entries carry 1 there for a size above 0
    /// and 0 for size 0; the DC decoder reads only the coefficient.
    pub(super) fn new(counts: &[u8; 16], values: Vec<u8>, ac: bool) -> Result<Self> {
        let mut maxcode = [-1i32; 18];
        let mut valptr = [0i32; 17];
        let mut fast = vec![(0u8, 0u8); 256];
        let mut combined = vec![0u32; 1 << COMBINED_BITS];
        let (mut code, mut k) = (0i32, 0usize);
        for len in 1..=16 {
            let n = counts[len - 1] as usize;
            valptr[len] = k as i32 - code;
            for _ in 0..n {
                // Each code must fit in `len` bits; more codes than that is a corrupt table.
                if code >= 1 << len {
                    return Err("invalid Huffman table".into());
                }
                if len <= 8 {
                    let shift = 8 - len;
                    let start = (code as usize) << shift;
                    for e in &mut fast[start..start + (1 << shift)] {
                        *e = (len as u8, *values.get(k).ok_or("Huffman table too short")?);
                    }
                }
                if len as u32 <= COMBINED_BITS {
                    let symbol = *values.get(k).ok_or("Huffman table too short")?;
                    fill_combined(&mut combined, ac, code as usize, len as u32, symbol);
                }
                code += 1;
                k += 1;
            }
            if n > 0 {
                maxcode[len] = code - 1;
            }
            if code > 1 << len {
                return Err("invalid Huffman table".into());
            }
            code <<= 1;
        }
        maxcode[17] = i32::MAX;
        if k > values.len() {
            return Err("Huffman table too short".into());
        }
        Ok(Self { maxcode, valptr, values, fast, combined })
    }
}

/// Fills the [`Huffman::combined`] entries of the code `code` (`len` bits long) for `symbol`.
fn fill_combined(combined: &mut [u32], ac: bool, code: usize, len: u32, symbol: u8) {
    let free = COMBINED_BITS - len;
    let base = code << free;
    let (run, size) = if ac { ((symbol >> 4) as u32, (symbol & 15) as u32) } else { (0, symbol as u32) };
    if size == 0 {
        let entry = len | if ac && run == 15 { 16 << 8 } else { 0 };
        combined[base..base + (1 << free)].fill(entry);
    } else if size <= free && (ac || size <= 11) {
        let span = 1usize << (free - size);
        for extra in 0..1usize << size {
            let value = if extra < 1 << (size - 1) { extra as i32 - (1 << size) + 1 } else { extra as i32 };
            let entry = (len + size) | (run + 1) << 8 | (value as i16 as u16 as u32) << 16;
            let at = base + extra * span;
            combined[at..at + span].fill(entry);
        }
    }
}

/// Reads entropy-coded bits, skipping stuffed zero bytes and stopping at markers.
pub(super) struct Bits<'a> {
    pub(super) data: &'a [u8],
    pub(super) pos: usize,
    pub(super) acc: u64,
    pub(super) count: u32,
    /// A marker was reached: zero bits follow, as libjpeg supplies.
    pub(super) marker: bool,
    /// How many of the low `count` bits of `acc` are those zero bits.
    pub(super) pad: u32,
    /// libjpeg's `insufficient_data`: a zero bit past the marker was consumed. MCUs that start
    /// while it is set are not decoded (they keep their coefficients) until a restart moves
    /// past a marker.
    pub(super) insufficient: bool,
    /// The number (0-7) of the next expected `RSTn` marker.
    pub(super) next_restart: u8,
}

impl<'a> Bits<'a> {
    pub(super) fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos, acc: 0, count: 0, marker: false, pad: 0, insufficient: false, next_restart: 0 }
    }

    /// Tops the buffer up to at least 57 bits. Eight bytes without a `0xFF` are read at once;
    /// near a stuffed byte or a marker the bytes are read one by one.
    #[inline]
    pub(super) fn fill(&mut self) {
        if self.count <= 56
            && !self.marker
            && let Some(&chunk) = self.data.get(self.pos..).and_then(|rest| rest.first_chunk::<8>())
        {
            let word = u64::from_be_bytes(chunk);
            // The word has a 0xFF byte when `!word` has a zero byte.
            if (!word).wrapping_sub(0x0101_0101_0101_0101) & word & 0x8080_8080_8080_8080 == 0 {
                let bytes = (64 - self.count) / 8;
                let shift = 64 - 8 * bytes;
                self.acc |= ((word >> shift) << shift) >> self.count;
                self.count += 8 * bytes;
                self.pos += bytes as usize;
                return;
            }
        }
        self.fill_bytewise();
    }

    #[inline(never)]
    fn fill_bytewise(&mut self) {
        while self.count <= 56 {
            let mut byte = 0u8;
            if !self.marker {
                match self.data.get(self.pos) {
                    Some(0xff) => match self.data.get(self.pos + 1) {
                        Some(0x00) => {
                            byte = 0xff;
                            self.pos += 2;
                        }
                        _ => self.marker = true,
                    },
                    Some(&b) => {
                        byte = b;
                        self.pos += 1;
                    }
                    None => self.marker = true,
                }
            }
            if self.marker {
                self.pad += 8;
            }
            self.acc |= (byte as u64) << (56 - self.count);
            self.count += 8;
        }
    }

    pub(super) fn peek(&mut self, n: u32) -> u32 {
        if self.count < n {
            self.fill();
        }
        (self.acc >> (64 - n)) as u32
    }

    pub(super) fn skip(&mut self, n: u32) {
        self.acc <<= n;
        self.count -= n;
        if self.count < self.pad {
            self.pad = self.count;
            self.insufficient = true;
        }
    }

    pub(super) fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek(n);
        self.skip(n);
        v
    }

    pub(super) fn decode(&mut self, t: &Huffman) -> Result<u8> {
        let (len, value) = t.fast[self.peek(8) as usize];
        if len > 0 {
            self.skip(len as u32);
            return Ok(value);
        }
        let code = self.peek(16) as i32;
        for len in 9..=16 {
            let c = code >> (16 - len);
            if c <= t.maxcode[len] {
                self.skip(len as u32);
                return t.values.get((t.valptr[len] + c) as usize).copied().ok_or_else(|| "invalid Huffman code".into());
            }
        }
        Err("invalid Huffman code".into())
    }

    /// Decodes one sequential Huffman block into `block` (zeroed by the caller), adding the DC
    /// difference to `pred`. Codes and extra bits that fit [`COMBINED_BITS`] together come from
    /// one table lookup. The bit buffer lives in locals between table lookups: the reader's fields
    /// are written back before a refill or a bit-by-bit decode and at the end, where `insufficient`
    /// is set as [`Self::skip`] would (the buffer only runs out of real bits in the block's last
    /// symbols, and the bits consumed past a marker stay consumed).
    /// After an `Err` the reader is not used again: the scan is abandoned without writing the
    /// locals back.
    pub(super) fn decode_block(&mut self, dct: &Huffman, act: &Huffman, pred: &mut i32, block: &mut [i32; 64]) -> Result<()> {
        let (mut acc, mut count) = (self.acc, self.count);
        // At least 32 bits are buffered before each symbol: a code and its extra bits are at
        // most 16 + 15.
        macro_rules! refill {
            () => {
                if count < 32 {
                    self.acc = acc;
                    self.count = count;
                    self.fill();
                    acc = self.acc;
                    count = self.count;
                }
            };
        }
        refill!();
        let entry = dct.combined[(acc >> (64 - COMBINED_BITS)) as usize];
        let diff = if entry != 0 {
            let n = entry & 0xff;
            acc <<= n;
            count -= n;
            (entry as i32) >> 16
        } else {
            self.acc = acc;
            self.count = count;
            let s = self.decode(dct)?;
            if s > 11 {
                return Err("invalid JPEG DC coefficient".into());
            }
            let diff = self.receive_extend(s);
            (acc, count) = (self.acc, self.count);
            diff
        };
        *pred = pred.wrapping_add(diff);
        block[0] = *pred;
        let mut k = 1;
        while k < 64 {
            refill!();
            let entry = act.combined[(acc >> (64 - COMBINED_BITS)) as usize];
            if entry != 0 {
                let n = entry & 0xff;
                acc <<= n;
                count -= n;
                let value = (entry as i32) >> 16;
                let advance = ((entry >> 8) & 0xff) as usize;
                if value != 0 {
                    k += advance - 1;
                    if k > 63 {
                        return Err("invalid JPEG coefficient".into());
                    }
                    block[ZIGZAG[k] & 63] = value;
                    k += 1;
                } else if advance == 0 {
                    break;
                } else {
                    k += 16;
                }
                continue;
            }
            self.acc = acc;
            self.count = count;
            let rs = self.decode(act)?;
            let (r, s) = ((rs >> 4) as usize, rs & 15);
            if s == 0 {
                (acc, count) = (self.acc, self.count);
                if r != 15 {
                    break;
                }
                k += 16;
                continue;
            }
            k += r;
            if k > 63 {
                return Err("invalid JPEG coefficient".into());
            }
            block[ZIGZAG[k] & 63] = self.receive_extend(s);
            (acc, count) = (self.acc, self.count);
            k += 1;
        }
        self.acc = acc;
        self.count = count;
        if count < self.pad {
            self.pad = count;
            self.insufficient = true;
        }
        Ok(())
    }

    /// A coefficient of `s` bits, sign-extended (F.2.2.1).
    pub(super) fn receive_extend(&mut self, s: u8) -> i32 {
        if s == 0 {
            return 0;
        }
        let v = self.bits(s as u32) as i32;
        if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v }
    }

    /// Ends a restart interval as libjpeg's `process_restart` does: discards the remaining bits
    /// and reads the expected `RSTn` marker, or resynchronizes with [`read_restart_marker`].
    pub(super) fn restart(&mut self) -> Result<()> {
        self.acc = 0;
        self.count = 0;
        self.pad = 0;
        let mut next = self.next_restart;
        let left = read_restart_marker(self, &mut next)?;
        self.next_restart = next;
        end_restart(left, &mut self.marker, &mut self.insufficient);
        Ok(())
    }
}

impl MarkerInput for Bits<'_> {
    fn find_marker(&mut self) -> Result<u8> {
        loop {
            match self.data.get(self.pos) {
                None => return Ok(EOI),
                Some(0xff) => {}
                Some(_) => {
                    // Entropy bytes the decoder did not use: skip to the next `0xFF`.
                    let rest = &self.data[self.pos..];
                    self.pos += rest.iter().position(|&b| b == 0xff).unwrap_or(rest.len());
                    continue;
                }
            }
            match self.data.get(self.pos + 1) {
                None => return Ok(EOI),
                // A fill byte: the marker starts at the last `0xFF`.
                Some(0xff) => self.pos += 1,
                // A stuffed zero byte.
                Some(0x00) => self.pos += 2,
                Some(&code) => return Ok(code),
            }
        }
    }

    fn consume_marker(&mut self) {
        self.pos = (self.pos + 2).min(self.data.len());
    }
}

/// The `EOI` marker code, which libjpeg's data source managers supply at the end of the data.
const EOI: u8 = 0xd9;
/// The first restart marker code, `RST0`.
const RST0: u8 = 0xd0;
/// The first frame marker code, `SOF0`: lower codes are not valid markers.
const SOF0: u8 = 0xc0;

/// What libjpeg's `jpeg_resync_to_restart` does with a marker found where a restart marker was
/// expected (libjpeg-turbo 3.2.1, `src/jdmarker.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Resync {
    /// Discard the marker and decode the bytes after it (libjpeg's action 1): a restart marker
    /// more than two counts from the expected one.
    Discard,
    /// Discard the marker, scan to the next one and decide again (action 2): an invalid marker
    /// code (below `SOF0`) or a restart marker one or two counts behind the expected one.
    ScanForward,
    /// Leave the marker unread (action 3): a valid non-restart marker (`SOS`, `DHT`, `EOI`, ...)
    /// or a restart marker one or two counts ahead. The interval then decodes as an empty
    /// segment, so a following scan is not overrun and a missed `RSTn` costs one interval.
    Leave,
}

/// libjpeg's `jpeg_resync_to_restart` decision for `marker` when `RST{desired}` was expected.
pub(super) fn resync_action(marker: u8, desired: u8) -> Resync {
    let rst = |offset: u8| RST0 + (desired.wrapping_add(offset) & 7);
    if marker < SOF0 {
        Resync::ScanForward
    } else if !(RST0..=RST0 + 7).contains(&marker) || marker == rst(1) || marker == rst(2) {
        // A valid non-restart marker, or one of the next two expected restart markers.
        Resync::Leave
    } else if marker == rst(7) || marker == rst(6) {
        Resync::ScanForward
    } else {
        Resync::Discard
    }
}

/// The input of a bit reader as libjpeg's marker reader sees it at a restart.
pub(super) trait MarkerInput {
    /// libjpeg's `next_marker`: skips entropy bytes, stuffed `0xFF 0x00` pairs and `0xFF` fill
    /// bytes to the next marker and returns its code, leaving the input at the marker's `0xFF`.
    /// The end of the data reads as `EOI`.
    fn find_marker(&mut self) -> Result<u8>;
    /// Moves past the marker [`Self::find_marker`] stopped at.
    fn consume_marker(&mut self);
}

/// libjpeg's `read_restart_marker` with its default `jpeg_resync_to_restart` (libjpeg-turbo
/// 3.2.1, `src/jdmarker.c`): reads the next marker, consumes it when it is `RST{next_restart}`
/// and otherwise resynchronizes as [`resync_action`] decides, then advances `next_restart`.
/// Returns whether a marker was left unread, in front of the next interval.
pub(super) fn read_restart_marker(input: &mut impl MarkerInput, next_restart: &mut u8) -> Result<bool> {
    let desired = *next_restart;
    let mut marker = input.find_marker()?;
    let left = if marker == RST0 + desired {
        input.consume_marker();
        false
    } else {
        loop {
            match resync_action(marker, desired) {
                Resync::Discard => {
                    input.consume_marker();
                    break false;
                }
                Resync::ScanForward => {
                    input.consume_marker();
                    marker = input.find_marker()?;
                }
                Resync::Leave => break true,
            }
        }
    };
    *next_restart = (desired + 1) & 7;
    Ok(left)
}

/// The bit reader state after [`read_restart_marker`], as libjpeg's `process_restart` leaves it:
/// a marker left unread stops the reader (zero bits follow) and keeps `insufficient` as it was,
/// so the interval after a truncated one stays empty; otherwise decoding resumes.
fn end_restart(left: bool, marker: &mut bool, insufficient: &mut bool) {
    *marker = left;
    if !left {
        *insufficient = false;
    }
}

/// Streaming entropy bit reader backed by a [`SourceHandle`] with a bounded buffer.
pub(super) struct StreamBits {
    pub(super) file_pos: u64,
    pub(super) buf: Vec<u8>,
    pub(super) buf_pos: usize,
    pub(super) buf_len: usize,
    pub(super) acc: u64,
    pub(super) count: u32,
    /// As [`Bits::marker`], [`Bits::pad`], [`Bits::insufficient`] and [`Bits::next_restart`].
    pub(super) marker: bool,
    pub(super) pad: u32,
    pub(super) insufficient: bool,
    pub(super) next_restart: u8,
}

impl StreamBits {
    pub(super) fn new(start_offset: u64, buf_cap: usize) -> Result<Self> {
        let buf = zeroed(&[buf_cap.max(64)], "a JPEG scan buffer")?;
        Ok(Self {
            file_pos: start_offset,
            buf,
            buf_pos: 0,
            buf_len: 0,
            acc: 0,
            count: 0,
            marker: false,
            pad: 0,
            insufficient: false,
            next_restart: 0,
        })
    }

    pub(super) fn reset(&mut self, start_offset: u64) {
        self.file_pos = start_offset;
        self.buf_pos = 0;
        self.buf_len = 0;
        self.acc = 0;
        self.count = 0;
        self.marker = false;
        self.pad = 0;
        self.insufficient = false;
        self.next_restart = 0;
    }

    pub(super) fn ensure_two(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        let avail = self.buf_len - self.buf_pos;
        if avail >= 2 {
            return Ok(());
        }
        if avail == 1 {
            self.buf[0] = self.buf[self.buf_pos];
        }
        self.buf_pos = 0;
        self.buf_len = avail;
        let n = handle.read_at(self.file_pos, &mut self.buf[avail..])?;
        self.file_pos += n as u64;
        self.buf_len += n;
        Ok(())
    }

    pub(super) fn fill(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        while self.count <= 56 {
            let mut byte = 0u8;
            if !self.marker {
                if self.buf_pos + 1 >= self.buf_len {
                    self.ensure_two(handle)?;
                }
                if self.buf_pos >= self.buf_len {
                    self.marker = true;
                } else {
                    let b = self.buf[self.buf_pos];
                    if b == 0xff {
                        if self.buf_pos + 1 < self.buf_len && self.buf[self.buf_pos + 1] == 0x00 {
                            byte = 0xff;
                            self.buf_pos += 2;
                        } else {
                            self.marker = true;
                        }
                    } else {
                        byte = b;
                        self.buf_pos += 1;
                    }
                }
            }
            if self.marker {
                self.pad += 8;
            }
            self.acc |= (byte as u64) << (56 - self.count);
            self.count += 8;
        }
        Ok(())
    }

    #[inline]
    pub(super) fn peek(&mut self, handle: &mut SourceHandle<'_>, n: u32) -> Result<u32> {
        if self.count < n {
            self.fill(handle)?;
        }
        Ok((self.acc >> (64 - n)) as u32)
    }

    #[inline]
    pub(super) fn skip(&mut self, n: u32) {
        self.acc <<= n;
        self.count -= n;
        if self.count < self.pad {
            self.pad = self.count;
            self.insufficient = true;
        }
    }

    #[inline]
    pub(super) fn bits(&mut self, handle: &mut SourceHandle<'_>, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.peek(handle, n)?;
        self.skip(n);
        Ok(v)
    }

    pub(super) fn decode(&mut self, handle: &mut SourceHandle<'_>, t: &Huffman) -> Result<u8> {
        let (len, value) = t.fast[self.peek(handle, 8)? as usize];
        if len > 0 {
            self.skip(len as u32);
            return Ok(value);
        }
        let code = self.peek(handle, 16)? as i32;
        for len in 9..=16 {
            let c = code >> (16 - len);
            if c <= t.maxcode[len] {
                self.skip(len as u32);
                return t.values.get((t.valptr[len] + c) as usize).copied().ok_or_else(|| "invalid Huffman code".into());
            }
        }
        Err("invalid Huffman code".into())
    }

    #[inline]
    pub(super) fn receive_extend(&mut self, handle: &mut SourceHandle<'_>, s: u8) -> Result<i32> {
        if s == 0 {
            return Ok(0);
        }
        let v = self.bits(handle, s as u32)? as i32;
        Ok(if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v })
    }

    /// As [`Bits::restart`].
    pub(super) fn restart(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        self.acc = 0;
        self.count = 0;
        self.pad = 0;
        let mut next = self.next_restart;
        let left = read_restart_marker(&mut StreamInput { bits: self, handle }, &mut next)?;
        self.next_restart = next;
        end_restart(left, &mut self.marker, &mut self.insufficient);
        Ok(())
    }
}

/// A [`StreamBits`] with the handle it reads from, for [`read_restart_marker`].
struct StreamInput<'b, 'h, 'a> {
    bits: &'b mut StreamBits,
    handle: &'h mut SourceHandle<'a>,
}

impl MarkerInput for StreamInput<'_, '_, '_> {
    fn find_marker(&mut self) -> Result<u8> {
        let bits = &mut *self.bits;
        loop {
            if bits.buf_pos + 1 >= bits.buf_len {
                // Refilling keeps a final `0xFF` in the buffer, so a marker left unread stays
                // where `fill` finds it.
                bits.ensure_two(self.handle)?;
            }
            if bits.buf_pos >= bits.buf_len {
                return Ok(EOI);
            }
            if bits.buf[bits.buf_pos] != 0xff {
                bits.buf_pos += 1;
                continue;
            }
            if bits.buf_pos + 1 >= bits.buf_len {
                return Ok(EOI);
            }
            match bits.buf[bits.buf_pos + 1] {
                // A fill byte: the marker starts at the last `0xFF`.
                0xff => bits.buf_pos += 1,
                // A stuffed zero byte.
                0x00 => bits.buf_pos += 2,
                code => return Ok(code),
            }
        }
    }

    fn consume_marker(&mut self) {
        self.bits.buf_pos = (self.bits.buf_pos + 2).min(self.bits.buf_len);
    }
}

/// Decodes one sequential Huffman block into `block`.
pub(super) fn decode_baseline_block(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    dct: &Huffman,
    act: &Huffman,
    pred: &mut i32,
    block: &mut [i32; 64],
) -> Result<()> {
    block.fill(0);
    let s = bits.decode(handle, dct)?;
    if s > 11 {
        return Err("invalid JPEG DC coefficient".into());
    }
    *pred = pred.wrapping_add(bits.receive_extend(handle, s)?);
    block[0] = *pred;
    let mut k = 1;
    while k < 64 {
        let rs = bits.decode(handle, act)?;
        let (r, s) = ((rs >> 4) as usize, rs & 15);
        if s == 0 {
            if r != 15 {
                break;
            }
            k += 16;
            continue;
        }
        k += r;
        if k > 63 {
            return Err("invalid JPEG coefficient".into());
        }
        block[ZIGZAG[k]] = bits.receive_extend(handle, s)?;
        k += 1;
    }
    Ok(())
}

/// Decodes one progressive DC first-scan block.
pub(super) fn decode_prog_dc_first(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    dct: &Huffman,
    pred: &mut i32,
    al: u8,
    block: &mut [i16; 64],
) -> Result<()> {
    let s = bits.decode(handle, dct)?;
    if s > 11 {
        return Err("invalid JPEG DC coefficient".into());
    }
    *pred = pred.wrapping_add(bits.receive_extend(handle, s)?);
    block[0] = (*pred << al) as i16;
    Ok(())
}

/// Decodes one progressive DC refinement-scan block.
pub(super) fn decode_prog_dc_refine(bits: &mut StreamBits, handle: &mut SourceHandle<'_>, al: u8, block: &mut [i16; 64]) -> Result<()> {
    if bits.bits(handle, 1)? != 0 {
        block[0] |= 1i16 << al;
    }
    Ok(())
}

/// Decodes one progressive AC first-scan block (`ss..=se`, `ah == 0`).
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_prog_ac_first(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    act: &Huffman,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16; 64],
) -> Result<()> {
    if *eobrun > 0 {
        *eobrun -= 1;
        return Ok(());
    }
    let mut k = ss;
    while k <= se {
        let rs = bits.decode(handle, act)?;
        let (r, s) = ((rs >> 4) as usize, rs & 15);
        if s != 0 {
            k += r;
            if k > se {
                return Err("invalid JPEG coefficient".into());
            }
            let v = bits.receive_extend(handle, s)?;
            block[ZIGZAG[k]] = (v << al) as i16;
            k += 1;
        } else if r == 15 {
            k += 16;
        } else {
            let run = (1u32 << r) + bits.bits(handle, r as u32)?;
            *eobrun = run - 1;
            break;
        }
    }
    Ok(())
}

/// Decodes one progressive AC refinement-scan block (`ss..=se`, `ah > 0`).
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_prog_ac_refine(
    bits: &mut StreamBits,
    handle: &mut SourceHandle<'_>,
    act: &Huffman,
    ss: usize,
    se: usize,
    al: u8,
    eobrun: &mut u32,
    block: &mut [i16; 64],
) -> Result<()> {
    let p1 = 1i16 << al;
    let m1 = (-1i16) << al;
    let mut k = ss;
    if *eobrun == 0 {
        while k <= se {
            let rs = bits.decode(handle, act)?;
            let mut r = (rs >> 4) as usize;
            let s = rs & 15;
            let new_val = if s != 0 {
                if s != 1 {
                    return Err("invalid JPEG AC refinement symbol".into());
                }
                if bits.bits(handle, 1)? != 0 { p1 } else { m1 }
            } else if r != 15 {
                *eobrun = (1u32 << r) + bits.bits(handle, r as u32)?;
                break;
            } else {
                0
            };
            loop {
                let c = &mut block[ZIGZAG[k]];
                if *c != 0 {
                    if bits.bits(handle, 1)? != 0 && (*c & p1) == 0 {
                        *c = if *c >= 0 { c.wrapping_add(p1) } else { c.wrapping_add(m1) };
                    }
                } else {
                    if r == 0 {
                        *c = new_val;
                        break;
                    }
                    r -= 1;
                }
                k += 1;
                if k > se {
                    // Corrupt data (such as the zero bits after a truncated interval) can run
                    // past the band before reaching the target zero coefficient: libjpeg then
                    // writes the new coefficient at the position after the band, and its
                    // `jpeg_natural_order` padding maps a position past 63 to 63.
                    if new_val != 0 {
                        block[ZIGZAG[k.min(63)]] = new_val;
                    }
                    break;
                }
            }
            k += 1;
        }
    }
    if *eobrun > 0 {
        while k <= se {
            let c = &mut block[ZIGZAG[k]];
            if *c != 0 && bits.bits(handle, 1)? != 0 && (*c & p1) == 0 {
                *c = if *c >= 0 { c.wrapping_add(p1) } else { c.wrapping_add(m1) };
            }
            k += 1;
        }
        *eobrun -= 1;
    }
    Ok(())
}
