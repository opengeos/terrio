// SPDX-FileCopyrightText: Copyright 2016 Eric Biggers
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   libdeflate v1.26:
//     lib/deflate_compress.c
//     lib/hc_matchfinder.h
//     lib/matchfinder_common.h
//     lib/deflate_constants.h
//     lib/zlib_compress.c

//! A zlib (RFC 1950) / Deflate (RFC 1951) compressor derived from libdeflate.
//! Lazy parsing with the hash-chains matchfinder (max_search_depth 35, nice_match_length 65),
//! libdeflate's block splitting, length-limited Huffman codes and the stored / static / dynamic
//! block choice. GDAL (3.12) built with libdeflate compresses GeoTIFF Deflate chunks at this level.
//!
//! The other levels, 1 to 9, change the parser and how far the matchfinder searches, with the
//! parameters of libdeflate's `libdeflate_alloc_compressor_ex()` (see [`Level`]). Levels 6–9 also
//! probe a few periodic-run boundaries for maximal matches; structured rasters can therefore
//! compress more densely than libdeflate's ordinary hash-chain search.
//!
//! [`zlib_compress_rows`] compresses the rows of an image, such as a GeoTIFF chunk: after the hash
//! chains (and, at levels 6 to 9, the periodic-run probe), each search also examines the position
//! one row back, which libdeflate's matchfinder does not, so its output differs from
//! [`zlib_compress`]'s where that position gives a longer match.

use std::cell::{Cell, OnceCell};
use std::hint::select_unpredictable;
use std::sync::OnceLock;

/// Marks the branch calling it as unlikely (`std::hint::cold_path`, stable only since Rust 1.95).
#[cold]
#[inline(never)]
fn cold_path() {}

const MIN_BLOCK_LENGTH: usize = 5000;
const SOFT_MAX_BLOCK_LENGTH: usize = 300000;
const SEQ_STORE_LENGTH: usize = 50000;
const MAX_LITLEN_CODEWORD_LEN: u32 = 14;
const MAX_OFFSET_CODEWORD_LEN: u32 = 15;
const MAX_PRE_CODEWORD_LEN: u32 = 7;

const MIN_MATCH_LEN: u32 = 3;
const MAX_MATCH_LEN: u32 = 258;
const NUM_LITLEN_SYMS: usize = 288;
const NUM_OFFSET_SYMS: usize = 32;
const NUM_PRECODE_SYMS: usize = 19;
const END_OF_BLOCK: usize = 256;
const FIRST_LEN_SYM: usize = 257;

/// The parser of a compression level.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Parser {
    /// The longest match at each position (deflate_compress_greedy()).
    Greedy,
    /// A match is kept only if the next position has no better one (deflate_compress_lazy()).
    Lazy,
    /// As `Lazy`, looking two positions ahead (deflate_compress_lazy2()).
    Lazy2,
}

/// How a compression level searches: its parser, how many hash-chain candidates the matchfinder
/// examines at a position, and the match length that ends the search. Levels 2 to 9 take the
/// parsers and parameters of libdeflate's `libdeflate_alloc_compressor_ex()`. Its level 1 is
/// another compressor (a hash table of two entries per bucket, blocks of fixed length); here
/// level 1 is the greedy parser over the hash chains, examining two candidates, with that
/// level's nice match length (32). With an image's rows ([`zlib_compress_rows`]), every level
/// also examines the position one row back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Level {
    level: u32,
    parser: Parser,
    max_search_depth: u32,
    nice_match_length: u32,
}

impl Level {
    /// The default level, 6.
    pub(crate) const DEFAULT: Self = Self { level: 6, parser: Parser::Lazy, max_search_depth: 35, nice_match_length: 65 };

    /// Level `level`, from 1 (the least search) to 9 (the most); `None` for another number.
    pub(crate) fn new(level: u32) -> Option<Self> {
        let (parser, max_search_depth, nice_match_length) = match level {
            1 => (Parser::Greedy, 2, 32),
            2 => (Parser::Greedy, 6, 10),
            3 => (Parser::Greedy, 12, 14),
            4 => (Parser::Greedy, 16, 30),
            5 => (Parser::Lazy, 16, 30),
            6 => return Some(Self::DEFAULT),
            7 => (Parser::Lazy, 100, 130),
            8 => (Parser::Lazy2, 300, MAX_MATCH_LEN),
            9 => (Parser::Lazy2, 600, MAX_MATCH_LEN),
            _ => return None,
        };
        Some(Self { level, parser, max_search_depth, nice_match_length })
    }

    /// The largest input written as a stored block without trying to compress it: the higher the
    /// level, the smaller the inputs it compresses.
    fn max_passthrough_size(self) -> usize {
        55 - 4 * self.level as usize
    }

    /// The zlib header (CMF and FLG): a 32 KiB Deflate window, and the level's FLEVEL (fastest,
    /// fast, default or slowest), with FCHECK making it a multiple of 31 (RFC 1950, section 2.2).
    fn zlib_header(self) -> [u8; 2] {
        let flevel = match self.level {
            0..2 => 0,
            2..6 => 1,
            6..8 => 2,
            _ => 3,
        };
        let hdr: u16 = 0x7800 | flevel << 6;
        (hdr | (31 - hdr % 31)).to_be_bytes()
    }
}

const LENGTH_SLOT_BASE: [u32; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const EXTRA_LENGTH_BITS: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const OFFSET_SLOT_BASE: [u32; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385,
    24577,
];
const EXTRA_OFFSET_BITS: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
const PRECODE_LENS_PERMUTATION: [u8; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
const EXTRA_PRECODE_BITS: [u8; 19] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];

/// length => length slot (deflate_length_slot[]).
const LENGTH_SLOT: [u8; 259] = {
    let mut t = [0u8; 259];
    let mut slot = 0;
    let mut len = 3;
    while len <= 258 {
        while slot + 1 < 29 && LENGTH_SLOT_BASE[slot + 1] <= len as u32 {
            slot += 1;
        }
        t[len] = slot as u8;
        len += 1;
    }
    t
};

/// offset - 1 => offset slot, for offset <= 256 (deflate_offset_slot[]).
const OFFSET_SLOT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut slot = 0;
    let mut i = 0;
    while i < 256 {
        while slot + 1 < 30 && OFFSET_SLOT_BASE[slot + 1] <= i as u32 + 1 {
            slot += 1;
        }
        t[i] = slot as u8;
        i += 1;
    }
    t
};

#[inline(always)]
fn offset_slot(offset: u32) -> usize {
    let n = 256u32.wrapping_sub(offset) >> 29;
    (OFFSET_SLOT[((offset - 1) >> n) as usize & 255] as u32 + (n << 1)) as usize
}

#[inline(always)]
fn bsr32(v: u32) -> i32 {
    31 - v.leading_zeros() as i32
}

/******************************** Huffman codes *******************************/

const NUM_SYMBOL_BITS: u32 = 10;
const SYMBOL_MASK: u32 = (1 << NUM_SYMBOL_BITS) - 1;
const FREQ_MASK: u32 = !SYMBOL_MASK;

/// Codewords and lengths; litlen in [0, 288), offset in [288, 320) so that the
/// lengths are contiguous like `struct deflate_lens`.
#[derive(Clone)]
struct Codes {
    cw: [u32; NUM_LITLEN_SYMS + NUM_OFFSET_SYMS],
    lens: [u8; NUM_LITLEN_SYMS + NUM_OFFSET_SYMS],
}

/// Sorts the used symbols by (frequency, symbol). libdeflate uses a counting
/// sort plus heapsort; entries are distinct, so any sort gives the same order.
fn sort_symbols(freqs: &[u32], lens: &mut [u8], symout: &mut [u32]) -> usize {
    let mut n = 0;
    for (sym, &f) in freqs.iter().enumerate() {
        if f != 0 {
            symout[n] = sym as u32 | (f << NUM_SYMBOL_BITS);
            n += 1;
        } else {
            lens[sym] = 0;
        }
    }
    symout[..n].sort_unstable();
    n
}

fn build_tree(a: &mut [u32], sym_count: usize) {
    let last_idx = sym_count - 1;
    let (mut i, mut b, mut e) = (0usize, 0usize, 0usize);
    loop {
        let new_freq;
        if i < last_idx && (b == e || (a[i + 1] & FREQ_MASK) <= (a[b] & FREQ_MASK)) {
            new_freq = (a[i] & FREQ_MASK) + (a[i + 1] & FREQ_MASK);
            i += 2;
        } else if b + 2 <= e && (i > last_idx || (a[b + 1] & FREQ_MASK) < (a[i] & FREQ_MASK)) {
            new_freq = (a[b] & FREQ_MASK) + (a[b + 1] & FREQ_MASK);
            a[b] = ((e as u32) << NUM_SYMBOL_BITS) | (a[b] & SYMBOL_MASK);
            a[b + 1] = ((e as u32) << NUM_SYMBOL_BITS) | (a[b + 1] & SYMBOL_MASK);
            b += 2;
        } else {
            new_freq = (a[i] & FREQ_MASK) + (a[b] & FREQ_MASK);
            a[b] = ((e as u32) << NUM_SYMBOL_BITS) | (a[b] & SYMBOL_MASK);
            i += 1;
            b += 1;
        }
        a[e] = new_freq | (a[e] & SYMBOL_MASK);
        e += 1;
        if e >= last_idx {
            break;
        }
    }
}

fn compute_length_counts(a: &mut [u32], root_idx: usize, len_counts: &mut [u32; 16], max_len: u32) {
    len_counts.fill(0);
    len_counts[1] = 2;
    a[root_idx] &= SYMBOL_MASK;
    for node in (0..root_idx).rev() {
        let parent = (a[node] >> NUM_SYMBOL_BITS) as usize;
        let parent_depth = a[parent] >> NUM_SYMBOL_BITS;
        let mut depth = parent_depth + 1;
        a[node] = (a[node] & SYMBOL_MASK) | (depth << NUM_SYMBOL_BITS);
        if depth >= max_len {
            depth = max_len;
            loop {
                depth -= 1;
                if len_counts[depth as usize] != 0 {
                    break;
                }
            }
        }
        len_counts[depth as usize] -= 1;
        len_counts[depth as usize + 1] += 2;
    }
}

fn gen_codewords(a: &mut [u32], lens: &mut [u8], len_counts: &[u32; 16], max_len: u32) {
    let mut i = 0;
    for len in (1..=max_len).rev() {
        for _ in 0..len_counts[len as usize] {
            lens[(a[i] & SYMBOL_MASK) as usize] = len as u8;
            i += 1;
        }
    }
    let mut next = [0u32; 16];
    for len in 2..=max_len as usize {
        next[len] = (next[len - 1] + len_counts[len - 1]) << 1;
    }
    for sym in 0..lens.len() {
        let len = lens[sym] as u32;
        a[sym] = next[len as usize].reverse_bits() >> ((32 - len) & 31);
        next[len as usize] += 1;
    }
}

/// deflate_make_huffman_code(): length-limited canonical Huffman code.
fn make_huffman_code(max_len: u32, freqs: &[u32], lens: &mut [u8], codewords: &mut [u32]) {
    let num_used = sort_symbols(freqs, lens, codewords);
    if num_used < 2 {
        let sym = if num_used != 0 { (codewords[0] & SYMBOL_MASK) as usize } else { 0 };
        let nonzero_idx = if sym != 0 { sym } else { 1 };
        codewords[0] = 0;
        lens[0] = 1;
        codewords[nonzero_idx] = 1;
        lens[nonzero_idx] = 1;
        return;
    }
    build_tree(codewords, num_used);
    let mut len_counts = [0u32; 16];
    compute_length_counts(codewords, num_used - 2, &mut len_counts, max_len);
    gen_codewords(codewords, lens, &len_counts, max_len);
}

#[derive(Clone)]
struct Freqs {
    litlen: [u32; NUM_LITLEN_SYMS],
    offset: [u32; NUM_OFFSET_SYMS],
}

fn make_huffman_codes(freqs: &Freqs, codes: &mut Codes) {
    let (ll_lens, off_lens) = codes.lens.split_at_mut(NUM_LITLEN_SYMS);
    let (ll_cw, off_cw) = codes.cw.split_at_mut(NUM_LITLEN_SYMS);
    make_huffman_code(MAX_LITLEN_CODEWORD_LEN, &freqs.litlen, ll_lens, ll_cw);
    make_huffman_code(MAX_OFFSET_CODEWORD_LEN, &freqs.offset, off_lens, off_cw);
}

fn cached_static_codes() -> &'static Codes {
    static STATIC_CODES: OnceLock<Codes> = OnceLock::new();
    STATIC_CODES.get_or_init(static_codes)
}

fn static_codes() -> Codes {
    let mut f = Freqs { litlen: [0; NUM_LITLEN_SYMS], offset: [1; NUM_OFFSET_SYMS] };
    // 1 << (9 - codeword length) for the RFC 1951 static lengths 8, 9, 7, 8.
    for (i, x) in f.litlen.iter_mut().enumerate() {
        *x = match i {
            0..144 => 2,
            144..256 => 1,
            256..280 => 4,
            _ => 2,
        };
    }
    let mut c = Codes { cw: [0; 320], lens: [0; 320] };
    make_huffman_codes(&f, &mut c);
    c
}

/********************************** Precode ***********************************/

struct Precode {
    freqs: [u32; NUM_PRECODE_SYMS],
    cw: [u32; NUM_PRECODE_SYMS],
    lens: [u8; NUM_PRECODE_SYMS],
    items: [u32; NUM_LITLEN_SYMS + NUM_OFFSET_SYMS],
    num_litlen_syms: usize,
    num_offset_syms: usize,
    num_explicit_lens: usize,
    num_items: usize,
}

fn compute_precode_items(lens: &[u8], freqs: &mut [u32; 19], items: &mut [u32]) -> usize {
    freqs.fill(0);
    let num_lens = lens.len();
    let mut n = 0;
    let mut run_start = 0;
    loop {
        let len = lens[run_start];
        let mut run_end = run_start;
        loop {
            run_end += 1;
            if run_end == num_lens || len != lens[run_end] {
                break;
            }
        }
        if len == 0 {
            while run_end - run_start >= 11 {
                let extra = ((run_end - run_start) - 11).min(0x7F);
                freqs[18] += 1;
                items[n] = 18 | (extra as u32) << 5;
                n += 1;
                run_start += 11 + extra;
            }
            if run_end - run_start >= 3 {
                let extra = ((run_end - run_start) - 3).min(0x7);
                freqs[17] += 1;
                items[n] = 17 | (extra as u32) << 5;
                n += 1;
                run_start += 3 + extra;
            }
        } else if run_end - run_start >= 4 {
            freqs[len as usize] += 1;
            items[n] = len as u32;
            n += 1;
            run_start += 1;
            loop {
                let extra = ((run_end - run_start) - 3).min(0x3);
                freqs[16] += 1;
                items[n] = 16 | (extra as u32) << 5;
                n += 1;
                run_start += 3 + extra;
                if run_end - run_start < 3 {
                    break;
                }
            }
        }
        while run_start != run_end {
            freqs[len as usize] += 1;
            items[n] = len as u32;
            n += 1;
            run_start += 1;
        }
        if run_start == num_lens {
            return n;
        }
    }
}

fn precompute_huffman_header(codes: &mut Codes, p: &mut Precode) {
    let lens = &mut codes.lens;
    p.num_litlen_syms = NUM_LITLEN_SYMS;
    while p.num_litlen_syms > 257 && lens[p.num_litlen_syms - 1] == 0 {
        p.num_litlen_syms -= 1;
    }
    p.num_offset_syms = NUM_OFFSET_SYMS;
    while p.num_offset_syms > 1 && lens[NUM_LITLEN_SYMS + p.num_offset_syms - 1] == 0 {
        p.num_offset_syms -= 1;
    }
    let (nl, no) = (p.num_litlen_syms, p.num_offset_syms);
    if nl != NUM_LITLEN_SYMS {
        lens.copy_within(NUM_LITLEN_SYMS..NUM_LITLEN_SYMS + no, nl);
    }
    p.num_items = compute_precode_items(&lens[..nl + no], &mut p.freqs, &mut p.items);
    make_huffman_code(MAX_PRE_CODEWORD_LEN, &p.freqs, &mut p.lens, &mut p.cw);
    p.num_explicit_lens = NUM_PRECODE_SYMS;
    while p.num_explicit_lens > 4 && p.lens[PRECODE_LENS_PERMUTATION[p.num_explicit_lens - 1] as usize] == 0 {
        p.num_explicit_lens -= 1;
    }
    if nl != NUM_LITLEN_SYMS {
        lens.copy_within(nl..nl + no, NUM_LITLEN_SYMS);
    }
}

/******************************** Bit writer **********************************/

/// The output buffer is grown before each block to hold the block plus 8 bytes
/// of slack, so a whole word can always be stored at `pos`.
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    pos: usize,
    bitbuf: u64,
    bitcount: u32,
}

impl BitWriter<'_> {
    #[inline(always)]
    fn add(&mut self, bits: u32, n: u32) {
        self.bitbuf |= (bits as u64) << self.bitcount;
        self.bitcount += n;
    }

    #[inline(always)]
    fn flush(&mut self) {
        self.out[self.pos..self.pos + 8].copy_from_slice(&self.bitbuf.to_le_bytes());
        self.bitbuf >>= self.bitcount & !7;
        self.pos += (self.bitcount >> 3) as usize;
        self.bitcount &= 7;
    }
}

/***************************** Block split stats ******************************/

const NUM_LITERAL_OBSERVATION_TYPES: usize = 8;
const NUM_OBSERVATION_TYPES: usize = 10;
const NUM_OBSERVATIONS_PER_BLOCK_CHECK: u32 = 512;

#[derive(Default)]
struct SplitStats {
    new_observations: [u32; NUM_OBSERVATION_TYPES],
    observations: [u32; NUM_OBSERVATION_TYPES],
    num_new_observations: u32,
    num_observations: u32,
}

impl SplitStats {
    #[inline(always)]
    fn observe_literal(&mut self, lit: u8) {
        self.new_observations[(((lit >> 5) & 0x6) | (lit & 1)) as usize] += 1;
        self.num_new_observations += 1;
    }

    #[inline(always)]
    fn observe_match(&mut self, length: u32) {
        self.new_observations[NUM_LITERAL_OBSERVATION_TYPES + (length >= 9) as usize] += 1;
        self.num_new_observations += 1;
    }

    fn merge_new_observations(&mut self) {
        for i in 0..NUM_OBSERVATION_TYPES {
            self.observations[i] += self.new_observations[i];
            self.new_observations[i] = 0;
        }
        self.num_observations += self.num_new_observations;
        self.num_new_observations = 0;
    }

    #[inline(never)]
    fn do_end_block_check(&mut self, block_length: u32) -> bool {
        if self.num_observations > 0 {
            let mut total_delta = 0u32;
            for i in 0..NUM_OBSERVATION_TYPES {
                let expected = self.observations[i] * self.num_new_observations;
                let actual = self.new_observations[i] * self.num_observations;
                total_delta += actual.abs_diff(expected);
            }
            let num_items = self.num_observations + self.num_new_observations;
            let mut cutoff = self.num_new_observations * 200 / 512 * self.num_observations;
            if block_length < 10000 && num_items < 8192 {
                cutoff += (cutoff as u64 * (8192 - num_items) as u64 / 8192) as u32;
            }
            if total_delta + (block_length / 4096) * self.num_observations >= cutoff {
                return true;
            }
        }
        self.merge_new_observations();
        false
    }

    #[inline(always)]
    fn should_end_block(&mut self, block_begin: usize, in_next: usize, in_end: usize) -> bool {
        if self.num_new_observations < NUM_OBSERVATIONS_PER_BLOCK_CHECK
            || in_next - block_begin < MIN_BLOCK_LENGTH
            || in_end - in_next < MIN_BLOCK_LENGTH
        {
            return false;
        }
        self.do_end_block_check((in_next - block_begin) as u32)
    }
}

/********************************* Compressor *********************************/

/// A literal run followed by a match (length 0 = end of block).
#[derive(Clone, Copy, Default, Debug)]
struct Sequence {
    litrunlen_and_length: u32,
    offset: u16,
    offset_slot: u16,
}
const SEQ_LENGTH_SHIFT: u32 = 23;
const SEQ_LITRUNLEN_MASK: u32 = (1 << SEQ_LENGTH_SHIFT) - 1;

struct Compressor {
    /// Literals since the last match, and the number of sequences, of the
    /// current block (kept in memory, like libdeflate's `seq`).
    litrunlen: u32,
    num_seqs: usize,
    freqs: Freqs,
    split_stats: SplitStats,
    codes: Codes,
    static_codes: Codes,
    precode: Precode,
}

impl Compressor {
    #[inline(always)]
    fn choose_literal(&mut self, literal: u8) {
        self.freqs.litlen[literal as usize] += 1;
        self.split_stats.observe_literal(literal);
        self.litrunlen += 1;
    }

    #[inline(always)]
    fn choose_match(&mut self, length: u32, offset: u32, seqs: &mut Vec<Sequence>) {
        let length_slot = LENGTH_SLOT[length as usize] as usize;
        let offset_slot = offset_slot(offset);
        self.freqs.litlen[FIRST_LEN_SYM + length_slot] += 1;
        self.freqs.offset[offset_slot] += 1;
        self.split_stats.observe_match(length);
        seqs.push(Sequence {
            litrunlen_and_length: self.litrunlen | length << SEQ_LENGTH_SHIFT,
            offset: offset as u16,
            offset_slot: offset_slot as u16,
        });
        self.num_seqs += 1;
        self.litrunlen = 0;
    }

    fn finish_block<'a>(&mut self, w: BitWriter<'a>, block: &[u8], seqs: &[Sequence], is_final: bool) -> BitWriter<'a> {
        self.freqs.litlen[END_OF_BLOCK] += 1;
        make_huffman_codes(&self.freqs, &mut self.codes);
        self.flush_block(w, block, seqs, is_final)
    }

    /// deflate_flush_block(): choose the cheapest of dynamic, static and
    /// stored, then write it.
    /// The writer is passed by value so that its state stays in registers.
    fn flush_block<'a>(&mut self, mut w: BitWriter<'a>, block: &[u8], seqs: &[Sequence], is_final: bool) -> BitWriter<'a> {
        let block_length = block.len();
        let mut dynamic_cost = 3u32;
        let mut static_cost = 3u32;
        let mut uncompressed_cost = 3u32;

        precompute_huffman_header(&mut self.codes, &mut self.precode);
        let p = &self.precode;
        let f = &self.freqs;
        let lens = &self.codes.lens;

        dynamic_cost += 5 + 5 + 4 + 3 * p.num_explicit_lens as u32;
        for ((&freq, &len), &extra) in p.freqs.iter().zip(&p.lens).zip(&EXTRA_PRECODE_BITS) {
            dynamic_cost += freq * (extra as u32 + len as u32);
        }
        for (sym, (&freq, &len)) in f.litlen[..256].iter().zip(&lens[..256]).enumerate() {
            dynamic_cost += freq * len as u32;
            static_cost += freq * if sym < 144 { 8 } else { 9 };
        }
        dynamic_cost += lens[END_OF_BLOCK] as u32;
        static_cost += 7;
        for (i, &extra) in EXTRA_LENGTH_BITS.iter().enumerate() {
            let sym = FIRST_LEN_SYM + i;
            dynamic_cost += f.litlen[sym] * (extra as u32 + lens[sym] as u32);
            static_cost += f.litlen[sym] * (extra as u32 + self.static_codes.lens[sym] as u32);
        }
        for (sym, &extra) in EXTRA_OFFSET_BITS.iter().enumerate() {
            dynamic_cost += f.offset[sym] * (extra as u32 + lens[NUM_LITLEN_SYMS + sym] as u32);
            static_cost += f.offset[sym] * (extra as u32 + 5);
        }
        uncompressed_cost +=
            ((w.bitcount + 3).wrapping_neg() & 7) + 32 + 40 * (block_length.div_ceil(65535) as u32 - 1) + 8 * block_length as u32;

        let best_cost = dynamic_cost.min(static_cost.min(uncompressed_cost));
        // Grow the output to the chosen block's size only: a buffer of the whole compress bound
        // would be zeroed, and its pages touched, on every call.
        let end = w.pos + (w.bitcount + best_cost).div_ceil(8) as usize + 8;
        if w.out.len() < end {
            w.out.resize(end, 0);
        }

        if best_cost == uncompressed_cost {
            let mut in_next = 0;
            loop {
                let mut bfinal = 0u8;
                let mut len = 65535;
                if block_length - in_next <= 65535 {
                    bfinal = is_final as u8;
                    len = block_length - in_next;
                }
                w.out[w.pos] = (bfinal << w.bitcount) | w.bitbuf as u8;
                w.pos += 1;
                if w.bitcount > 5 {
                    w.out[w.pos] = 0;
                    w.pos += 1;
                }
                w.bitbuf = 0;
                w.bitcount = 0;
                w.out[w.pos..w.pos + 2].copy_from_slice(&(len as u16).to_le_bytes());
                w.out[w.pos + 2..w.pos + 4].copy_from_slice(&(!(len as u16)).to_le_bytes());
                w.pos += 4;
                w.out[w.pos..w.pos + len].copy_from_slice(&block[in_next..in_next + len]);
                w.pos += len;
                in_next += len;
                if in_next == block_length {
                    return w;
                }
            }
        }

        let codes = if best_cost == static_cost {
            w.add(is_final as u32, 1);
            w.add(1, 2);
            w.flush();
            &self.static_codes
        } else {
            w.add(is_final as u32, 1);
            w.add(2, 2);
            w.add(p.num_litlen_syms as u32 - 257, 5);
            w.add(p.num_offset_syms as u32 - 1, 5);
            w.add(p.num_explicit_lens as u32 - 4, 4);
            w.add(p.lens[PRECODE_LENS_PERMUTATION[0] as usize] as u32, 3);
            w.flush();
            for &sym in &PRECODE_LENS_PERMUTATION[1..p.num_explicit_lens] {
                w.add(p.lens[sym as usize] as u32, 3);
            }
            w.flush();
            for &item in &p.items[..p.num_items] {
                let sym = (item & 0x1F) as usize;
                w.add(p.cw[sym], p.lens[sym] as u32);
                w.add(item >> 5, EXTRA_PRECODE_BITS[sym] as u32);
                w.flush();
            }
            &self.codes
        };

        // deflate_compute_full_len_codewords()
        let mut len_cw = [0u32; 259];
        let mut len_lens = [0u8; 259];
        for len in MIN_MATCH_LEN as usize..=MAX_MATCH_LEN as usize {
            let slot = LENGTH_SLOT[len] as usize;
            let sym = FIRST_LEN_SYM + slot;
            let extra = len as u32 - LENGTH_SLOT_BASE[slot];
            len_cw[len] = codes.cw[sym] | (extra << codes.lens[sym]);
            len_lens[len] = codes.lens[sym] + EXTRA_LENGTH_BITS[slot];
        }

        let ll_cw = &codes.cw[..256];
        let ll_lens = &codes.lens[..256];
        let out = &mut w.out[..];
        let mut pos = w.pos;
        let mut bitbuf = w.bitbuf;
        let mut bitcount = w.bitcount;
        macro_rules! add_bits {
            ($bits:expr, $n:expr) => {{
                bitbuf |= ($bits as u64) << bitcount;
                bitcount += $n;
            }};
        }
        macro_rules! flush_bits {
            () => {{
                // `flush_block` sized `w.out` for the entire block plus 8 bytes of slack.
                out[pos..pos + 8].copy_from_slice(&bitbuf.to_le_bytes());
                bitbuf >>= bitcount & !7;
                pos += (bitcount >> 3) as usize;
                bitcount &= 7;
            }};
        }
        let mut in_next = 0;
        for seq in seqs {
            let litrunlen = (seq.litrunlen_and_length & SEQ_LITRUNLEN_MASK) as usize;
            let length = seq.litrunlen_and_length >> SEQ_LENGTH_SHIFT;
            let lits = &block[in_next..in_next + litrunlen];
            in_next += litrunlen;
            // Up to 4 literals (4 * 14 bits) between flushes.
            let (quads, rest) = lits.as_chunks::<4>();
            for quad in quads {
                let l0 = quad[0] as usize;
                let l1 = quad[1] as usize;
                let l2 = quad[2] as usize;
                let l3 = quad[3] as usize;
                add_bits!(ll_cw[l0], ll_lens[l0] as u32);
                add_bits!(ll_cw[l1], ll_lens[l1] as u32);
                add_bits!(ll_cw[l2], ll_lens[l2] as u32);
                add_bits!(ll_cw[l3], ll_lens[l3] as u32);
                flush_bits!();
            }
            if !rest.is_empty() {
                for &lit in rest {
                    add_bits!(ll_cw[lit as usize], ll_lens[lit as usize] as u32);
                }
                flush_bits!();
            }
            if length == 0 {
                break;
            }
            // WRITE_MATCH
            let os = seq.offset_slot as usize;
            add_bits!(len_cw[length as usize], len_lens[length as usize] as u32);
            add_bits!(codes.cw[NUM_LITLEN_SYMS + os], codes.lens[NUM_LITLEN_SYMS + os] as u32);
            add_bits!(seq.offset as u32 - OFFSET_SLOT_BASE[os], EXTRA_OFFSET_BITS[os] as u32);
            flush_bits!();
            in_next += length as usize;
        }
        debug_assert_eq!(in_next, block_length);
        add_bits!(codes.cw[END_OF_BLOCK], codes.lens[END_OF_BLOCK] as u32);
        flush_bits!();
        w.pos = pos;
        w.bitbuf = bitbuf;
        w.bitcount = bitcount;
        w
    }
}

/***************************** hc_matchfinder *********************************/

const WINDOW_SIZE: u32 = 32768;
const WINDOW_MASK: usize = WINDOW_SIZE as usize - 1;
const HASH3_ORDER: u32 = 15;
const HASH4_ORDER: u32 = 16;
const MF_INITVAL: i16 = i16::MIN;
// One array holds hash3_tab, hash4_tab and next_tab, like struct hc_matchfinder.
const HASH3_TAB: usize = 0;
const HASH4_TAB: usize = 1 << HASH3_ORDER;
const NEXT_TAB: usize = HASH4_TAB + (1 << HASH4_ORDER);
const MF_SIZE: usize = NEXT_TAB + WINDOW_SIZE as usize;
type Matchfinder = [i16; MF_SIZE];
/// The input a search reads, from 32 KiB before the matchfinder's base on: positions -32768 to
/// 32767 (an i16 node), and 264 bytes more (a match is at most 258 bytes long, and the last
/// 4-byte read of a candidate ends 4 bytes past it).
const SPAN: usize = 2 * WINDOW_SIZE as usize + 264;

#[inline(always)]
fn lz_hash(seq: u32, num_bits: u32) -> usize {
    (seq.wrapping_mul(0x1E35A7BD) >> (32 - num_bits)) as usize
}

/// matchfinder_rebase(): subtract 32768 from every entry, saturating.
fn slide_window(mf: &mut Matchfinder) {
    for x in mf.iter_mut() {
        *x = i16::MIN | (*x & !(*x >> 15));
    }
}

/// The 4 bytes of `s` at `i`, little-endian.
#[inline(always)]
fn load_u32(s: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(s[i..i + 4].try_into().unwrap())
}

/// The 8 bytes of `s` at `i`, little-endian.
#[inline(always)]
fn load_u64(s: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(s[i..i + 8].try_into().unwrap())
}

/// lz_extend(): the number of leading bytes at which `a` and `b` agree, counting from `len`
/// (already known to agree) up to `a.len()`; `b` is at least as long as `a`.
#[inline(always)]
fn lz_extend(a: &[u8], b: &[u8], mut len: usize) -> usize {
    let max_len = a.len();
    let b = &b[..max_len];
    while len + 8 <= max_len {
        let v = load_u64(a, len) ^ load_u64(b, len);
        if v != 0 {
            return len + (v.trailing_zeros() >> 3) as usize;
        }
        len += 8;
    }
    while len < max_len && a[len] == b[len] {
        len += 1;
    }
    len
}

/// The length of the match one row back, at `w[r]`, whose first 4 bytes agree with `cur`'s. Out
/// of line: inlined, its loop makes the code of the searches around it slower (by register
/// allocation), with rows or without, even where it never runs.
#[cold]
#[inline(never)]
fn row_extend(cur: &[u8], w: &[u8; SPAN], r: usize) -> u32 {
    lz_extend(cur, &w[r..], 4) as u32
}

/// Inline pre-filter for [`repeated_run_candidate`]: whether `input` begins with a repeat of
/// period 2, 4 or 8 (a run of one byte repeated 4 or more times also has period 2).
#[inline(always)]
fn has_periodic_prefix(input: &[u8]) -> bool {
    (input.len() >= 4 && input[..2] == input[2..4])
        || (input.len() >= 8 && input[..4] == input[4..8])
        || (input.len() >= 16 && input[..8] == input[8..16])
}

/// Probe a few earlier boundaries of a periodic run for a full-length match. A head hash inside a
/// uniform run has many redundant candidates; the boundary's hash is more selective.
/// All reads here are checked slices, and each candidate remains in the Deflate window.
#[cold]
#[inline(never)]
fn repeated_run_candidate(s: &[u8], at: usize, max_len: usize, base: usize, tab: &Matchfinder) -> Option<usize> {
    const MIN_REPEAT: usize = 4;
    if max_len <= MIN_REPEAT {
        return None;
    }
    let input = &s[at..at + max_len];
    let period = [8, 4, 2, 1].into_iter().find(|&period| 2 * period <= input.len() && input[..period] == input[period..2 * period])?;
    let mut run = period;
    while run + 8 <= max_len && input[run..run + 8] == input[run - period..run - period + 8] {
        run += 8;
    }
    while run < max_len && input[run] == input[run - period] {
        run += 1;
    }
    if run < MIN_REPEAT {
        return None;
    }
    // Include the first byte after the prefix when it ends here. If it fills
    // the entire match, anchor at the suffix instead: subtracting its offset
    // jumps past redundant interior positions to a whole earlier occurrence.
    let tail = if run == max_len { run - 4 } else { run - 3 };
    let hash = lz_hash(u32::from_le_bytes(input[tail..tail + 4].try_into().unwrap()), HASH4_ORDER);
    let mut node = tab[HASH4_TAB + hash];
    for _ in 0..4 {
        let Some(anchor) = base.checked_add_signed(node as isize) else { break };
        let Some(start) = anchor.checked_sub(tail) else { break };
        if start >= at || at - start >= WINDOW_SIZE as usize {
            break;
        }
        if input == &s[start..start + max_len] {
            return Some(start);
        }
        node = tab[NEXT_TAB + (node as usize & WINDOW_MASK)];
    }
    None
}

/// Position-relative matchfinder state: `base` is the input index that the
/// i16 positions are relative to, `next_hashes` the hashes for the next byte, `row` the length of
/// the input's rows when it holds an image (at most 32,767 bytes), 0 otherwise.
struct Mf<'t, 'a> {
    tab: &'t mut Matchfinder,
    base: usize,
    next_hashes: [usize; 2],
    /// The input around `base` ([`SPAN`] bytes from base - 32768 on): where the searches and
    /// insertions read it, set when `base` changes.
    win: &'a [u8; SPAN],
    pads: &'a Pads,
    row: usize,
}

/// The windows that are not all in the input, at its start and its end (at most two bases
/// there): a copy of what is, zeros elsewhere. Bytes outside the input are never read for a match
/// or a hash (no node points there, and a hash needs 4 bytes of input).
#[derive(Default)]
struct Pads {
    head: OnceCell<Box<[u8]>>,
    tail: [OnceCell<(usize, Box<[u8]>)>; 2],
}

/// slide_window(), then the window for the new `base`.
#[cold]
#[inline(never)]
fn slid<'a>(tab: &mut Matchfinder, s: &'a [u8], pads: &'a Pads, base: usize) -> &'a [u8; SPAN] {
    slide_window(tab);
    window(s, pads, base)
}

/// The window for `base`: the input's own bytes where they are all there, else a padded copy.
fn window<'a>(s: &'a [u8], pads: &'a Pads, base: usize) -> &'a [u8; SPAN] {
    const W: usize = WINDOW_SIZE as usize;
    if base >= W
        && let Some(w) = s.get(base - W..base + SPAN - W)
    {
        return w.try_into().unwrap();
    }
    cold_path();
    let fill = || {
        let mut v = vec![0; SPAN].into_boxed_slice();
        let lo = base.saturating_sub(W);
        let hi = (base + SPAN - W).min(s.len());
        let at = lo + W - base;
        v[at..at + (hi - lo)].copy_from_slice(&s[lo..hi]);
        v
    };
    let pad = if base == 0 {
        pads.head.get_or_init(fill)
    } else if let Some((b, pad)) = pads.tail[0].get()
        && *b == base
    {
        pad
    } else if pads.tail[0].get().is_none() {
        &pads.tail[0].get_or_init(|| (base, fill())).1
    } else {
        let (b, pad) = pads.tail[1].get_or_init(|| (base, fill()));
        assert_eq!(*b, base);
        pad
    };
    (&pad[..]).try_into().unwrap()
}

impl<'t, 'a> Mf<'t, 'a> {
    fn new(tab: &'t mut Matchfinder, s: &'a [u8], pads: &'a Pads, row: usize) -> Self {
        Mf { tab, base: 0, next_hashes: [0, 0], win: window(s, pads, 0), pads, row }
    }

    /// matchfinder_rebase(): slides the window 32 KiB on. The out-of-line part takes and returns
    /// values, so that `self` is not borrowed by a call and can stay in registers.
    #[inline(always)]
    fn slide(&mut self, s: &'a [u8]) {
        self.base += WINDOW_SIZE as usize;
        self.win = slid(self.tab, s, self.pads, self.base);
    }

    /// hc_matchfinder_longest_match(): returns (length, offset); length is
    /// `best_len` and offset 0 if nothing longer than `best_len` was found.
    ///
    /// Then, unlike libdeflate, when the input has rows (`HAS_ROW`), the position one row back
    /// (`row`, at most 32,767 bytes back, within the window): its match is taken only when it is
    /// longer than the best of the hash chains and, at levels 6 to 9 (`PROBE_REPEATS`), of the
    /// periodic-run probe; one only as long is not taken, so the nearer match stays. The chains
    /// can miss it: their search ends after `max_search_depth` positions, before the start of a
    /// long run above, or once a match reaches `nice_len`.
    ///
    /// `max_len` is the number of bytes left, at most MAX_MATCH_LEN, and `nice_len <= max_len`.
    /// The reads at hash-chain candidates need no bounds check: they index a fixed-size window by
    /// node + 32768. That they read the candidate's bytes relies on the matchfinder's invariant
    /// (below), which holds as the parsers here search and skip the positions of one input, `s`,
    /// in increasing order.
    #[inline(always)]
    fn longest_match<const PROBE_REPEATS: bool, const HAS_ROW: bool>(
        &mut self,
        s: &'a [u8],
        in_next: usize,
        mut best_len: u32,
        max_len: u32,
        nice_len: u32,
        max_search_depth: u32,
    ) -> (u32, u32) {
        let mut depth_remaining = max_search_depth;
        let mut cur_pos = (in_next - self.base) as u32;
        if cur_pos == WINDOW_SIZE {
            self.slide(s);
            cur_pos = 0;
        }
        // The string to match, of max_len bytes.
        let rest = &s[in_next..];
        let cur = &rest[..rest.len().min(MAX_MATCH_LEN as usize)];
        debug_assert!(max_len as usize == cur.len() && nice_len <= max_len);
        let max_len = cur.len() as u32;
        if max_len < 5 {
            cold_path();
            return (best_len, 0);
        }
        let cutoff = (cur_pos as i32 - WINDOW_SIZE as i32) as i16;
        let mf = &mut *self.tab;
        let next = |mf: &Matchfinder, node: i16| mf[NEXT_TAB + (node as usize & WINDOW_MASK)];
        let ip = in_next;
        // The candidates are read from `w`, the SPAN bytes of the input from base - 32768 on, at
        // index node + 32768: in [0, 65535] by the type of a node alone, so a candidate's reads
        // (at most 258 + 4 bytes from it) are in `w` with no check. Matchfinder invariant: every
        // node > cutoff is the position of an earlier input byte that was inserted, in
        // [ip - 32767, ip). Chains only link to older positions: next_tab[p] gets the bucket head
        // from before p was inserted, and the current position is inserted after reading the
        // heads.
        let base = self.base;
        let w = self.win;
        let k = |node: i16| {
            debug_assert!(
                node <= cutoff || (base.wrapping_add_signed(node as isize) < ip && ip - base.wrapping_add_signed(node as isize) <= 32767)
            );
            (node as isize + WINDOW_SIZE as isize) as usize
        };
        // The offset of the best match, 0 for none.
        let mut best_off = 0;

        let hash3 = self.next_hashes[0] & ((1 << HASH3_ORDER) - 1);
        let hash4 = self.next_hashes[1] & ((1 << HASH4_ORDER) - 1);
        let (cur_node3, mut cur_node4) = (mf[HASH3_TAB + hash3], mf[HASH4_TAB + hash4]);
        mf[HASH3_TAB + hash3] = cur_pos as i16;
        mf[HASH4_TAB + hash4] = cur_pos as i16;
        mf[NEXT_TAB + (cur_pos as usize & WINDOW_MASK)] = cur_node4;

        let next_hashseq = load_u32(cur, 1);
        self.next_hashes = [lz_hash(next_hashseq & 0xFFFFFF, HASH3_ORDER), lz_hash(next_hashseq, HASH4_ORDER)];
        let head = load_u32(cur, 0);

        'out: {
            if best_len < 4 {
                // libdeflate exits if cur_node3 is out of the window, else checks for a
                // length-3 match, then exits if cur_node4 is out of the window. Both
                // tests are data-dependent branches that often mispredict, so this does
                // the length-3 check without branching and the two tests in one branch;
                // the result is the same.
                let valid3 = cur_node3 > cutoff;
                if best_len < 3 {
                    // w[0] stands in for an invalid cur_node3: any bytes do.
                    let v = load_u32(w, select_unpredictable(valid3, k(cur_node3), 0));
                    let got3 = valid3 & ((v ^ head) & 0xFFFFFF == 0);
                    best_len = select_unpredictable(got3, 3, best_len);
                    best_off = select_unpredictable(got3, (cur_pos as i32 - cur_node3 as i32) as u32, best_off);
                }
                // One compare for both: !valid3 || cur_node4 <= cutoff.
                if cur_node3.min(cur_node4) <= cutoff {
                    break 'out;
                }
                loop {
                    if load_u32(w, k(cur_node4)) == head {
                        break;
                    }
                    cur_node4 = next(mf, cur_node4);
                    depth_remaining -= 1;
                    if depth_remaining == 0 || cur_node4 <= cutoff {
                        break 'out;
                    }
                }
                best_off = (cur_pos as i32 - cur_node4 as i32) as u32;
                best_len = lz_extend(cur, &w[k(cur_node4)..], 4) as u32;
                if best_len >= nice_len {
                    break 'out;
                }
                cur_node4 = next(mf, cur_node4);
                depth_remaining -= 1;
                if depth_remaining == 0 || cur_node4 <= cutoff {
                    break 'out;
                }
            } else if cur_node4 <= cutoff || best_len >= nice_len {
                break 'out;
            }

            loop {
                // best_len < nice_len <= max_len, so t + 4 = best_len + 1 <= max_len, and t <= 254
                // (the mask changes nothing).
                let t = (best_len as usize - 3) & 0xFF;
                let tail = load_u32(cur, t);
                let p;
                loop {
                    if load_u32(w, k(cur_node4) + t) == tail && load_u32(w, k(cur_node4)) == head {
                        p = cur_node4;
                        break;
                    }
                    cur_node4 = next(mf, cur_node4);
                    depth_remaining -= 1;
                    if depth_remaining == 0 || cur_node4 <= cutoff {
                        break 'out;
                    }
                }
                let len = lz_extend(cur, &w[k(p)..], 4) as u32;
                if len > best_len {
                    best_len = len;
                    best_off = (cur_pos as i32 - p as i32) as u32;
                    if best_len >= nice_len {
                        break 'out;
                    }
                }
                cur_node4 = next(mf, cur_node4);
                depth_remaining -= 1;
                if depth_remaining == 0 || cur_node4 <= cutoff {
                    break 'out;
                }
            }
        }
        let mut offset = best_off;
        // Only replace the ordinary result with a maximal match, preserving its
        // short-match distance/lazy decisions. Literal-only searches need no probe.
        if PROBE_REPEATS
            && best_len >= 4
            && best_len < max_len
            && has_periodic_prefix(cur)
            && let Some(start) = repeated_run_candidate(s, in_next, max_len as usize, self.base, mf)
        {
            best_len = max_len;
            offset = (in_next - start) as u32;
        }
        if HAS_ROW && best_len < max_len && in_next >= self.row {
            // s[in_next - row] is w[cur_pos + 32768 - row]: row is in [1, 32767] when HAS_ROW, and
            // cur_pos < 32768, so the index is in [1, 65535] (the mask changes nothing).
            let r = (cur_pos as usize + WINDOW_SIZE as usize - self.row) & 0xFFFF;
            if load_u32(w, r) == head {
                let len = row_extend(cur, w, r);
                if len > best_len {
                    best_len = len;
                    offset = self.row as u32;
                }
            }
        }
        (best_len, offset)
    }

    /// hc_matchfinder_skip_bytes(): insert `count` positions without searching.
    #[inline(always)]
    fn skip_bytes(&mut self, s: &'a [u8], in_next: usize, count: u32) {
        if count as usize + 5 > s.len() - in_next {
            return;
        }
        let mut cur_pos = (in_next - self.base) as u32;
        let mut rem = count;
        while rem > 0 {
            if cur_pos == WINDOW_SIZE {
                self.slide(s);
                cur_pos = 0;
            }
            let chunk = rem.min(WINDOW_SIZE - cur_pos);
            let (mf, w) = (&mut *self.tab, self.win);
            for pos in cur_pos..cur_pos + chunk {
                // pos < 32768 (the mask changes nothing): its 4 bytes are w[32768 + pos..][..4].
                let p = pos as usize & WINDOW_MASK;
                let seq = u32::from_le_bytes(w[WINDOW_SIZE as usize + p..][..4].try_into().unwrap());
                let (hash3, hash4) = (lz_hash(seq & 0xFFFFFF, HASH3_ORDER), lz_hash(seq, HASH4_ORDER));
                mf[HASH3_TAB + hash3] = pos as i16;
                mf[NEXT_TAB + p] = mf[HASH4_TAB + hash4];
                mf[HASH4_TAB + hash4] = pos as i16;
            }
            cur_pos += chunk;
            rem -= chunk;
        }
        // The next position, in_next + count: count + 5 <= s.len() - in_next.
        let seq = load_u32(s, in_next + count as usize);
        self.next_hashes = [lz_hash(seq & 0xFFFFFF, HASH3_ORDER), lz_hash(seq, HASH4_ORDER)];
    }
}

/************************************ Parser **********************************/

fn choose_min_match_len(num_used_literals: u32, max_search_depth: u32) -> u32 {
    const MIN_LENS: [u8; 80] = [
        9, 9, 9, 9, 9, 9, 8, 8, 7, 7, 6, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
        5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    ];
    let min_len = MIN_LENS.get(num_used_literals as usize).map_or(3, |&x| x as u32);
    // With a low max_search_depth, long matches are hard to find.
    match max_search_depth {
        0..5 => min_len.min(4),
        5..10 => min_len.min(5),
        10..16 => min_len.min(7),
        _ => min_len,
    }
}

fn calculate_min_match_len(data: &[u8], max_search_depth: u32) -> u32 {
    if data.len() < 512 {
        return MIN_MATCH_LEN;
    }
    let mut used = [false; 256];
    for &b in &data[..data.len().min(4096)] {
        used[b as usize] = true;
    }
    choose_min_match_len(used.iter().filter(|&&u| u).count() as u32, max_search_depth)
}

fn recalculate_min_match_len(freqs: &Freqs, max_search_depth: u32) -> u32 {
    let literal_freq: u32 = freqs.litlen[..256].iter().sum();
    let cutoff = literal_freq >> 10;
    choose_min_match_len(freqs.litlen[..256].iter().filter(|&&f| f > cutoff).count() as u32, max_search_depth)
}

#[inline(always)]
fn adjust_max_and_nice_len(max_len: &mut u32, nice_len: &mut u32, remaining: usize) {
    if remaining < MAX_MATCH_LEN as usize {
        cold_path();
        *max_len = remaining as u32;
        *nice_len = (*nice_len).min(*max_len);
    }
}

/// The sequences [`SCRATCH`]'s store is reserved for.
const SEQ_CAPACITY: usize = SEQ_STORE_LENGTH + 1;

/// The bytes of the scratch ([`SCRATCH`]) a thread keeps once it has compressed a chunk: its
/// matchfinder and its sequence store's reserve.
pub(crate) const KEPT_BYTES: usize = std::mem::size_of::<Matchfinder>() + SEQ_CAPACITY * std::mem::size_of::<Sequence>();

/// The padded windows ([`Pads`]) a call holds while it compresses: at most three.
pub(crate) const PAD_BYTES: usize = 3 * SPAN;

/// The bytes a thread holds for deflate while it compresses a chunk: what it keeps
/// ([`KEPT_BYTES`]) and the padded windows of the call ([`PAD_BYTES`]).
#[cfg(test)]
pub(crate) const SCRATCH_BYTES: usize = KEPT_BYTES + PAD_BYTES;

thread_local! {
    /// The matchfinder (256 KiB) and sequence store (up to 400 KiB), kept per thread:
    /// allocating them for every call costs page faults. The sequence store is reserved, not
    /// filled, so only the pages of the sequences a block uses are touched.
    /// The sequences of a block end with the literal run that ends the block
    /// (match length 0).
    static SCRATCH: Cell<Option<(Box<Matchfinder>, Vec<Sequence>)>> = const { Cell::new(None) };
}

/// The scratch matchfinder and sequence store of this thread ([`SCRATCH`]), the matchfinder
/// cleared.
fn scratch() -> (Box<Matchfinder>, Vec<Sequence>) {
    let (mut tab, seqs) = SCRATCH.take().unwrap_or_else(|| {
        let tab = vec![MF_INITVAL; MF_SIZE].into_boxed_slice().try_into().unwrap();
        (tab, Vec::with_capacity(SEQ_CAPACITY))
    });
    tab.fill(MF_INITVAL);
    (tab, seqs)
}

/// The end of the block that starts at `in_block_begin`: at most SOFT_MAX_BLOCK_LENGTH bytes on,
/// unless the rest would make a block shorter than MIN_BLOCK_LENGTH (choose_max_block_end()).
fn max_block_end(in_block_begin: usize, in_end: usize) -> usize {
    if in_end - in_block_begin < SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH { in_end } else { in_block_begin + SOFT_MAX_BLOCK_LENGTH }
}

/// Starts a block: no literals or sequences yet, and no statistics.
fn begin_block(c: &mut Compressor, seqs: &mut Vec<Sequence>) {
    c.litrunlen = 0;
    c.num_seqs = 0;
    seqs.clear();
    c.split_stats = SplitStats::default();
    c.freqs.litlen.fill(0);
    c.freqs.offset.fill(0);
}

/// deflate_compress_greedy(): the longest match at each position, with a length-3 match only
/// within 4096 bytes. `row`: as [`Mf`]'s.
fn compress_greedy<'a, const PROBE_REPEATS: bool, const HAS_ROW: bool>(
    c: &mut Compressor,
    s: &[u8],
    mut w: BitWriter<'a>,
    level: Level,
    row: usize,
) -> BitWriter<'a> {
    let in_end = s.len();
    let mut in_next = 0;
    let mut max_len = MAX_MATCH_LEN;
    let mut nice_len = level.nice_match_length.min(max_len);
    let (mut tab, mut seqs) = scratch();
    let pads = Pads::default();
    let mut mf = Mf::new(&mut tab, s, &pads, row);

    loop {
        let in_block_begin = in_next;
        let in_max_block_end = max_block_end(in_block_begin, in_end);
        begin_block(c, &mut seqs);
        let min_len = calculate_min_match_len(&s[in_next..in_max_block_end], level.max_search_depth);

        loop {
            adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
            // adjust_max_and_nice_len() keeps max_len at min(in_end - in_next, MAX_MATCH_LEN), and
            // nice_len <= max_len.
            let (length, offset) =
                mf.longest_match::<PROBE_REPEATS, HAS_ROW>(s, in_next, min_len - 1, max_len, nice_len, level.max_search_depth);
            if length >= min_len && (length > MIN_MATCH_LEN || offset <= 4096) {
                c.choose_match(length, offset, &mut seqs);
                mf.skip_bytes(s, in_next + 1, length - 1);
                in_next += length as usize;
            } else {
                c.choose_literal(s[in_next]);
                in_next += 1;
            }
            if in_next >= in_max_block_end
                || c.num_seqs >= SEQ_STORE_LENGTH
                || c.split_stats.should_end_block(in_block_begin, in_next, in_end)
            {
                break;
            }
        }
        seqs.push(Sequence { litrunlen_and_length: c.litrunlen, offset: 0, offset_slot: 0 });
        w = c.finish_block(w, &s[in_block_begin..in_next], &seqs, in_next == in_end);
        if in_next == in_end {
            SCRATCH.set(Some((tab, seqs)));
            return w;
        }
    }
}

/// compress_greedy() of levels 1 to 4 with rows, in a function of its own.
#[inline(never)]
fn compress_greedy_rows<'a>(c: &mut Compressor, s: &[u8], w: BitWriter<'a>, level: Level, row: usize) -> BitWriter<'a> {
    compress_greedy::<false, true>(c, s, w, level, row)
}

/// compress_lazy() of level 5 with rows, in a function of its own.
#[inline(never)]
fn compress_lazy_rows<'a>(c: &mut Compressor, s: &[u8], w: BitWriter<'a>, level: Level, row: usize) -> BitWriter<'a> {
    compress_lazy::<false, false, true>(c, s, w, level, row)
}

/// deflate_compress_lazy_generic(): deflate_compress_lazy(), or with `LAZY2 = true`
/// deflate_compress_lazy2(), which looks a second position ahead. `row`: as [`Mf`]'s.
fn compress_lazy<'a, const LAZY2: bool, const PROBE_REPEATS: bool, const HAS_ROW: bool>(
    c: &mut Compressor,
    s: &[u8],
    mut w: BitWriter<'a>,
    level: Level,
    row: usize,
) -> BitWriter<'a> {
    let in_end = s.len();
    let mut in_next = 0;
    let mut max_len = MAX_MATCH_LEN;
    let mut nice_len = level.nice_match_length.min(max_len);
    let depth = level.max_search_depth;
    let (mut tab, mut seqs) = scratch();
    let pads = Pads::default();
    let mut mf = Mf::new(&mut tab, s, &pads, row);

    loop {
        let in_block_begin = in_next;
        let in_max_block_end = max_block_end(in_block_begin, in_end);
        let mut next_recalc_min_len = in_next + (in_end - in_next).min(10000);
        begin_block(c, &mut seqs);
        let mut min_len = calculate_min_match_len(&s[in_next..in_max_block_end], depth);

        loop {
            if in_next >= next_recalc_min_len {
                cold_path();
                min_len = recalculate_min_match_len(&c.freqs, depth);
                next_recalc_min_len += (in_end - next_recalc_min_len).min(in_next - in_block_begin);
            }
            adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
            // adjust_max_and_nice_len() keeps max_len at min(in_end - in_next, MAX_MATCH_LEN), and
            // nice_len <= max_len.
            let (mut cur_len, mut cur_offset) =
                mf.longest_match::<PROBE_REPEATS, HAS_ROW>(s, in_next, min_len - 1, max_len, nice_len, depth);
            if cur_len < min_len || (cur_len == MIN_MATCH_LEN && cur_offset > 8192) {
                c.choose_literal(s[in_next]);
                in_next += 1;
            } else {
                in_next += 1;
                loop {
                    // have_cur_match
                    if cur_len >= nice_len {
                        c.choose_match(cur_len, cur_offset, &mut seqs);
                        mf.skip_bytes(s, in_next, cur_len - 1);
                        in_next += cur_len as usize - 1;
                        break;
                    }
                    adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                    let (next_len, next_offset) =
                        mf.longest_match::<PROBE_REPEATS, HAS_ROW>(s, in_next, cur_len - 1, max_len, nice_len, depth >> 1);
                    in_next += 1;
                    if next_len >= cur_len && 4 * (next_len - cur_len) as i32 + (bsr32(cur_offset) - bsr32(next_offset)) > 2 {
                        c.choose_literal(s[in_next - 2]);
                        cur_len = next_len;
                        cur_offset = next_offset;
                        continue;
                    }
                    if LAZY2 {
                        // A much better match two positions ahead: two literals, then that match.
                        adjust_max_and_nice_len(&mut max_len, &mut nice_len, in_end - in_next);
                        let (next_len, next_offset) =
                            mf.longest_match::<PROBE_REPEATS, HAS_ROW>(s, in_next, cur_len - 1, max_len, nice_len, depth >> 2);
                        in_next += 1;
                        if next_len >= cur_len && 4 * (next_len - cur_len) as i32 + (bsr32(cur_offset) - bsr32(next_offset)) > 6 {
                            c.choose_literal(s[in_next - 3]);
                            c.choose_literal(s[in_next - 2]);
                            cur_len = next_len;
                            cur_offset = next_offset;
                            continue;
                        }
                        c.choose_match(cur_len, cur_offset, &mut seqs);
                        if cur_len > 3 {
                            mf.skip_bytes(s, in_next, cur_len - 3);
                            in_next += cur_len as usize - 3;
                        }
                        break;
                    }
                    c.choose_match(cur_len, cur_offset, &mut seqs);
                    mf.skip_bytes(s, in_next, cur_len - 2);
                    in_next += cur_len as usize - 2;
                    break;
                }
            }
            if in_next >= in_max_block_end
                || c.num_seqs >= SEQ_STORE_LENGTH
                || c.split_stats.should_end_block(in_block_begin, in_next, in_end)
            {
                break;
            }
        }
        seqs.push(Sequence { litrunlen_and_length: c.litrunlen, offset: 0, offset_slot: 0 });
        w = c.finish_block(w, &s[in_block_begin..in_next], &seqs, in_next == in_end);
        if in_next == in_end {
            SCRATCH.set(Some((tab, seqs)));
            return w;
        }
    }
}

/// Zlib-wrapped DEFLATE of `input`, using libdeflate 1.26's parsing and coding.
/// Levels 6–9 add bounded run-boundary probes, so compressed bytes can differ.
/// Reference interoperability validation: GDAL 3.13.3.
/// The default is [`Level::DEFAULT`]; another `level` searches as [`Level`] says.
pub(crate) fn zlib_compress(input: &[u8], level: Level) -> Vec<u8> {
    zlib_compress_rows(input, 0, level)
}

/// zlib-wrapped DEFLATE of `input`, the rows of an image, each `row_len` bytes long (a GeoTIFF
/// chunk's): [`zlib_compress`], where each search also examines the position one row back and
/// takes its match when it is longer than the best of the hash chains (and, at levels 6 to 9, of
/// the periodic-run probe; see [`Mf::longest_match`]). So a tile whose rows repeat the row above,
/// as uniform blocks of a class do, is coded as copies of those rows. With `row_len` 0, or over
/// 32,767 bytes (farther back than the matchfinder reaches), the output is [`zlib_compress`]'s.
pub(crate) fn zlib_compress_rows(input: &[u8], row_len: usize, level: Level) -> Vec<u8> {
    let row = if row_len < WINDOW_SIZE as usize { row_len } else { 0 };
    let n = input.len();
    let passthrough = level.max_passthrough_size();
    // Room for the header, a stored input of up to `passthrough` bytes and the trailer;
    // flush_block() grows it for each block.
    let mut out = vec![0u8; 2 + 5 + passthrough + 4];
    out[..2].copy_from_slice(&level.zlib_header());
    let mut pos = 2;

    if n <= passthrough {
        // deflate_compress_none()
        if n == 0 {
            out[2..7].copy_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
            pos += 5;
        } else {
            out[2] = 1; // BFINAL, stored; n <= 51 fits one block
            out[3..5].copy_from_slice(&(n as u16).to_le_bytes());
            out[5..7].copy_from_slice(&(!(n as u16)).to_le_bytes());
            out[7..7 + n].copy_from_slice(input);
            pos += 5 + n;
        }
    } else {
        let mut c = Compressor {
            litrunlen: 0,
            num_seqs: 0,
            freqs: Freqs { litlen: [0; NUM_LITLEN_SYMS], offset: [0; NUM_OFFSET_SYMS] },
            split_stats: SplitStats::default(),
            codes: Codes { cw: [0; 320], lens: [0; 320] },
            static_codes: cached_static_codes().clone(),
            precode: Precode {
                freqs: [0; 19],
                cw: [0; 19],
                lens: [0; 19],
                items: [0; 320],
                num_litlen_syms: 0,
                num_offset_syms: 0,
                num_explicit_lens: 0,
                num_items: 0,
            },
        };
        let w = BitWriter { out: &mut out, pos, bitbuf: 0, bitcount: 0 };
        let mut w = match (level.parser, level.level >= 6, row != 0) {
            (Parser::Greedy, false, false) => compress_greedy::<false, false>(&mut c, input, w, level, row),
            (Parser::Greedy, false, true) => compress_greedy_rows(&mut c, input, w, level, row),
            (Parser::Greedy, true, false) => compress_greedy::<true, false>(&mut c, input, w, level, row),
            (Parser::Greedy, true, true) => compress_greedy::<true, true>(&mut c, input, w, level, row),
            (Parser::Lazy, false, false) => compress_lazy::<false, false, false>(&mut c, input, w, level, row),
            (Parser::Lazy, false, true) => compress_lazy_rows(&mut c, input, w, level, row),
            (Parser::Lazy, true, false) => compress_lazy::<false, true, false>(&mut c, input, w, level, row),
            (Parser::Lazy, true, true) => compress_lazy::<false, true, true>(&mut c, input, w, level, row),
            (Parser::Lazy2, false, false) => compress_lazy::<true, false, false>(&mut c, input, w, level, row),
            (Parser::Lazy2, false, true) => compress_lazy::<true, false, true>(&mut c, input, w, level, row),
            (Parser::Lazy2, true, false) => compress_lazy::<true, true, false>(&mut c, input, w, level, row),
            (Parser::Lazy2, true, true) => compress_lazy::<true, true, true>(&mut c, input, w, level, row),
        };
        if w.bitcount != 0 {
            w.out[w.pos] = w.bitbuf as u8;
            w.pos += 1;
        }
        pos = w.pos;
    }
    out[pos..pos + 4].copy_from_slice(&zlib_rs::adler32::adler32(1, input).to_be_bytes());
    out.truncate(pos + 4);
    // Callers keep every chunk until the file is assembled: give the slack back.
    out.shrink_to_fit();
    out
}

#[cfg(test)]
mod tests {
    use super::{Level, zlib_compress, zlib_compress_rows};

    /// What a thread keeps once it has compressed ([`super::SCRATCH`]) is [`super::KEPT_BYTES`],
    /// which the GeoTIFF and COG writers' memory checks count for each pool thread that may retain
    /// it (while [`super::PAD_BYTES`] is counted only for threads actively compressing): a change
    /// to the scratch's types or reserve that the constant does not follow fails here.
    #[test]
    fn a_thread_keeps_scratch_bytes_once_it_has_compressed() {
        let _ = zlib_compress(&lcg(1 << 20, 3, 4), Level::DEFAULT);
        let (tab, seqs) = super::SCRATCH.take().expect("the scratch is kept");
        let kept = std::mem::size_of_val(&*tab) + seqs.capacity() * std::mem::size_of::<super::Sequence>();
        assert_eq!(kept, super::KEPT_BYTES);
    }

    /// The output equals libdeflate's at level 6 (`libdeflate_zlib_compress`), given by its length
    /// and CRC-32: text, incompressible bytes (stored blocks), a smooth Int16 tile of 512 KiB (several
    /// blocks) and a 27-byte input, under the passthrough size (one stored block). The expected
    /// values were computed with libdeflate 1.19 (the port follows 1.26, which was compared on
    /// raster tiles outside the suite).
    #[test]
    fn output_matches_libdeflate() {
        let mut v = 0i64;
        let walk: Vec<u8> = lcg(512 * 512, 2, 256)
            .into_iter()
            .flat_map(|s| {
                v += i64::from(s % 7) - 3;
                (v.div_euclid(8) as u16).to_le_bytes()
            })
            .collect();
        let cases: [(&str, Vec<u8>, usize, u32); 4] = [
            ("text", b"The quick brown fox jumps over the lazy dog. ".repeat(3000), 460, 0x8706a878),
            ("random", lcg(70000, 1, 256), 70016, 0x78d8eb6e),
            ("walk", walk, 60719, 0xb685dbf7),
            ("small", b"abcabcabc".repeat(3), 38, 0x5cbab911),
        ];
        for (name, input, len, crc) in cases {
            let z = zlib_compress(&input, Level::DEFAULT);
            assert_eq!((z.len(), zlib_rs::crc32::crc32(0, &z)), (len, crc), "{name}");
        }
    }

    /// Three repeating rows: Terrio 0.7.0 used 18 bytes; allow one byte of encoding variation.
    /// Reference validation of derived TIFF pixels uses GDAL 3.13.3.
    #[test]
    fn repeating_runs_reuse_the_previous_row() {
        let mut row = vec![0u8; 64];
        row.extend([1u8; 64]);
        let input = row.repeat(3);
        let encoded = zlib_compress(&input, Level::DEFAULT);
        let mut decoded = vec![0u8; input.len() + 1];
        let (decoded, status) = zlib_rs::decompress_slice(&mut decoded, &encoded, zlib_rs::InflateConfig::default());
        assert_eq!(status, zlib_rs::ReturnCode::Ok);
        assert_eq!(decoded, input);
        assert!(encoded.len() <= 19, "384-byte repeating rows compressed to {} bytes", encoded.len());
    }

    /// Categorical Byte tiles with repeating rows: the regression patterns from issue #712.
    /// GDAL 3.13.3 independently reads the corresponding TIFFs in the binding comparisons.
    #[test]
    fn periodic_class_tiles_keep_compact_matches_across_windows() {
        for (columns, rows) in [(64, 64), (37, 53), (37, 512)] {
            let input: Vec<u8> = (0..512).flat_map(|y| (0..512).map(move |x| ((x / columns + y / rows) % 10) as u8)).collect();
            for level in (6..=9).map(|value| Level::new(value).unwrap()) {
                let encoded = zlib_compress(&input, level);
                let mut decoded = vec![0u8; input.len() + 1];
                let (decoded, status) = zlib_rs::decompress_slice(&mut decoded, &encoded, zlib_rs::InflateConfig::default());
                assert_eq!(status, zlib_rs::ReturnCode::Ok);
                assert_eq!(decoded, input);
                assert!(encoded.len() <= 2048, "{columns}×{rows} classes at {level:?}: {} bytes", encoded.len());
            }
        }
    }

    /// A periodic row whose width is not a multiple of its period crosses the 32 KiB window.
    /// Reference interoperability validation uses GDAL 3.13.3 on the derived TIFF.
    #[test]
    fn periodic_rows_keep_compact_matches_with_unaligned_boundaries() {
        let row: Vec<u8> = (0..513).map(|x| ((x / 4) % 2) as u8).collect();
        let input = row.repeat(128);
        let encoded = zlib_compress(&input, Level::DEFAULT);
        let mut decoded = vec![0u8; input.len() + 1];
        let (decoded, status) = zlib_rs::decompress_slice(&mut decoded, &encoded, zlib_rs::InflateConfig::default());
        assert_eq!(status, zlib_rs::ReturnCode::Ok);
        assert_eq!(decoded, input);
        assert!(encoded.len() <= 360, "unaligned periodic rows: {} bytes", encoded.len());
    }

    /// Every level decompresses to `data`, within the stored-block bound.
    fn roundtrip(data: &[u8]) {
        for level in (1..=9).map(|l| Level::new(l).unwrap()) {
            let z = zlib_compress(data, level);
            let mut out = vec![0u8; data.len() + 1];
            let (dec, rc) = zlib_rs::decompress_slice(&mut out, &z, zlib_rs::InflateConfig::default());
            assert_eq!(rc, zlib_rs::ReturnCode::Ok, "len {}, {level:?}", data.len());
            assert!(dec == data, "mismatch at len {}, {level:?}", data.len());
            assert!(z.len() <= 6 + 5 * data.len().div_ceil(5000).max(1) + data.len(), "{level:?}");
        }
    }

    fn lcg(n: usize, seed: u64, alphabet: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((x >> 33) as u32 % alphabet) as u8
            })
            .collect()
    }

    #[test]
    fn edge_inputs() {
        roundtrip(&[]);
        roundtrip(&[42]);
        roundtrip(&vec![0u8; 1 << 20]);
        roundtrip(&lcg(1 << 20, 1, 256));
        // Lengths around the passthrough size, MIN_BLOCK_LENGTH, the window,
        // stored-block limit and SOFT_MAX_BLOCK_LENGTH (+ MIN_BLOCK_LENGTH). 65,537 and
        // 65,636 end in the second tail window (`Pads::tail[1]`), by 1 byte and by 100.
        let text = lcg(700_000, 7, 12);
        let rnd = lcg(700_000, 9, 256);
        for n in [
            2, 3, 4, 5, 6, 31, 32, 33, 257, 258, 259, 511, 512, 4999, 5000, 5001, 9999, 10000, 10001, 32767, 32768, 32769, 65535, 65536,
            65537, 65636, 299_999, 300_000, 300_001, 304_999, 305_000, 305_001, 600_000, 610_000,
        ] {
            roundtrip(&text[..n]);
            roundtrip(&rnd[..n]);
        }
        // Alternating compressible / incompressible regions: block splits,
        // stored blocks after non-byte-aligned compressed ones, and back.
        let mut mixed = Vec::new();
        for i in 0..12 {
            let len = 3000 + i * 7919;
            mixed.extend_from_slice(if i % 2 == 0 { &text[..len] } else { &rnd[i * 1000..i * 1000 + len] });
        }
        roundtrip(&mixed);
        let mut runs = Vec::new();
        for i in 0..400_000u32 {
            runs.push((i / 300) as u8);
        }
        roundtrip(&runs);
    }

    /// A 512 x 512 tile, row by row, of the pixels `f(x, y)`, each of `bpp` bytes.
    fn tile(bpp: usize, f: impl Fn(usize, usize) -> Vec<u8>) -> Vec<u8> {
        let mut t = Vec::with_capacity(512 * 512 * bpp);
        for y in 0..512 {
            for x in 0..512 {
                t.extend(f(x, y));
            }
        }
        t
    }

    /// The class of a pixel of a categorical raster: 10 classes in blocks of 37 x 53 pixels.
    fn class(x: usize, y: usize) -> u8 {
        ((x / 37 + y / 53) % 10) as u8
    }

    /// A palette-like tile of 16 classes: each pixel the class of the nearest of 32 sites, blobs
    /// with irregular edges.
    fn palette() -> Vec<u8> {
        let sites: Vec<(i64, i64)> = lcg(64, 5, 256).chunks(2).map(|p| (i64::from(p[0]) * 2, i64::from(p[1]) * 2)).collect();
        tile(1, |x, y| {
            let d = |&(px, py): &(i64, i64)| (x as i64 - px).pow(2) + (y as i64 - py).pow(2);
            vec![(sites.iter().enumerate().min_by_key(|(_, s)| d(s)).unwrap().0 % 16) as u8]
        })
    }

    /// Two equal rows of `row_len` bytes, made of runs of 64 bytes of random values.
    fn two_rows_of_runs(row_len: usize) -> Vec<u8> {
        let values = lcg(row_len / 64 + 1, 9, 256);
        let row: Vec<u8> = (0..row_len).map(|i| values[i / 64]).collect();
        [row.clone(), row].concat()
    }

    /// `z` decompresses to `data`.
    fn decompresses_to(z: &[u8], data: &[u8]) -> bool {
        let mut out = vec![0u8; data.len() + 1];
        let (dec, rc) = zlib_rs::decompress_slice(&mut out, z, zlib_rs::InflateConfig::default());
        rc == zlib_rs::ReturnCode::Ok && dec == data
    }

    /// Tiles of uniform blocks, whose rows repeat the row above, are coded as copies of whole rows
    /// when their rows are given, at every level, with pixels of 1 to 4 bytes (3, RGB, interleaved):
    /// each compresses to at most its bound. At level 5 the hash chains alone give at least twice as
    /// much (3.3 to 6.4 times). At level 6, whose periodic-run probe also finds copies of runs of 1-,
    /// 2- and 4-byte pixels, the rows never give more, and still at most a third of the RGB tile's
    /// bytes without rows and two thirds of the Float32 tile's. The palette-like tile, of blobs with
    /// irregular edges, has a bound too, and at level 6 compresses to 4,671 bytes with its rows, 5,124
    /// without.
    #[test]
    fn rows_that_repeat_the_row_above_are_copied_from_it() {
        let squares = |x: usize, y: usize| ((x / 64 + y / 64) % 10) as u8;
        let rgb = |c: u8| vec![c * 20, c * 7 + 3, 255 - c * 11];
        let cases: [(&str, Vec<u8>, usize, usize); 6] = [
            ("64 x 64 squares", tile(1, |x, y| vec![squares(x, y)]), 512, 1400),
            ("37 x 53 blocks", tile(1, |x, y| vec![class(x, y)]), 512, 1600),
            ("37 x 53 blocks, UInt16", tile(2, |x, y| (u16::from(class(x, y)) * 1000 + 17).to_le_bytes().to_vec()), 1024, 3100),
            ("37 x 53 blocks, RGB", tile(3, |x, y| rgb(class(x, y))), 1536, 4800),
            ("37 x 53 blocks, Float32", tile(4, |x, y| (f32::from(class(x, y)) * 2.5 + 0.1).to_le_bytes().to_vec()), 2048, 6200),
            ("palette-like", palette(), 512, 5800),
        ];
        for (name, input, row_len, bound) in cases {
            for l in 1..=9 {
                let level = Level::new(l).unwrap();
                let (rows, chains) = (zlib_compress_rows(&input, row_len, level), zlib_compress(&input, level));
                assert!(decompresses_to(&rows, &input), "{name}, level {l}");
                assert!(rows.len() <= bound, "{name}, level {l}: {} bytes", rows.len());
                if name == "palette-like" {
                    if l == 6 {
                        assert_eq!((rows.len(), chains.len()), (4671, 5124), "{name}");
                    }
                } else if l == 5 {
                    assert!(chains.len() >= 2 * rows.len(), "{name}: {} < 2 x {}", chains.len(), rows.len());
                } else if l == 6 {
                    let at_least = match name {
                        "37 x 53 blocks, RGB" => 3.0,
                        "37 x 53 blocks, Float32" => 1.5,
                        _ => 1.0,
                    };
                    assert!(chains.len() as f64 >= at_least * rows.len() as f64, "{name}: {} < {at_least} x {}", chains.len(), rows.len());
                }
            }
        }
    }

    /// Where no match one row back is longer than the hash chains' best, the rows change nothing,
    /// at any level: on high-entropy bytes, and on rows each of one value, whose match one byte back
    /// reaches the longest length, 258 bytes.
    #[test]
    fn rows_change_nothing_where_the_chains_find_as_long_a_match() {
        let noise = lcg(512 * 512, 1, 256);
        let stripes = tile(1, |_, y| vec![((y / 37) % 10) as u8]);
        for (name, input) in [("noise", noise), ("rows of one value", stripes), ("zeros", vec![0u8; 512 * 512])] {
            for l in 1..=9 {
                let level = Level::new(l).unwrap();
                assert!(zlib_compress_rows(&input, 512, level) == zlib_compress(&input, level), "{name}, level {l}");
            }
        }
    }

    /// The row back is at most 32,767 bytes back, as far as the matchfinder reaches: two equal rows
    /// of 32,767 bytes compress otherwise with their rows given at levels 1 to 5 (smaller at level
    /// 5), and the same at levels 6 to 9, whose periodic-run probe finds copies as long; rows of
    /// 32,768 bytes, as without rows, at every level.
    #[test]
    fn the_row_back_is_at_most_32767_bytes_back() {
        let (near, far) = (two_rows_of_runs(32767), two_rows_of_runs(32768));
        for l in 1..=9 {
            let level = Level::new(l).unwrap();
            let (rows, chains) = (zlib_compress_rows(&near, 32767, level), zlib_compress(&near, level));
            assert!(decompresses_to(&rows, &near), "32,767, level {l}");
            assert_eq!(rows != chains, l <= 5, "32,767, level {l}");
            if l == 5 {
                assert!(rows.len() < chains.len(), "{} >= {}", rows.len(), chains.len());
            }
            assert!(zlib_compress_rows(&far, 32768, level) == zlib_compress(&far, level), "32,768, level {l}");
        }
    }

    /// Two rows of 4,096 bytes of 64 letters, ending alike in their last 5 bytes, `[200, 201, 202,
    /// 203, 204]`, or in their last 4, each after a byte found nowhere else; the second row holds 680
    /// copies of `[200, 201, 202, 203]`, each followed by letters. The hash chains, searched newest
    /// first, run out of depth on those copies before they reach the first row's end, at every
    /// level (level 9 examines 600 positions). The position one row back is examined while at
    /// least 5 bytes remain: the last 5 bytes are coded as a copy of the first row's, at every level,
    /// and the last 4 as literals, as without rows.
    #[test]
    fn the_row_back_is_examined_while_5_bytes_remain() {
        let key = [200u8, 201, 202, 203, 204];
        for tail in [5, 4] {
            let mut rows = lcg(2 * 4096, 31, 64);
            for i in 0..680 {
                rows[4096 + 6 * i..4096 + 6 * i + 4].copy_from_slice(&key[..4]);
            }
            for (end, before) in [(4096, 250), (8192, 251)] {
                rows[end - tail..end].copy_from_slice(&key[5 - tail..]);
                rows[end - tail - 1] = before;
            }
            for l in 1..=9 {
                let level = Level::new(l).unwrap();
                let (with_rows, without) = (zlib_compress_rows(&rows, 4096, level), zlib_compress(&rows, level));
                assert!(decompresses_to(&with_rows, &rows), "{tail} bytes, level {l}");
                assert_eq!(with_rows != without, tail == 5, "{tail} bytes, level {l}");
            }
        }
    }

    /// A smooth Int16 tile of 512 KiB, as in `output_matches_libdeflate`.
    fn walk() -> Vec<u8> {
        let mut v = 0i64;
        lcg(512 * 512, 2, 256)
            .into_iter()
            .flat_map(|s| {
                v += i64::from(s % 7) - 3;
                (v.div_euclid(8) as u16).to_le_bytes()
            })
            .collect()
    }

    /// Levels 1 to 9, and no others. On an Int16 tile, each gives other bytes than its neighbours,
    /// and a higher level no larger an output; the zlib header gives the level's FLEVEL; and an
    /// input of at most 55 - 4 x level bytes is stored.
    #[test]
    fn each_level_trades_time_for_size() {
        assert_eq!((Level::new(0), Level::new(10)), (None, None));
        assert_eq!(Level::new(6), Some(Level::DEFAULT));
        let walk = walk();
        let outputs: Vec<Vec<u8>> = (1..=9).map(|l| zlib_compress(&walk, Level::new(l).unwrap())).collect();
        let sizes: Vec<usize> = outputs.iter().map(Vec::len).collect();
        for l in 1..9 {
            assert_ne!(outputs[l - 1], outputs[l], "levels {l} and {}", l + 1);
            assert!(sizes[l] <= sizes[l - 1], "level {} larger than level {l}: {sizes:?}", l + 1);
        }
        let headers: Vec<[u8; 2]> = outputs.iter().map(|z| [z[0], z[1]]).collect();
        let (fastest, fast, default, slowest) = ([0x78, 0x01], [0x78, 0x5E], [0x78, 0x9C], [0x78, 0xDA]);
        assert_eq!(headers, [fastest, fast, fast, fast, fast, default, default, slowest, slowest]);
        // A stored input takes 11 bytes more: the zlib header and trailer, and the block's header.
        for l in 1..=9 {
            let stored = |n: usize| zlib_compress(&b"a".repeat(n), Level::new(l).unwrap()).len() == n + 11;
            let at_most = 55 - 4 * l as usize;
            assert!(stored(at_most) && !stored(at_most + 1), "level {l}");
        }
    }

    /// The output of each level, 1 to 9, given by its length and CRC-32: on the Int16 tile; on
    /// 40 bytes, stored up to level 3 and compressed from level 4, as the size under which an
    /// input is stored shrinks with the level; on 300,000 bytes of 12 letters; on 100,000 bytes of
    /// 5 letters, where the minimum match length that a level's search depth allows decides; on
    /// matches of every length from 3 to 258, each with a longer one further back, where the
    /// level's nice match length decides; and on noise with 3-byte strings repeated 6,000 bytes
    /// later, where the greedy parser's 4,096-byte limit for length-3 matches decides (levels 1 to
    /// 4 store it; the lazy parser's limit is 8,192). Level 6 gives the values of
    /// `output_matches_libdeflate`. With rows (`zlib_compress_rows`), each output decompresses to
    /// its input: on the Int16 tile, in rows of 1,024 bytes, where a match one row back is longer
    /// than the hash chains' best now and then; on 64 x 64 squares of 10 values and on the
    /// palette-like tile, where it often is; and on rows of a run of one value then bytes of their
    /// own, where a match one row back is longer at the start of a run and, further in, only as
    /// long as the run's own match, which stays.
    #[test]
    fn each_level_gives_these_outputs() {
        // The length and CRC-32 of the output of levels 1 to 9.
        type Outputs = [(usize, u32); 9];
        // A 300-byte string, then, for each length k from 3 to 258, its first k bytes and the whole
        // string again: there, the nearest match has length k, and the one before it 258.
        let base = lcg(300, 11, 256);
        let mut nice = base.clone();
        for (k, seed) in (3..=258).zip((101..).step_by(2)) {
            nice.extend(lcg(16, seed, 256));
            nice.extend_from_slice(&base[..k]);
            nice.push(!base[k]);
            nice.extend(lcg(16, seed + 1, 256));
            nice.extend_from_slice(&base[..260]);
        }
        // Noise of 256 letters (a minimum match length of 3 at every level), the 3 bytes at every
        // 97th position repeated 6,000 bytes later.
        let mut far = lcg(40_000, 3, 256);
        let n = far.len();
        for i in (0..).step_by(97).take_while(|i| i + 6003 <= n) {
            let three = [far[i], far[i + 1], far[i + 2]];
            far[i + 6000..i + 6003].copy_from_slice(&three);
        }
        // Rows of 512 bytes: 480 bytes of one value, the same for 16 rows, then 32 bytes of their own.
        let own = lcg(512 * 32, 13, 256);
        let run_then_own = tile(1, |x, y| vec![if x < 480 { (y / 16 % 4) as u8 } else { own[y * 32 + x - 480] }]);
        let squares = tile(1, |x, y| vec![((x / 64 + y / 64) % 10) as u8]);
        let cases: [(&str, Vec<u8>, usize, Outputs); 10] = [
            (
                "Int16 tile",
                walk(),
                0,
                [
                    (68469, 0x5e59f553),
                    (65923, 0x0bcfb63e),
                    (63879, 0xeb7a5d27),
                    (62142, 0x4cc90cf4),
                    (61993, 0xf18206cd),
                    (60719, 0xb685dbf7),
                    (59340, 0xe28281a5),
                    (58844, 0x4ccce4f1),
                    (58484, 0xb22b2b14),
                ],
            ),
            (
                "40 bytes",
                b"abcdefghij".repeat(4),
                0,
                [
                    (51, 0xed79f363),
                    (51, 0xab3c1311),
                    (51, 0xab3c1311),
                    (21, 0xbaecab36),
                    (21, 0xbaecab36),
                    (21, 0x2e2b3d80),
                    (21, 0x2e2b3d80),
                    (21, 0x9ff00043),
                    (21, 0x9ff00043),
                ],
            ),
            (
                "12 letters",
                lcg(300_000, 7, 12),
                0,
                [
                    (149967, 0x6749d11b),
                    (141927, 0x9d5633f7),
                    (139619, 0x1ce17eed),
                    (139619, 0x1ce17eed),
                    (139618, 0x3ab80c37),
                    (139618, 0x975f1e70),
                    (139618, 0x975f1e70),
                    (139618, 0x13a5e94b),
                    (139618, 0x13a5e94b),
                ],
            ),
            (
                "5 letters",
                lcg(100_000, 5, 5),
                0,
                [
                    (35163, 0x8fbb55a7),
                    (34203, 0xc14c4b79),
                    (31724, 0x073d02ea),
                    (32204, 0x9cff22f6),
                    (32204, 0xa42790c4),
                    (32042, 0xa40c56ab),
                    (31925, 0x089df2f7),
                    (31925, 0x9d156be3),
                    (31925, 0x9d156be3),
                ],
            ),
            (
                "nice lengths",
                nice,
                0,
                [
                    (10915, 0xd81e36e8),
                    (10937, 0xc3c75cdc),
                    (10934, 0x34238382),
                    (10917, 0xf4305c8a),
                    (10914, 0x9fb22478),
                    (10856, 0x7678b549),
                    (10731, 0x9fc6ef29),
                    (10435, 0x00934499),
                    (10435, 0x00934499),
                ],
            ),
            (
                "3-byte strings 6,000 bytes back",
                far,
                0,
                [
                    (40011, 0xa32dd0db),
                    (40011, 0x8df33568),
                    (40011, 0x8df33568),
                    (40011, 0x8df33568),
                    (39929, 0x5c237e89),
                    (39929, 0x8ac4f6ff),
                    (39929, 0x8ac4f6ff),
                    (39929, 0x5d682a6c),
                    (39929, 0x5d682a6c),
                ],
            ),
            (
                "Int16 tile, rows of 1,024 bytes",
                walk(),
                1024,
                [
                    (68811, 0x9bc15761),
                    (66095, 0x17b7e150),
                    (63932, 0xa5e43197),
                    (62156, 0xfdabf70f),
                    (62205, 0x352df772),
                    (60795, 0x668f994d),
                    (59358, 0x7aecd9ae),
                    (58844, 0x488bb6f4),
                    (58484, 0xb22b2b14),
                ],
            ),
            (
                "64 x 64 squares, rows of 512 bytes",
                squares,
                512,
                [
                    (1287, 0x6478b7c6),
                    (1295, 0xb3ab3d95),
                    (1330, 0x7451e108),
                    (1336, 0xd2d79c22),
                    (1257, 0x262f9659),
                    (1220, 0x5c812e4e),
                    (1211, 0x731e1a2f),
                    (1211, 0x92fc235b),
                    (1211, 0x92fc235b),
                ],
            ),
            (
                "palette-like, rows of 512 bytes",
                palette(),
                512,
                [
                    (5402, 0x3ce5a723),
                    (5421, 0x1f9eed6f),
                    (5589, 0x72c7a17b),
                    (5719, 0xabaff489),
                    (4907, 0x59766daa),
                    (4671, 0xe7c60c56),
                    (4487, 0x7065f2fa),
                    (4398, 0x37baff9a),
                    (4449, 0x074d465a),
                ],
            ),
            (
                "a run, then bytes of their own, rows of 512 bytes",
                run_then_own,
                512,
                [
                    (18310, 0xb61af2c2),
                    (18310, 0x95bf145e),
                    (18312, 0x014c13db),
                    (18317, 0xf0ec6ead),
                    (18249, 0x6045d5e9),
                    (18274, 0xad50cdc3),
                    (18274, 0xad50cdc3),
                    (18274, 0x812271a5),
                    (18274, 0x812271a5),
                ],
            ),
        ];
        for (name, input, row_len, want) in cases {
            let got: Vec<(usize, u32)> = (1..=9)
                .map(|l| {
                    let z = zlib_compress_rows(&input, row_len, Level::new(l).unwrap());
                    assert!(decompresses_to(&z, &input), "{name}, level {l}");
                    (z.len(), zlib_rs::crc32::crc32(0, &z))
                })
                .collect();
            assert_eq!(got, want, "{name}");
        }
    }
}
