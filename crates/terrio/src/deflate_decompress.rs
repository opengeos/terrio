// SPDX-FileCopyrightText: Copyright 2016 Eric Biggers
// SPDX-FileCopyrightText: Copyright 2026 Google LLC
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   libdeflate v1.27:
//     lib/deflate_decompress.c
//     lib/decompress_template.h
//     lib/deflate_constants.h
//     lib/zlib_decompress.c
//     lib/x86/decompress_impl.h

//! A Deflate (RFC 1951) and zlib (RFC 1950) decompressor derived from libdeflate's, the one GDAL
//! uses where it is built with it: the same decode tables, with entries of two literals or of a
//! literal and the match length after it, and the same loop where there is room to spare in the
//! input and the output.
//!
//! libdeflate wants a stream whole. This one takes it in parts of any size and stops where the
//! output is full, keeping up to 63 bits and what is left of a match: [`Inflater::read`]. That part,
//! and the careful loop that goes one symbol at a time, are Terrio's.

use zlib_rs::adler32::adler32;

/// Flags of the entries of the literal/length and offset tables. An entry ends with the bits it
/// takes from the stream (the codeword and any extra bits), below 32, with the codeword's length
/// 8 bits higher.
///
/// One or two literals: the first in bits 15 to 22, the second in bits 23 to 30.
const LITERAL: u32 = 1 << 31;
/// Two literals.
const DOUBLE: u32 = 1 << 12;
/// A pointer to a subtable or the end of the block; only where [`LITERAL`] is not set, whose
/// first literal has the same bit.
const EXCEPTIONAL: u32 = 1 << 15;
/// A pointer to a subtable: its start in bits 16 to 30 and its size, as bits, in bits 8 to 11.
const SUBTABLE: u32 = 1 << 14;
/// With [`EXCEPTIONAL`], the end of the block; without, a match length whose literal before it is
/// in bits 23 to 30 ([`FUSED_SHIFT`] is its position).
const END_OR_FUSED: u32 = 1 << FUSED_SHIFT;
const FUSED_SHIFT: u32 = 13;
const LITERAL_SHIFT: u32 = 15;
const SECOND_SHIFT: u32 = 23;

/// The bits that index the literal/length table: up to 12 with entries of two symbols, 11 without.
const LITLEN_BITS: usize = 12;
const LITLEN_SMALL_BITS: usize = 11;
/// The most entries of a literal/length table and its subtables, for 288 codewords of up to 15
/// bits: libdeflate's figure (`enough.py 288 12 15`), as the one for the offsets below.
const LITLEN_ENOUGH: usize = 4382;
const OFFSET_BITS: usize = 8;
/// The same for 32 offset codewords.
const OFFSET_ENOUGH: usize = 402;
const PRECODE_BITS: usize = 7;
const MAX_CODEWORD: usize = 15;
/// The match lengths that an entry holds with the literal before them: symbols 257 to 280, of 3 to
/// 130 bytes.
const FUSED_LENGTHS: std::ops::RangeInclusive<u16> = 257..=280;
/// The output left from which entries of two symbols are worth building: libdeflate's measure.
const COMPOUND_MIN_OUT: usize = 8192;

const MAX_MATCH: usize = 258;
/// What a copied match may write past its end.
const OVERRUN: usize = 47;
/// The most a pass of the fast loop writes: two entries of two literals, one of a literal and a length, the
/// match and what its copy writes past it. libdeflate counts four literals, the length with a literal being
/// a short one; here a copy asks for the room of the longest match.
const FAST_OUT: usize = 5 + MAX_MATCH + OVERRUN;
/// The most a pass of the fast loop reads: three refills of up to 7 bytes each, the last of which
/// reads 8.
const FAST_IN: usize = 32;

/// How many bytes of a pattern of so many repeated bytes fit in 16.
const STRIDE: [usize; 16] = [16, 16, 16, 15, 16, 15, 12, 14, 16, 9, 10, 11, 12, 13, 14, 15];

/// The entries of the symbols, less their codewords' lengths: [`entry`].
static PRECODE_SYMBOLS: [u32; 19] = {
    let (mut t, mut i) = ([0; 19], 0);
    while i < 19 {
        t[i] = (i as u32) << 16;
        i += 1;
    }
    t
};
static LITLEN_SYMBOLS: [u32; 288] = {
    let (mut t, mut i) = ([0; 288], 0);
    while i < 256 {
        t[i] = LITERAL | (i as u32) << LITERAL_SHIFT;
        i += 1;
    }
    t[256] = EXCEPTIONAL | END_OR_FUSED;
    let (mut length, mut i) = (3, 0);
    while i < 28 {
        let extra = if i < 8 { 0 } else { i / 4 - 1 };
        t[257 + i as usize] = length << 16 | extra;
        length += 1 << extra;
        i += 1;
    }
    // Symbol 285, and the two that no valid stream uses.
    (t[285], t[286], t[287]) = (258 << 16, 258 << 16, 258 << 16);
    t
};
static OFFSET_SYMBOLS: [u32; 32] = {
    let (mut t, mut offset, mut i) = ([0; 32], 1, 0);
    while i < 30 {
        let extra = if i < 2 { 0 } else { i / 2 - 1 };
        t[i as usize] = offset << 16 | extra;
        offset += 1 << extra;
        i += 1;
    }
    // The two that no valid stream uses.
    (t[30], t[31]) = (t[29], t[29]);
    t
};

/// The table entry of a symbol whose codeword has `len` bits.
fn entry(symbol: u32, len: usize) -> u32 {
    symbol + ((len as u32) << 8) + len as u32
}

/// The bit-reversed codeword after `codeword`, both of `len` bits; there is one.
fn next_codeword(codeword: usize, len: usize) -> usize {
    let bit = 1usize << (codeword ^ ((1 << len) - 1)).ilog2();
    codeword & (bit - 1) | bit
}

/// The literals and match lengths short enough to share an entry, by the length of their
/// codewords.
struct Short {
    /// Each literal's entry, without length, and codeword; the same for the match lengths.
    literals: [(u32, u16); 256],
    lengths: [(u32, u16); 24],
    /// Where those of a codeword length start; they end where those of the next do.
    literals_at: [usize; LITLEN_BITS + 2],
    lengths_at: [usize; LITLEN_BITS + 2],
}

impl Short {
    /// Writes in `table`, of `1 << bits` entries, those of two symbols whose codewords have `bits` bits
    /// together. The codewords shorter than that are all known.
    fn fill(&self, table: &mut [u32], bits: usize) {
        for first in 1..bits {
            let firsts = &self.literals[self.literals_at[first]..self.literals_at[first + 1]];
            if firsts.is_empty() {
                continue;
            }
            let second = bits - first;
            for &(symbol, codeword) in &self.literals[self.literals_at[second]..self.literals_at[second + 1]] {
                let base = LITERAL | DOUBLE | (symbol & !LITERAL) << (SECOND_SHIFT - LITERAL_SHIFT) | bits as u32;
                let after = (codeword as usize) << first;
                for &(symbol, codeword) in firsts {
                    table[after | codeword as usize] = base | symbol;
                }
            }
            for &(symbol, codeword) in &self.lengths[self.lengths_at[second]..self.lengths_at[second + 1]] {
                let base = END_OR_FUSED | entry(symbol, bits);
                let after = (codeword as usize) << first;
                for &(symbol, codeword) in firsts {
                    table[after | codeword as usize] = base | (symbol & !LITERAL) << (SECOND_SHIFT - LITERAL_SHIFT);
                }
            }
        }
    }
}

/// Builds the table that decodes the canonical code whose codewords have `lens` bits (0: unused),
/// indexed by the next `bits` bits of the stream, with subtables for the longer codewords.
/// `symbols` are the entries less their lengths. `None` for lengths that are no code; one codeword
/// alone, or none, is accepted as libdeflate does.
fn build(table: &mut [u32], lens: &[u8], symbols: &[u32], bits: usize) -> Option<()> {
    let code = Code::of(lens)?;
    code.fill(table, symbols, bits, None)
}

/// As [`build`] for the literal/length table, with entries of two symbols where `compound` and
/// there are some; returns the bits that index it, no more than the code needs.
fn build_litlen(table: &mut [u32; LITLEN_ENOUGH], lens: &[u8], compound: bool) -> Option<usize> {
    let code = Code::of(lens)?;
    let small = code.longest.min(LITLEN_SMALL_BITS);
    if !compound || !code.complete {
        code.fill(table, &LITLEN_SYMBOLS, small, None)?;
        return Some(small);
    }
    // The codeword lengths of the literals and of the match lengths that may share an entry.
    let (mut literals, mut lengths) = (0u32, 0u32);
    let mut at = 0;
    for len in 1..=code.longest.min(LITLEN_BITS - 1) {
        let sorted = &code.sorted[at..at + code.counts[len] as usize];
        at += sorted.len();
        if sorted.first().is_some_and(|&s| s < 256) {
            literals |= 1 << len;
        }
        if sorted.iter().rev().find(|s| *s <= FUSED_LENGTHS.end()).is_some_and(|s| FUSED_LENGTHS.contains(s)) {
            lengths |= 1 << len;
        }
    }
    // The longest pair that fits: it and the longest codeword need this many bits.
    let pair = (1..LITLEN_BITS)
        .filter(|&l| literals >> l & 1 != 0)
        .filter_map(|l| ((literals | lengths) & ((2 << (LITLEN_BITS - l)) - 1)).checked_ilog2().map(|m| l + m as usize))
        .max();
    let Some(pair) = pair else {
        code.fill(table, &LITLEN_SYMBOLS, small, None)?;
        return Some(small);
    };
    let bits = code.longest.max(pair).min(LITLEN_BITS);
    let mut short =
        Short { literals: [(0, 0); 256], lengths: [(0, 0); 24], literals_at: [0; LITLEN_BITS + 2], lengths_at: [0; LITLEN_BITS + 2] };
    code.fill(table, &LITLEN_SYMBOLS, bits, Some(&mut short))?;
    Some(bits)
}

/// A canonical code: how many codewords have each length, and the symbols by codeword.
struct Code {
    counts: [u16; MAX_CODEWORD + 1],
    sorted: [u16; 288],
    longest: usize,
    /// Every stream of bits starts with a codeword. If not, there is one codeword, of 1 bit, or none.
    complete: bool,
}

impl Code {
    fn of(lens: &[u8]) -> Option<Self> {
        // Counted in two halves: runs of the same length would wait for the count just written.
        let mut halves = [[0u16; 2]; MAX_CODEWORD + 1];
        let (a, b) = lens.split_at(lens.len() / 2);
        for (&a, &b) in a.iter().zip(b) {
            halves[(a & 15) as usize][0] += 1;
            halves[(b & 15) as usize][1] += 1;
        }
        for &b in &b[a.len()..] {
            halves[(b & 15) as usize][1] += 1;
        }
        let mut code = Self { counts: [0; MAX_CODEWORD + 1], sorted: [0; 288], longest: 1, complete: true };
        let (mut at, mut used) = (0, 0u32);
        for len in 1..=MAX_CODEWORD {
            let [a, b] = halves[len];
            halves[len] = [at, at + a];
            at += a + b;
            code.counts[len] = a + b;
            used += u32::from(a + b) << (MAX_CODEWORD - len);
            if a + b != 0 {
                code.longest = len;
            }
        }
        // Unused symbols go past the end, where the next ones of the other half replace them or not.
        for (i, len) in a.iter().enumerate() {
            let len = (len & 15) as usize;
            if len != 0 {
                let at = &mut halves[len][0];
                *code.sorted.get_mut(*at as usize)? = i as u16;
                *at += 1;
            }
        }
        for (i, len) in b.iter().enumerate() {
            let len = (len & 15) as usize;
            if len != 0 {
                let at = &mut halves[len][1];
                *code.sorted.get_mut(*at as usize)? = (a.len() + i) as u16;
                *at += 1;
            }
        }
        code.complete = used == 1 << MAX_CODEWORD;
        (code.complete || used == 0 || code.longest == 1 && used < 1 << MAX_CODEWORD).then_some(code)
    }

    /// Fills `table`, with the entries of two symbols from `short` if given.
    fn fill(&self, table: &mut [u32], symbols: &[u32], bits: usize, mut short: Option<&mut Short>) -> Option<()> {
        if !self.complete {
            // The only codeword, or any symbol, whatever the stream's bit: as libdeflate.
            table[..1 << bits].fill(entry(symbols[self.sorted[0] as usize], 1));
            return Some(());
        }
        let mut sorted = self.sorted.iter();
        let (mut codeword, mut len) = (0, 1);
        // The table is one of `len` bits, doubled for each longer codeword: an entry written once
        // for each codeword is copied where the bits after it differ.
        let (mut literals, mut lengths) = (0, 0);
        while len <= bits {
            let mut last = false;
            for &symbol in sorted.by_ref().take(self.counts[len] as usize) {
                table[codeword] = entry(symbols[symbol as usize], len);
                if let Some(short) = short.as_deref_mut().filter(|_| len < LITLEN_BITS) {
                    if symbol < 256 {
                        short.literals[literals] = (symbols[symbol as usize], codeword as u16);
                        literals += 1;
                    } else if FUSED_LENGTHS.contains(&symbol) {
                        short.lengths[lengths] = (symbols[symbol as usize], codeword as u16);
                        lengths += 1;
                    }
                }
                last = codeword == (1 << len) - 1;
                if !last {
                    codeword = next_codeword(codeword, len);
                }
            }
            if let Some(short) = short.as_deref_mut() {
                short.literals_at[len + 1..].fill(literals);
                short.lengths_at[len + 1..].fill(lengths);
                short.fill(&mut table[..1 << len], len);
            }
            if last {
                while len < bits {
                    table.copy_within(..1 << len, 1 << len);
                    len += 1;
                    if let Some(short) = short.as_deref_mut() {
                        short.fill(&mut table[..1 << len], len);
                    }
                }
                return Some(());
            }
            if len < bits {
                table.copy_within(..1 << len, 1 << len);
            }
            len += 1;
        }
        // The codewords longer than the table's bits: a subtable for each of their beginnings.
        let (mut end, mut start, mut prefix) = (1 << bits, 0, usize::MAX);
        loop {
            let mut left = self.counts[len] as usize;
            for &symbol in sorted.by_ref().take(left) {
                if codeword & ((1 << bits) - 1) != prefix {
                    prefix = codeword & ((1 << bits) - 1);
                    start = end;
                    // As large as the codewords that begin so need.
                    let mut more = len - bits;
                    let mut used = left;
                    while used < 1 << more {
                        more += 1;
                        used = (used << 1) + *self.counts.get(bits + more)? as usize;
                    }
                    end = start + (1 << more);
                    table[prefix] = (start as u32) << 16 | EXCEPTIONAL | SUBTABLE | (more as u32) << 8 | bits as u32;
                }
                let e = entry(symbols[symbol as usize], len - bits);
                for slot in table[start..end].iter_mut().skip(codeword >> bits).step_by(1 << (len - bits)) {
                    *slot = e;
                }
                if codeword == (1 << len) - 1 {
                    return Some(());
                }
                codeword = next_codeword(codeword, len);
                left -= 1;
            }
            len += 1;
        }
    }
}

/// Why a stream could not be inflated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    /// Not a zlib stream.
    Header,
    /// Invalid Deflate data.
    Data,
    /// A back-reference before the start of the data.
    TooFarBack,
    /// The Adler-32 does not match the data.
    Checksum,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Self::Header => "not a zlib stream",
            Self::Data => "invalid data",
            Self::TooFarBack => "a back-reference before the start of the data",
            Self::Checksum => "an Adler-32 that does not match the data",
        })
    }
}

/// What comes next in the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Header,
    Block,
    /// The lengths of the codewords that code the lengths of the block's.
    Precode,
    Lengths,
    Stored,
    Symbol,
    /// The second of two literals, for which the output had no room.
    Held(u8),
    /// The rest of a match.
    Copy,
    /// The Adler-32.
    Trailer,
    End,
}

/// The state of a stream being inflated.
///
/// Aligned to a cache line for its tables. Building one doubles it again and again by copying its first
/// half to its second; with the halves a multiple of 4 KiB apart and off a cache line, those copies alone
/// made Float64 tiles 1.6 times slower.
#[repr(align(64))]
pub(crate) struct Inflater {
    /// The next bits of the stream, `left` of them; those above are zero between calls.
    bits: u64,
    left: u32,
    next: Next,
    /// A zlib stream: with a header and an Adler-32.
    zlib: bool,
    last_block: bool,
    /// The tables are those of the fixed codes, which the next block may use too.
    fixed: bool,
    /// The lengths of a block's codewords, or first of its precode's: `have` so far, of `precodes`, or
    /// of `litlens + offsets`; the last run may go over by 137.
    lens: [u8; 288 + 32 + 137],
    have: usize,
    precodes: usize,
    litlens: usize,
    offsets: usize,
    precode: [u32; 1 << PRECODE_BITS],
    litlen: [u32; LITLEN_ENOUGH],
    litlen_bits: usize,
    offset: [u32; OFFSET_ENOUGH],
    /// What is left of a stored block or a match, and how far back the match is.
    length: usize,
    back: usize,
    adler: u32,
}

impl Inflater {
    /// For a zlib stream, whose Adler-32 is checked.
    pub(crate) fn zlib() -> Self {
        Self::new(true)
    }

    /// For Deflate data alone.
    pub(crate) fn raw() -> Self {
        Self::new(false)
    }

    fn new(zlib: bool) -> Self {
        Self {
            bits: 0,
            left: 0,
            next: if zlib { Next::Header } else { Next::Block },
            zlib,
            last_block: false,
            fixed: false,
            lens: [0; 288 + 32 + 137],
            have: 0,
            precodes: 0,
            litlens: 0,
            offsets: 0,
            precode: [0; 1 << PRECODE_BITS],
            litlen: [0; LITLEN_ENOUGH],
            litlen_bits: 0,
            offset: [0; OFFSET_ENOUGH],
            length: 0,
            back: 0,
            adler: 1,
        }
    }

    /// Whether the stream has been read to its end.
    pub(crate) fn is_done(&self) -> bool {
        self.next == Next::End
    }

    /// Inflates `input`, the next bytes of the stream, into `out` from `start` on, `out[..start]` being
    /// the data before (at least the 32 KiB before, if there is more): the bytes read and the bytes written. It
    /// stops at the end of the stream, of `input` or of `out`; what it has not read is to be given
    /// again. Reading and writing nothing before the end means that it needs more of one or the other.
    /// Up to 7 bytes after the end may count as read, by a call before the one that reaches it.
    pub(crate) fn read(&mut self, input: &[u8], out: &mut [u8], start: usize) -> Result<(usize, usize), Error> {
        let (mut at, mut to) = (0, start);
        while self.next != Next::Trailer && self.step(input, &mut at, out, &mut to)? {}
        if self.zlib {
            self.adler = adler32(self.adler, &out[start..to]);
            if self.next == Next::Trailer {
                self.trailer(input, &mut at)?;
            }
        }
        if self.next == Next::End {
            // The bytes after the stream are left.
            self.unread(&mut at);
        }
        Ok((at, to - start))
    }

    /// Goes on with what comes next in the stream; false at its end, or for want of input or output.
    fn step(&mut self, input: &[u8], at: &mut usize, out: &mut [u8], to: &mut usize) -> Result<bool, Error> {
        self.refill(input, at);
        match self.next {
            Next::Header => {
                if self.left < 16 {
                    return Ok(false);
                }
                let (cmf, flg) = (self.take(8), self.take(8));
                // Deflate, a window of 32 KiB at most, no dictionary.
                if cmf & 15 != 8 || cmf >> 4 > 7 || flg & 32 != 0 || !(cmf << 8 | flg).is_multiple_of(31) {
                    return Err(Error::Header);
                }
                self.next = Next::Block;
            }
            Next::Block => return self.block(input.len() - *at, out.len() - *to),
            Next::Precode => {
                const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                while self.have < self.precodes && self.left >= 3 {
                    self.lens[ORDER[self.have]] = self.take(3) as u8;
                    self.have += 1;
                }
                if self.have < self.precodes {
                    // Again if there is more input: 19 lengths take 57 bits, and a refill may give only 56.
                    return Ok(*at < input.len());
                }
                build(&mut self.precode, &self.lens[..19], &PRECODE_SYMBOLS, PRECODE_BITS).ok_or(Error::Data)?;
                (self.have, self.next) = (0, Next::Lengths);
            }
            Next::Lengths => {
                while self.have < self.litlens + self.offsets {
                    if self.left < 14 {
                        self.refill(input, at);
                    }
                    let e = self.precode[self.bits as usize & ((1 << PRECODE_BITS) - 1)];
                    let (used, symbol) = (e & 0xff, e >> 16);
                    let (extra, least) = match symbol {
                        0..=15 => (0, 1),
                        16 => (2, 3),
                        17 => (3, 3),
                        _ => (7, 11),
                    };
                    if self.left < used + extra {
                        return Ok(false);
                    }
                    self.take(used);
                    let n = least + self.take(extra);
                    let len = match symbol {
                        0..=15 => symbol as u8,
                        16 => *self.have.checked_sub(1).and_then(|i| self.lens.get(i)).ok_or(Error::Data)?,
                        _ => 0,
                    };
                    self.lens[self.have..self.have + n].fill(len);
                    self.have += n;
                }
                if self.have != self.litlens + self.offsets {
                    return Err(Error::Data);
                }
                self.tables(input.len() - *at, out.len() - *to)?;
            }
            Next::Stored => {
                while self.length > 0 && self.left >= 8 && *to < out.len() {
                    out[*to] = self.take(8) as u8;
                    *to += 1;
                    self.length -= 1;
                }
                if self.left == 0 {
                    let n = self.length.min(input.len() - *at).min(out.len() - *to);
                    out[*to..*to + n].copy_from_slice(&input[*at..*at + n]);
                    *at += n;
                    *to += n;
                    self.length -= n;
                }
                if self.length > 0 {
                    return Ok(false);
                }
                self.end_of_block();
            }
            Next::Symbol => {
                if input.len() - *at >= FAST_IN && out.len() - *to >= FAST_OUT {
                    self.fast(input, at, out, to)?;
                    return Ok(true);
                }
                return self.symbol(out, to);
            }
            Next::Held(literal) => {
                let Some(o) = out.get_mut(*to) else { return Ok(false) };
                *o = literal;
                *to += 1;
                self.next = Next::Symbol;
            }
            Next::Copy => {
                let n = self.length.min(out.len() - *to);
                for i in *to..*to + n {
                    out[i] = out[i - self.back];
                }
                *to += n;
                self.length -= n;
                if self.length > 0 {
                    return Ok(false);
                }
                self.next = Next::Symbol;
            }
            Next::Trailer | Next::End => return Ok(false),
        }
        Ok(true)
    }

    /// Adds the next bytes of `input` to the bits, up to at least 56 of them if there are enough.
    #[inline(always)]
    fn refill(&mut self, input: &[u8], at: &mut usize) {
        while self.left < 56 && *at < input.len() {
            self.bits |= u64::from(input[*at]) << self.left;
            self.left += 8;
            *at += 1;
        }
    }

    /// The next `n` bits, up to 32, which are there.
    #[inline(always)]
    fn take(&mut self, n: u32) -> usize {
        let v = self.bits & ((1 << n) - 1);
        self.bits >>= n;
        self.left -= n;
        v as usize
    }

    /// Gives back the whole bytes among the bits, as far as they are of this input.
    fn unread(&mut self, at: &mut usize) {
        *at -= (self.left as usize / 8).min(*at);
        (self.bits, self.left) = (0, 0);
    }

    fn end_of_block(&mut self) {
        self.next = match (self.last_block, self.zlib) {
            (false, _) => Next::Block,
            (true, true) => Next::Trailer,
            (true, false) => Next::End,
        };
    }

    /// The Adler-32 after the data, if it is all there.
    fn trailer(&mut self, input: &[u8], at: &mut usize) -> Result<(), Error> {
        self.take(self.left % 8);
        self.refill(input, at);
        if self.left >= 32 {
            if (self.take(32) as u32).swap_bytes() != self.adler {
                return Err(Error::Checksum);
            }
            self.next = Next::End;
        }
        Ok(())
    }

    /// The start of a block, with `input` more bytes to read and room for `out`.
    fn block(&mut self, input: usize, out: usize) -> Result<bool, Error> {
        if self.left < 3 {
            return Ok(false);
        }
        let last = self.bits & 1 != 0;
        match self.bits >> 1 & 3 {
            0 => {
                let skip = 3 + (self.left - 3) % 8;
                if self.left < skip + 32 {
                    return Ok(false);
                }
                self.take(skip);
                let (length, check) = (self.take(16), self.take(16));
                if length != !check & 0xffff {
                    return Err(Error::Data);
                }
                (self.length, self.next) = (length, Next::Stored);
            }
            1 => {
                self.take(3);
                if self.fixed {
                    self.next = Next::Symbol;
                } else {
                    self.lens[..144].fill(8);
                    self.lens[144..256].fill(9);
                    self.lens[256..280].fill(7);
                    self.lens[280..288].fill(8);
                    self.lens[288..320].fill(5);
                    (self.litlens, self.offsets) = (288, 32);
                    self.tables(input, out)?;
                    self.fixed = true;
                }
            }
            2 => {
                if self.left < 17 {
                    return Ok(false);
                }
                self.take(3);
                // Up to 288 and 32, as libdeflate: the last two symbols of each code are in no valid stream.
                (self.litlens, self.offsets, self.precodes) = (257 + self.take(5), 1 + self.take(5), 4 + self.take(4));
                self.lens[..19].fill(0);
                (self.have, self.fixed, self.next) = (0, false, Next::Precode);
            }
            _ => return Err(Error::Data),
        }
        self.last_block = last;
        Ok(true)
    }

    /// The decode tables of the block whose codewords' lengths are known.
    fn tables(&mut self, input: usize, out: usize) -> Result<(), Error> {
        let (litlens, offsets) = self.lens[..self.litlens + self.offsets].split_at(self.litlens);
        build(&mut self.offset, offsets, &OFFSET_SYMBOLS, OFFSET_BITS).ok_or(Error::Data)?;
        let compound = input >= FAST_IN && out >= COMPOUND_MIN_OUT;
        self.litlen_bits = build_litlen(&mut self.litlen, litlens, compound).ok_or(Error::Data)?;
        self.next = Next::Symbol;
        Ok(())
    }

    /// One entry's symbols, if the bits there are hold them and `out` has room for the first.
    #[inline]
    fn symbol(&mut self, out: &mut [u8], to: &mut usize) -> Result<bool, Error> {
        let mut used = 0;
        let mut e = self.litlen[self.bits as usize & ((1 << self.litlen_bits) - 1)];
        if e & SUBTABLE != 0 {
            used = e & 0xff;
            e = self.litlen[(e >> 16) as usize + low(self.bits >> used, e >> 8 & 31) as usize];
        }
        let extra = extra_bits(self.bits >> used, e);
        used += e & 0xff;
        if used > self.left {
            return Ok(false);
        }
        if e & (LITERAL | EXCEPTIONAL) == EXCEPTIONAL {
            self.take(used);
            self.end_of_block();
            return Ok(true);
        }
        let literal = if e & LITERAL != 0 { Some(e >> LITERAL_SHIFT) } else { (e & END_OR_FUSED != 0).then_some(e >> SECOND_SHIFT) };
        if literal.is_some() && *to == out.len() {
            return Ok(false);
        }
        let mut matched = None;
        if e & LITERAL == 0 {
            let base = if e & END_OR_FUSED != 0 { e >> 16 & 127 } else { e >> 16 };
            let mut e = self.offset[low(self.bits >> used, OFFSET_BITS as u32) as usize];
            if e & SUBTABLE != 0 {
                used += OFFSET_BITS as u32;
                e = self.offset[(e >> 16) as usize + low(self.bits >> used, e >> 8 & 31) as usize];
            }
            let back = (e >> 16) + extra_bits(self.bits >> used, e);
            used += e & 0xff;
            if used > self.left {
                return Ok(false);
            }
            if back as usize > *to + usize::from(literal.is_some()) {
                return Err(Error::TooFarBack);
            }
            matched = Some(((base + extra) as usize, back as usize));
        }
        // Up to 48 bits.
        self.bits >>= used;
        self.left -= used;
        if let Some(literal) = literal {
            out[*to] = literal as u8;
            *to += 1;
        }
        if let Some((length, back)) = matched {
            (self.length, self.back, self.next) = (length, back, Next::Copy);
        } else if e & DOUBLE != 0 {
            self.next = Next::Held((e >> SECOND_SHIFT) as u8);
        }
        Ok(true)
    }

    /// Inflates symbols to the end of the block, or while there are [`FAST_IN`] bytes to read and room
    /// for [`FAST_OUT`]. The caller has checked both for the first pass, with 56 bits held.
    fn fast(&mut self, input: &[u8], at: &mut usize, out: &mut [u8], to: &mut usize) -> Result<(), Error> {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("bmi1")
            && std::arch::is_x86_feature_detected!("bmi2")
            && std::arch::is_x86_feature_detected!("lzcnt")
        {
            // SAFETY: the processor has the instructions the function is compiled for.
            return unsafe { self.fast_bmi2(input, at, out, to) };
        }
        self.fast_loop(input, at, out, to)
    }

    /// [`Self::fast_loop`] with shifts by a variable count that take one instruction less.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "bmi1,bmi2,lzcnt")]
    fn fast_bmi2(&mut self, input: &[u8], at: &mut usize, out: &mut [u8], to: &mut usize) -> Result<(), Error> {
        self.fast_loop(input, at, out, to)
    }

    #[inline(always)]
    fn fast_loop(&mut self, input: &[u8], at: &mut usize, out: &mut [u8], to: &mut usize) -> Result<(), Error> {
        // `left` counts in its low byte only, so that a whole entry is taken from it; the bits above
        // those it counts are the stream's too.
        let (mut bits, mut left, mut stream, mut n) = (self.bits, self.left, &input[*at..], *to);
        let (litlen, offset) = (&self.litlen, &self.offset);
        let mask = (1usize << self.litlen_bits) - 1;
        macro_rules! refill {
            () => {
                let Some(next) = stream.first_chunk() else { break };
                bits |= u64::from_le_bytes(*next) << (left & 63);
                stream = &stream[(left as usize & 63 ^ 63) >> 3..];
                left |= 56;
            };
        }
        macro_rules! take {
            ($e:expr) => {
                bits >>= $e & 63;
                left = left.wrapping_sub($e);
            };
        }
        let mut e = litlen[bits as usize & mask];
        let mut ended = false;
        while stream.len() >= FAST_IN {
            // The output so far, and room for what the pass writes: nothing more to check in it.
            let Some((done, rest)) = out.split_at_mut_checked(n) else { break };
            let Some(w) = rest.first_chunk_mut::<FAST_OUT>() else { break };
            let mut before = bits;
            take!(e);
            let mut k = 0;
            // Up to three entries of literals of at most 12 bits each between refills: with 56 bits at
            // least, enough are left for a length and to look the offset up.
            if e & LITERAL != 0 {
                [w[0], w[1]] = ((e >> LITERAL_SHIFT) as u16).to_le_bytes();
                k += 1 + (e >> 12 & 1) as usize;
                e = litlen[bits as usize & mask];
                before = bits;
                take!(e);
                if e & LITERAL != 0 {
                    [w[k], w[k + 1]] = ((e >> LITERAL_SHIFT) as u16).to_le_bytes();
                    k += 1 + (e >> 12 & 1) as usize;
                    e = litlen[bits as usize & mask];
                    before = bits;
                    take!(e);
                    if e & LITERAL != 0 {
                        [w[k], w[k + 1]] = ((e >> LITERAL_SHIFT) as u16).to_le_bytes();
                        n += k + 1 + (e >> 12 & 1) as usize;
                        e = litlen[bits as usize & mask];
                        refill!();
                        continue;
                    }
                }
            }
            if e & EXCEPTIONAL != 0 {
                if e & END_OR_FUSED == 0 {
                    e = litlen[(e >> 16) as usize + low(bits, e >> 8 & 31) as usize];
                    before = bits;
                    take!(e);
                    if e & LITERAL != 0 {
                        w[k] = (e >> LITERAL_SHIFT) as u8;
                        n += k + 1;
                        e = litlen[bits as usize & mask];
                        refill!();
                        continue;
                    }
                }
                if e & EXCEPTIONAL != 0 {
                    n += k;
                    ended = true;
                    break;
                }
            }
            // The literal before the length, or a byte that the match replaces.
            let fused = e >> FUSED_SHIFT & 1;
            w[k] = (e >> SECOND_SHIFT) as u8;
            k += fused as usize;
            let length = ((e >> 16 & (fused.wrapping_sub(1) | 127)) + extra_bits(before, e)) as usize;
            e = offset[bits as usize & ((1 << OFFSET_BITS) - 1)];
            // An offset takes up to 28 bits, 21 without a subtable; 12 more look the next entry up.
            if e & EXCEPTIONAL != 0 {
                if left & 0xff < 28 + 12 {
                    refill!();
                }
                take!(OFFSET_BITS as u32);
                e = offset[(e >> 16) as usize + low(bits, e >> 8 & 31) as usize];
            } else if left & 0xff < 21 + 12 {
                refill!();
            }
            let back = ((e >> 16) + extra_bits(bits, e)) as usize;
            take!(e);
            if back > n + k {
                return Err(Error::TooFarBack);
            }
            e = litlen[bits as usize & mask];
            refill!();
            // Most matches are short and end before this pass's output.
            let near = back < 16 + 5;
            if !near {
                let v: [u8; 16] = *done[n + k - back..].first_chunk().unwrap();
                *w[k..].first_chunk_mut().unwrap() = v;
            }
            if near || length > 16 {
                copy_match(out, n + k, length, back);
            }
            n += k + length;
        }
        (*at, *to) = (input.len() - stream.len(), n);
        self.left = left & 0xff;
        self.bits = low(bits, self.left);
        if ended {
            self.end_of_block();
        }
        Ok(())
    }
}

/// The low `n` bits, up to 63.
#[inline(always)]
fn low(bits: u64, n: u32) -> u64 {
    bits & ((1 << (n & 63)) - 1)
}

/// The extra bits of the symbol of entry `e`, which starts `bits`.
#[inline(always)]
fn extra_bits(bits: u64, e: u32) -> u32 {
    (bits as u32 & ((1 << (e & 31)) - 1)) >> (e >> 8 & 31)
}

/// Copies the `length` bytes of a match `back` before `to`, and up to [`OVERRUN`] more bytes after them.
#[inline(always)]
fn copy_match(out: &mut [u8], to: usize, length: usize, back: usize) {
    let start = to - back;
    if back >= 16 {
        // 16 at a time, never read before they are written.
        let w = &mut out[start..to + MAX_MATCH + OVERRUN];
        let mut i = 0;
        while i < length {
            let v: [u8; 16] = *w[i..].first_chunk().unwrap();
            *w[back + i..].first_chunk_mut().unwrap() = v;
            i += 16;
        }
    } else {
        // The bytes repeated in 16, written as many whole times as they fit.
        let v = u128::from_le_bytes(*out[start..].first_chunk().unwrap());
        let mut v = v & (u128::MAX >> (128 - 8 * back));
        let mut n = back;
        while n < 16 {
            v |= v << (8 * n);
            n *= 2;
        }
        let w: &mut [u8; MAX_MATCH + OVERRUN] = out[to..].first_chunk_mut().unwrap();
        let mut i = 0;
        while i < length {
            *w[i..].first_chunk_mut().unwrap() = v.to_le_bytes();
            i += STRIDE[back];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Numbers that look random, the same each time.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
        }
    }

    /// `n` bytes with matches near and far, short and long, between literals of `spread` values.
    fn bytes(r: &mut Numbers, n: usize, spread: usize) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::with_capacity(n + MAX_MATCH);
        while v.len() < n {
            let back = [1, 1 + r.below(20), 1 + r.below(1000), 1 + r.below(32768)][r.below(4)];
            if back <= v.len() && r.below(4) == 0 {
                for _ in 0..[3, 3 + r.below(20), 3 + r.below(256)][r.below(3)] {
                    v.push(v[v.len() - back]);
                }
            } else {
                v.push(r.below(spread) as u8);
            }
        }
        v.truncate(n);
        v
    }

    fn zlib(v: &[u8], level: u32) -> Vec<u8> {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
        z.write_all(v).unwrap();
        z.finish().unwrap()
    }

    /// `z` inflated into at most `room` bytes, given whole: they, if the stream ends in them.
    fn whole(z: &[u8], room: usize) -> Result<Option<Vec<u8>>, Error> {
        let (mut out, mut i) = (vec![0; room], Inflater::zlib());
        let (_, n) = i.read(z, &mut out, 0)?;
        out.truncate(n);
        Ok(i.is_done().then_some(out))
    }

    /// The same, `input` bytes of the stream at a time and room for `output` more.
    fn in_parts(z: &[u8], room: usize, input: usize, output: usize) -> Result<Option<Vec<u8>>, Error> {
        let (mut out, mut i) = (vec![0; room], Inflater::zlib());
        let (mut at, mut to) = (0, 0);
        loop {
            let (end, stop) = (z.len().min(at + input), room.min(to + output));
            let (used, made) = i.read(&z[at..end], &mut out[..stop], to)?;
            assert!(at + used <= end && to + made <= stop);
            (at, to) = (at + used, to + made);
            if i.is_done() {
                out.truncate(to);
                return Ok(Some(out));
            }
            if used == 0 && made == 0 {
                return Ok(None);
            }
        }
    }

    /// Streams of every kind of block give their bytes, whatever the parts they are read in, and nothing
    /// after them is taken.
    #[test]
    fn streams_are_inflated_in_parts_of_any_size() {
        let mut r = Numbers(1);
        for (n, spread) in [(0, 1), (1, 1), (2, 200), (300, 3), (5000, 256), (40_000, 2), (120_000, 60), (150_000, 256)] {
            let v = bytes(&mut r, n, spread);
            for level in [0, 1, 6, 9] {
                let mut z = zlib(&v, level);
                let len = z.len();
                z.extend([0xa5; 11]);
                assert!(whole(&z, n).unwrap().unwrap() == v, "{n} bytes, level {level}");
                for (input, output) in [(1, 1 << 20), (1 << 20, 1), (7, 5), (100, 300), (4096, 1 << 20), (1 << 20, 4096)] {
                    assert!(in_parts(&z, n, input, output).unwrap().unwrap() == v, "{n} bytes, level {level}, {input} to {output}");
                }
                let mut out = vec![0; n];
                let mut i = Inflater::zlib();
                assert_eq!(i.read(&z, &mut out, 0).unwrap(), (len, n));
                // Without the header and the Adler-32: the bytes after the data are left.
                let mut i = Inflater::raw();
                assert_eq!(i.read(&z[2..], &mut out, 0).unwrap(), (len - 6, n));
                assert!(i.is_done() && out == v);
            }
        }
    }

    /// The first bytes of a stream that goes on; the rest once there is room.
    #[test]
    fn a_full_output_stops_the_stream() {
        let v = bytes(&mut Numbers(2), 50_000, 100);
        let z = zlib(&v, 6);
        for n in [0, 1, 2, 3, 1000, 1001, 1002, 1003, 49_999] {
            let (mut out, mut i) = (vec![0; v.len()], Inflater::zlib());
            let (used, made) = i.read(&z, &mut out[..n], 0).unwrap();
            assert!(made == n && !i.is_done() && out[..n] == v[..n], "{n}");
            assert_eq!(i.read(&z[used..], &mut out, n).unwrap().1, v.len() - n);
            assert!(i.is_done() && out == v, "{n}");
        }
    }

    /// Bits of a Deflate stream, codewords with their first bit first.
    struct Bits(Vec<u8>, u32);

    impl Bits {
        fn number(&mut self, v: u32, n: u32) {
            for i in 0..n {
                if self.1.is_multiple_of(8) {
                    self.0.push(0);
                }
                *self.0.last_mut().unwrap() |= ((v >> i & 1) as u8) << (self.1 % 8);
                self.1 += 1;
            }
        }

        fn codeword(&mut self, v: u32, n: u32) {
            self.number(v.reverse_bits() >> (32 - n), n);
        }
    }

    /// The start of a block with codes of its own: codewords of 2 bits for `A` (00), `B` (01), the end (10)
    /// and length 3 (11), of 1 (0) for offset 1. `most`: with the lengths of all 288 and 32 symbols given.
    fn own_codes(z: &mut Bits, last: bool, most: bool) {
        z.number(u32::from(last) | 2 << 1, 3);
        // 258 literals and lengths, an offset, 18 lengths of a precode of 18 (0), 1 (10) and 2 (11).
        z.number(if most { 31 } else { 1 }, 5);
        z.number(if most { 31 } else { 0 }, 5);
        z.number(14, 4);
        for symbol in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1] {
            z.number([0, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1][symbol], 3);
        }
        let run = |z: &mut Bits, zeros: u32| {
            z.codeword(0, 1);
            z.number(zeros - 11, 7);
        };
        run(z, 65);
        z.codeword(0b1111, 4);
        run(z, 138);
        run(z, 51);
        z.codeword(0b1111, 4);
        if most {
            run(z, 30);
        }
        z.codeword(0b10, 2);
        if most {
            run(z, 31);
        }
    }

    /// A pass of the fast loop writes up to five literals before a match, however near the end of the
    /// output: two entries of two, then one of a literal and the length.
    #[test]
    fn matches_after_five_literals_are_copied_near_the_end_of_the_output() {
        for before in 8190..8202 {
            for after in 285..320 {
                let mut z = Bits(vec![0x78, 1], 0);
                own_codes(&mut z, true, false);
                for _ in 0..before {
                    z.codeword(0b00, 2);
                }
                z.codeword(0b110, 3);
                for _ in 0..after {
                    z.codeword(0b00, 2);
                }
                z.codeword(0b10, 2);
                let v = vec![b'A'; before + 3 + after];
                let mut z = z.0;
                z.extend(adler32(1, &v).to_be_bytes());
                assert!(whole(&z, v.len()).unwrap().unwrap() == v, "{before} literals, a match, {after} literals");
            }
        }
    }

    /// Blocks of the fixed codes one after another, and after one with codes of its own.
    #[test]
    fn fixed_codes_follow_any_block() {
        let mut z = Bits(vec![], 0);
        for (last, own, byte) in [(0, false, b'a'), (0, false, b'b'), (0, true, b'B'), (0, false, b'c'), (1, false, b'd')] {
            if own {
                own_codes(&mut z, last == 1, false);
                z.codeword(0b01, 2);
                z.codeword(0b10, 2);
            } else {
                z.number(last | 1 << 1, 3);
                z.codeword(0x30 + u32::from(byte), 8);
                z.codeword(0, 7);
            }
        }
        let (mut out, mut i) = ([0; 5], Inflater::raw());
        assert_eq!(i.read(&z.0, &mut out, 0), Ok((z.0.len(), 5)));
        assert!(i.is_done());
        assert_eq!(&out, b"abBcd");
    }

    /// A block may give lengths for all 288 and 32 symbols, two more of each than RFC 1951 has, as
    /// libdeflate allows and zlib does not.
    #[test]
    fn blocks_may_give_the_lengths_of_unused_symbols() {
        for most in [false, true] {
            let mut z = Bits(vec![], 0);
            own_codes(&mut z, true, most);
            z.codeword(0b01, 2);
            z.codeword(0b110, 3);
            z.codeword(0b10, 2);
            let (mut out, mut i) = ([0; 4], Inflater::raw());
            assert_eq!(i.read(&z.0, &mut out, 0), Ok((z.0.len(), 4)));
            assert!(i.is_done());
            assert_eq!(&out, b"BBBB");
            let mut other = Vec::new();
            let zlib = std::io::Read::read_to_end(&mut flate2::read::DeflateDecoder::new(&z.0[..]), &mut other).is_ok();
            assert_eq!(zlib, !most);
        }
    }

    /// Damaged streams are refused or read as another decoder reads them, never a panic, and the same in
    /// parts.
    #[test]
    fn damaged_streams_are_read_as_zlib_reads_them() {
        let mut r = Numbers(3);
        let (mut read, mut refused) = (0, 0);
        for case in 0..3000 {
            let n = 1 + r.below(3000);
            let spread = 1 + r.below(256);
            let v = bytes(&mut r, n, spread);
            let mut z = zlib(&v, [0, 1, 6][case % 3]);
            if case % 4 == 0 {
                z.truncate(r.below(z.len()));
            } else {
                // Often in the lengths of the codewords, near the start.
                let at = r.below(if case % 2 == 0 { z.len() } else { z.len().min(80) });
                z[at] ^= 1 << r.below(8);
            }
            let given = whole(&z, n + 300).ok().flatten();
            let input = 1 + r.below(50);
            assert_eq!(given, in_parts(&z, n + 300, input, 1 + r.below(400)).ok().flatten(), "case {case}");
            let mut other = Vec::new();
            let zlib = std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&z[..]), &mut other).is_ok();
            // An unused length symbol or an incomplete code may be accepted, as libdeflate does; the Adler-32
            // then stands.
            if zlib && other.len() <= n + 300 {
                assert!(given.is_some_and(|given| given == other), "case {case}");
                read += 1;
            } else {
                refused += usize::from(given.is_none());
            }
        }
        assert!(read > 5 && refused > 2500, "{read} read, {refused} refused");
    }

    /// The errors by name.
    #[test]
    fn errors_say_what_is_wrong() {
        let v = bytes(&mut Numbers(4), 1000, 50);
        let z = zlib(&v, 6);
        let damaged = |at: usize, by: u8| {
            let mut z = z.clone();
            z[at] ^= by;
            whole(&z, v.len()).unwrap_err()
        };
        assert_eq!(damaged(0, 1), Error::Header);
        assert_eq!(damaged(z.len() - 1, 1), Error::Checksum);
        // A block of the kind that does not exist.
        assert_eq!(whole(&[0x78, 1, 7], 9), Err(Error::Data));
        // Fixed codes: length 3, offset 1, with nothing before.
        assert_eq!(whole(&[0x78, 1, 0b0000_0011, 0b10], 9), Err(Error::TooFarBack));
        // A stored block whose length does not match its complement.
        assert_eq!(whole(&[0x78, 1, 1, 1, 0, 1, 0], 9), Err(Error::Data));
        assert_eq!(whole(&z[..z.len() - 3], v.len()), Ok(None));
    }

    /// Codewords longer than the table's index, and codes with a single codeword or none.
    #[test]
    fn long_and_lone_codewords_are_decoded() {
        // Literals each twice as frequent as the next: codewords of up to 15 bits.
        let mut v = Vec::new();
        for i in 0..17u8 {
            v.extend(std::iter::repeat_n(i, 1 << (16 - i)));
        }
        let mut r = Numbers(5);
        for i in (1..v.len()).rev() {
            v.swap(i, r.below(i + 1));
        }
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
        z.write_all(&v).unwrap();
        let z = z.finish().unwrap();
        assert!(whole(&z, v.len()).unwrap().unwrap() == v);
        assert!(in_parts(&z, v.len(), 13, 1000).unwrap().unwrap() == v);
        let mut table = [0; LITLEN_ENOUGH];
        assert_eq!(build(&mut table, &[0, 1, 0], &OFFSET_SYMBOLS, 8), Some(()));
        assert!(table[..256].iter().all(|&e| e == entry(OFFSET_SYMBOLS[1], 1)));
        // No codeword, which RFC 1951 allows for the offsets of a block without matches: libdeflate gives
        // its first symbol, with a bit, to a stream that uses it all the same.
        assert_eq!(build(&mut table, &[0, 0, 0], &OFFSET_SYMBOLS, 8), Some(()));
        assert!(table[..256].iter().all(|&e| e == entry(OFFSET_SYMBOLS[0], 1)));
        for lens in [&[1, 1, 1][..], &[2, 0, 0], &[1, 2, 0], &[15; 32]] {
            assert_eq!(build(&mut table, lens, &OFFSET_SYMBOLS, 8), None, "{lens:?}");
        }
    }
}
