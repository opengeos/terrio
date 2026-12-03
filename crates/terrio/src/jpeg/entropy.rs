// SPDX-FileCopyrightText: Copyright (C) 1995-1997, Thomas G. Lane.
// SPDX-FileCopyrightText: Copyright (C) 1999, Ken Murchison.
// SPDX-FileCopyrightText: Copyright (C) 2015-2016, 2018-2022, D. R. Commander.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND IJG
//
// Derived from (translated to Rust and modified):
//   libjpeg-turbo 3.2.1:
//     src/jdphuff.c

//! Huffman entropy decoding: the tables, the bit readers over a slice and over a
//! [`super::source::SourceHandle`], and the sequential and progressive (`jdphuff.c`) block decoders.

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
}

impl Huffman {
    pub(super) fn new(counts: &[u8; 16], values: Vec<u8>) -> Result<Self> {
        let mut maxcode = [-1i32; 18];
        let mut valptr = [0i32; 17];
        let mut fast = vec![(0u8, 0u8); 256];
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
        Ok(Self { maxcode, valptr, values, fast })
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
}

impl<'a> Bits<'a> {
    pub(super) fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos, acc: 0, count: 0, marker: false }
    }

    pub(super) fn fill(&mut self) {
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

    /// A coefficient of `s` bits, sign-extended (F.2.2.1).
    pub(super) fn receive_extend(&mut self, s: u8) -> i32 {
        if s == 0 {
            return 0;
        }
        let v = self.bits(s as u32) as i32;
        if v < 1 << (s - 1) { v - (1 << s) + 1 } else { v }
    }

    /// Moves past a restart marker, discarding the remaining bits.
    pub(super) fn restart(&mut self) {
        self.acc = 0;
        self.count = 0;
        self.marker = false;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xff && (0xd0..=0xd7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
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
    pub(super) marker: bool,
}

impl StreamBits {
    pub(super) fn new(start_offset: u64, buf_cap: usize) -> Result<Self> {
        let buf = zeroed(&[buf_cap.max(64)], "a JPEG scan buffer")?;
        Ok(Self { file_pos: start_offset, buf, buf_pos: 0, buf_len: 0, acc: 0, count: 0, marker: false })
    }

    pub(super) fn reset(&mut self, start_offset: u64) {
        self.file_pos = start_offset;
        self.buf_pos = 0;
        self.buf_len = 0;
        self.acc = 0;
        self.count = 0;
        self.marker = false;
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

    /// Advances past the next restart marker (`0xFF 0xD0..=0xD7`), discarding buffered bits.
    pub(super) fn restart(&mut self, handle: &mut SourceHandle<'_>) -> Result<()> {
        self.acc = 0;
        self.count = 0;
        self.marker = false;
        loop {
            if self.buf_pos + 1 >= self.buf_len {
                self.ensure_two(handle)?;
            }
            if self.buf_pos >= self.buf_len {
                return Ok(());
            }
            if self.buf[self.buf_pos] == 0xff {
                self.buf_pos += 1;
                loop {
                    if self.buf_pos >= self.buf_len {
                        self.ensure_two(handle)?;
                        if self.buf_pos >= self.buf_len {
                            return Ok(());
                        }
                    }
                    let m = self.buf[self.buf_pos];
                    self.buf_pos += 1;
                    if m != 0xff {
                        if (0xd0..=0xd7).contains(&m) {
                            return Ok(());
                        }
                        break;
                    }
                }
            } else {
                self.buf_pos += 1;
            }
        }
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
