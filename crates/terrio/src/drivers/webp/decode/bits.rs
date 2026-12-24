// SPDX-FileCopyrightText: Copyright (c) The image-webp developers
// SPDX-FileCopyrightText: Copyright 2010 Google Inc. All Rights Reserved.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   image-webp 0.2.5:
//     src/lossy/arithmetic_decoder.rs
//   libwebp 1.6.0:
//     src/utils/bit_reader_inl_utils.h

//! VP8's boolean entropy decoder (section 7 of RFC 6386), 56 bits read at a time.

/// `$yes` or `$no`, by a decision of [`Bits`] whose probability of being false is `$prob / 256`.
/// Each goes on from its own copy of what follows the decision, which the processor then starts on
/// before it knows the outcome: written as a function that returns the outcome, the compiler
/// computes both and picks one, and each decision waits for the one before.
macro_rules! decide {
    ($bits:expr, $prob:expr, $yes:expr, $no:expr) => {{
        let split = $bits.split($prob);
        if $bits.above(split) {
            $bits.upper(split);
            $yes
        } else {
            $bits.lower(split);
            $no
        }
    }};
}
pub(super) use decide;

/// A partition's boolean decoder. It reads zeros past the partition's end, which [`Bits::overrun`]
/// tells afterwards.
#[derive(Clone, Copy)]
pub(super) struct Bits<'a> {
    rest: &'a [u8],
    /// The `bits + 8` bits read and not consumed.
    value: u64,
    /// The range, less one, in the highest 8 bits: 127 to 254.
    range: u32,
    /// How many bits are left beyond the 8 a decision compares: more are read below 0.
    bits: i32,
    /// How many zero bits were made up after the partition's end.
    made_up: u32,
}

impl<'a> Bits<'a> {
    /// None for a partition no encoder writes: its number, below the range of 255 at first, cannot
    /// start with a byte of 255.
    pub(super) fn new(partition: &'a [u8]) -> Option<Self> {
        (partition.first() != Some(&255)).then_some(Self { rest: partition, value: 0, range: 254 << 24, bits: -8, made_up: 0 })
    }

    /// Whether bits past the partition's end were consumed.
    pub(super) fn overrun(&self) -> bool {
        i64::from(self.made_up) > i64::from(self.bits) + 8
    }

    #[inline(always)]
    fn load(&mut self) {
        if let Some((bytes, _)) = self.rest.split_first_chunk::<8>() {
            self.value = (self.value << 56) | (u64::from_be_bytes(*bytes) >> 8);
            self.rest = &self.rest[7..];
            self.bits += 56;
        } else {
            *self = self.load_last();
        }
    }

    /// By value, so that the decoder's numbers stay in registers where it is inlined.
    #[cold]
    #[inline(never)]
    fn load_last(mut self) -> Self {
        let byte = match self.rest.split_first() {
            Some((&byte, rest)) => {
                self.rest = rest;
                byte
            }
            None => {
                self.made_up = self.made_up.saturating_add(8);
                0
            }
        };
        self.value = (self.value << 8) | u64::from(byte);
        self.bits += 8;
        self
    }

    /// Where a decision whose probability of being false is `prob / 256` splits the range.
    #[inline(always)]
    pub(super) fn split(&mut self, prob: u8) -> u32 {
        if self.bits < 0 {
            self.load();
        }
        // The range's 24 bits of zeros, and the product over 256.
        ((u64::from(self.range) * u64::from(prob)) >> 32) as u32
    }

    /// Whether the decision that splits the range there is true.
    #[inline(always)]
    pub(super) fn above(&self, split: u32) -> bool {
        (self.value >> self.bits) as u32 > split
    }

    /// Goes on after a true decision.
    #[inline(always)]
    pub(super) fn upper(&mut self, split: u32) {
        self.value -= u64::from(split + 1) << self.bits;
        // The range is above the split. `| 1` shows the compiler that the difference is not 0, for
        // which `leading_zeros` would need a branch without LZCNT.
        self.normalize(((self.range >> 24) - split) | 1, (self.range >> 24) - split);
    }

    /// Goes on after a false decision.
    #[inline(always)]
    pub(super) fn lower(&mut self, split: u32) {
        self.normalize(split + 1, split + 1);
    }

    /// Doubles a range of 1 to 255 until it is 128 or more. `like` has as many leading zeros.
    #[inline(always)]
    fn normalize(&mut self, like: u32, range: u32) {
        let zeros = like.leading_zeros();
        // Moved up by the 24 bits it is kept at too.
        self.range = (range << zeros).wrapping_sub(1 << 24);
        self.bits += 24 - zeros as i32;
    }

    /// A decision whose probability of being false is `prob / 256`. [`decide`] is faster where the
    /// outcome can be guessed.
    #[inline(always)]
    pub(super) fn get(&mut self, prob: u8) -> bool {
        decide!(self, prob, true, false)
    }

    /// `v` or `-v`, by a decision of probability one half.
    #[inline(always)]
    pub(super) fn signed(&mut self, v: i32) -> i32 {
        if self.bits < 0 {
            self.load();
        }
        let split = self.range >> 25;
        // All ones when negative, zero otherwise.
        let mask = (split.wrapping_sub((self.value >> self.bits) as u32) as i32) >> 31;
        self.value -= u64::from((split + 1) & mask as u32) << self.bits;
        self.bits -= 1;
        self.range = self.range.wrapping_add((mask << 24) as u32) | 1 << 24;
        (v ^ mask) - mask
    }

    pub(super) fn flag(&mut self) -> bool {
        self.get(128)
    }

    /// An unsigned number of `n` bits, at most 8.
    pub(super) fn literal(&mut self, n: u32) -> u8 {
        (0..n).fold(0, |v, _| (v << 1) | u8::from(self.flag()))
    }

    /// A number of `n` bits and its sign after a flag telling that it is there; 0 without it.
    pub(super) fn optional_signed(&mut self, n: u32) -> i32 {
        if !self.flag() {
            return 0;
        }
        let v = i32::from(self.literal(n));
        if self.flag() { -v } else { v }
    }
}
