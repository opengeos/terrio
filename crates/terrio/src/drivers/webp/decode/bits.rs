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

/// A partition's boolean decoder. It reads zeros past the partition's end, which [`Bits::overrun`]
/// tells afterwards.
#[derive(Clone, Copy)]
pub(super) struct Bits<'a> {
    rest: &'a [u8],
    /// The `bits + 8` bits read and not consumed.
    value: u64,
    /// The range, less one: 127 to 254.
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
        (partition.first() != Some(&255)).then_some(Self { rest: partition, value: 0, range: 254, bits: -8, made_up: 0 })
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
            self.load_last();
        }
    }

    #[cold]
    #[inline(never)]
    fn load_last(&mut self) {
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
    }

    /// A decision whose probability of being false is `prob / 256`.
    #[inline(always)]
    pub(super) fn get(&mut self, prob: u8) -> bool {
        if self.bits < 0 {
            self.load();
        }
        let split = (self.range * u32::from(prob)) >> 8;
        let taken = (self.value >> self.bits) as u32 > split;
        let range = if taken {
            self.value -= u64::from(split + 1) << self.bits;
            self.range - split
        } else {
            split + 1
        };
        // The range is 1 to 255: back to 128 or more.
        let shift = range.leading_zeros() - 24;
        self.range = (range << shift) - 1;
        self.bits -= shift as i32;
        taken
    }

    /// `v` or `-v`, by a decision of probability one half.
    #[inline(always)]
    pub(super) fn signed(&mut self, v: i32) -> i32 {
        if self.bits < 0 {
            self.load();
        }
        let split = self.range >> 1;
        // All ones when negative, zero otherwise.
        let mask = (split.wrapping_sub((self.value >> self.bits) as u32) as i32) >> 31;
        self.value -= u64::from((split + 1) & mask as u32) << self.bits;
        self.bits -= 1;
        self.range = self.range.wrapping_add(mask as u32) | 1;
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
