// SPDX-FileCopyrightText: lerc-rust contributors
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   lerc-rust (lerc-reader) 0.5.0:
//     lerc-reader/src/lerc1.rs, lerc2.rs (header parsing)

//! TIFF compressions the `tiff` crate does not decode, read as GDAL (libtiff) reads them: LERC
//! (alone, or wrapped in Deflate or Zstandard), JPEG XL (with the `jxl` feature, on by default),
//! LZMA (with `lzma`), and Zstandard in every build (the crate is built without its Zstandard,
//! zstd 0.13), Float16 samples (read as Float32, as GDAL's Float16) and WhiteIsZero ones (as
//! stored) included. And JPEG, decoded as
//! libjpeg decodes it for GDAL ([`crate::jpeg`]), YCbCr converted to RGB. And unsigned samples
//! packed in 9 to 31 bits (GDAL's `NBITS`, as written for Sentinel-2's 15-bit bands), in any of the
//! lossless compressions, read as UInt16 or UInt32 as GDAL reads them; and samples of 1 to 7 bits
//! (bilevel images, GDAL's `NBITS=1`, `2` or `4`), a byte per sample as GDAL's Byte bands hold
//! them, their values as stored (WhiteIsZero ones not inverted, as libtiff leaves them). And
//! pixel-interleaved RGB or CMYK with samples besides the color ones and an alpha (NAIP's
//! near-infrared band, as `gdalwarp` and public COG archives store it), which the crate
//! reads with too few samples per pixel, in any lossless compression or WebP. And WhiteIsZero
//! samples of 8 bits or more uncompressed, LZW, Deflate or PackBits, which the crate inverts (or
//! refuses): read as stored, as under every other compression, as libtiff gives them to GDAL.

use crate::geotiff::ChunkTables;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use tiff::decoder::{ChunkType, Decoder, DecodingResult};
use tiff::tags::Tag;
use tiff::{TiffError, TiffResult};

use crate::dataset::fallible;

/// The TIFF compression codes handled here.
const LERC: u16 = 34887;
const LZMA: u16 = 34925;
const ZSTD: u16 = 50000;
/// JPEG XL, as GDAL first wrote it, then as DNG 1.7 registered it.
const JXL: u16 = 50002;
const JXL_DNG: u16 = 52546;
const WEBP: u16 = 50001;
/// The tag of LERC's parameters: its version and the compression wrapping it.
const LERC_PARAMETERS: u16 = 50674;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    Lerc,
    Jxl,
    Lzma,
    /// Zstandard, with the zstd C library natively with the `libzstd` feature, with `zrip`
    /// otherwise ([`crate::zstandard::frames`]).
    Zstd,
    /// LZW of 8 to 64-bit samples, decoded whole: the `tiff` crate's reader fails on some chunks
    /// it reads row by row (edge tiles narrower than the tile).
    Lzw,
    Jpeg,
    /// WebP decoded with the TIFF sample count, including unspecified fourth bands.
    WebP,
    /// Unsigned samples of 9 to 31 bits (not 16), or of 1 to 7 bits, packed MSB first with each
    /// row starting on a byte, under compression `.0`.
    Packed(u16),
    /// Samples of 1 to 7 bits under a compression only the `tiff` crate decodes (CCITT): the
    /// crate's rows of packed samples, unpacked here.
    CratePacked,
    /// Pixel-interleaved RGB or CMYK with more samples than the `tiff` crate's color type holds
    /// (unspecified extra samples, as `gdalwarp` writes NAIP's near-infrared band), under the
    /// lossless compression `.0`: the crate reads such chunks with the color type's samples, which
    /// scrambles every band.
    Chunky(u16),
    /// Complex samples (`SampleFormat` 5 or 6), which the `tiff` crate does not read, under the
    /// lossless compression `.0`: each sample is read as its real and imaginary parts, two
    /// samples of their type, as libtiff byte-swaps them.
    Complex(u16),
    /// WhiteIsZero samples (`PhotometricInterpretation` 0) of 8 bits or more under the lossless
    /// compression `.0`, which the `tiff` crate inverts (unsigned and floating-point ones, one
    /// sample per pixel) or refuses (the others): read as stored, as libtiff gives them to GDAL.
    WhiteIsZero(u16),
    /// Deflate of little-endian integer and floating-point samples, inflated straight into the
    /// result with [`crate::deflate_decompress`], then its predictor undone: faster than the `tiff`
    /// crate's streaming reader and its predictor.
    Deflate,
}

/// A sample type of the TIFF image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sample {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    /// IEEE half-precision floats, under Zstandard only (`Sample::new` leaves them to the `tiff`
    /// crate).
    F16,
    F32,
    F64,
}

impl Sample {
    /// The sample type of a `SampleFormat` (1 unsigned, 2 signed, 3 float) and bit depth.
    fn new(format: u16, bits: u16) -> Option<Self> {
        Some(match (format, bits) {
            (1 | 4, 8) => Self::U8,
            (1 | 4, 16) => Self::U16,
            (1 | 4, 32) => Self::U32,
            (1 | 4, 64) => Self::U64,
            (2, 8) => Self::I8,
            (2, 16) => Self::I16,
            (2, 32) => Self::I32,
            (2, 64) => Self::I64,
            (3, 32) => Self::F32,
            (3, 64) => Self::F64,
            _ => return None,
        })
    }

    /// The type of the real and imaginary parts of complex samples (`SampleFormat` 5 for
    /// integers, 6 for floats) of a bit depth: GDAL's `CInt16`, `CInt32`, `CFloat32` and
    /// `CFloat64`.
    fn complex_part(format: u16, bits: u16) -> Option<Self> {
        Some(match (format, bits) {
            (5, 32) => Self::I16,
            (5, 64) => Self::I32,
            (6, 64) => Self::F32,
            (6, 128) => Self::F64,
            _ => return None,
        })
    }

    fn size(self) -> usize {
        match self {
            Self::U8 | Self::I8 => 1,
            Self::U16 | Self::I16 | Self::F16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::U64 | Self::I64 | Self::F64 => 8,
        }
    }

    fn is_float(self) -> bool {
        matches!(self, Self::F16 | Self::F32 | Self::F64)
    }
}

/// Decompresses a chunk coded with one of TIFF's lossless compressions, into at most `limit`
/// bytes: a stream that would expand further is cut there (it cannot be a valid chunk), and one
/// that ends short is an error rather than missing pixels.
fn decompress(compression: u16, raw: Vec<u8>, limit: usize) -> TiffResult<Vec<u8>> {
    if compression == 5
        && let Some(out) = lzw_bytes(&raw, limit)
    {
        return Ok(out);
    }
    let mut out = Vec::new();
    match compression {
        1 => out = raw,
        5 => {
            let mut dec = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
            let (mut consumed, mut written) = (0, 0);
            while written < limit {
                // The output grows as it is decoded: a chunk size from the header is not
                // allocated before the stream backs it.
                if written == out.len() {
                    let grown = limit.min(written.max(1 << 16) * 2);
                    fallible::reserve(&mut out, grown - written, "a TIFF chunk")?;
                    out.resize(grown, 0);
                }
                let r = dec.decode_bytes(&raw[consumed..], &mut out[written..]);
                consumed += r.consumed_in;
                written += r.consumed_out;
                match r.status.map_err(|e| invalid(format!("LZW: {e}")))? {
                    weezl::LzwStatus::Done => break,
                    weezl::LzwStatus::NoProgress if r.consumed_in == 0 && r.consumed_out == 0 => break,
                    _ => {}
                }
            }
            out.truncate(written);
        }
        8 | 32946 => out = zlib_bytes(&raw, limit)?,
        #[cfg(feature = "lzma")]
        LZMA => {
            let xz = lzma_rust2::XzReader::new(&raw[..], true);
            xz.take(limit as u64).read_to_end(&mut out).map_err(|e| invalid(format!("LZMA: {e}")))?;
        }
        #[cfg(not(feature = "lzma"))]
        LZMA => return Err(disabled("lzma")),
        ZSTD => out = crate::zstandard::frames(&raw, limit)?,
        32773 => {
            // PackBits: a count byte n, then n + 1 literal bytes (n >= 0) or one byte repeated
            // 1 - n times (n < 0, -128 skipped): at most 64 bytes out per byte in.
            fallible::reserve(&mut out, limit.min(raw.len().saturating_mul(64)), "a TIFF chunk")?;
            let mut i = 0;
            while i < raw.len() && out.len() < limit {
                let n = raw[i] as i8;
                i += 1;
                if n >= 0 {
                    let end = (i + n as usize + 1).min(raw.len());
                    out.extend_from_slice(&raw[i..end]);
                    i = end;
                } else if n != -128 {
                    if let Some(&b) = raw.get(i) {
                        out.extend(std::iter::repeat_n(b, (1 - isize::from(n)) as usize));
                    }
                    i += 1;
                }
            }
        }
        other => return Err(invalid(format!("TIFF compression {other} with packed samples is not supported"))),
    }
    if out.len() < limit {
        return Err(short_chunk(out.len(), limit));
    }
    out.truncate(limit);
    Ok(out)
}

/// The first `limit` bytes of a zlib stream, or fewer when it ends short. A function of its own, as
/// [`lzw_bytes`] is, so that neither takes registers from the other.
#[inline(never)]
fn zlib_bytes(raw: &[u8], limit: usize) -> TiffResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut z = crate::deflate_decompress::Inflater::zlib();
    let (mut read, mut written) = (0, 0);
    loop {
        let (i, o) = z.read(&raw[read..], &mut out, written).map_err(|e| invalid(format!("Deflate: {e}")))?;
        (read, written) = (read + i, written + o);
        if z.is_done() || written == limit {
            break;
        }
        if written < out.len() {
            if i == 0 && o == 0 {
                break;
            }
            continue;
        }
        // The output grows as it is inflated, from four times the stream: a chunk size from the
        // header is not allocated before the stream backs it.
        let grown = limit.min(raw.len().saturating_mul(4).max(1 << 16).max(written.saturating_mul(2)));
        fallible::reserve(&mut out, grown - written, "a TIFF chunk")?;
        out.resize(grown, 0);
    }
    out.truncate(written);
    Ok(out)
}

/// The buffer of a Byte tile of `size` bytes that the read has placed, with that tile's samples, if there is one.
fn spare_bytes(size: usize) -> Option<Vec<u8>> {
    match crate::geotiff::spare_tile(&DecodingResult::U8(Vec::new()), size) {
        Some(DecodingResult::U8(bytes)) => Some(bytes),
        _ => None,
    }
}

/// How many of a chunk's stored bytes are asked for first, when there are twice as many or more.
const FIRST_BYTES: usize = 4 << 20;

/// Reads the next `count` bytes of `r` into the empty `stored`, or those there are, and gives their number.
/// They are asked for at once: `Read::read_to_end` starts with a few, which the file's reader takes through
/// its buffer, with more of the file than asked for.
///
/// The buffer holds `room` bytes, once [`FIRST_BYTES`] of a larger chunk have arrived, and grows past them as
/// bytes arrive: a corrupt byte count allocates no more than about that, or what the file holds. It is not
/// doubled up to `room`: Linux does not move the huge pages of a buffer, and each step would copy it. Nor is
/// more than about twice what the file gives written to: as many bytes again as came are asked for. Its size is
/// a power of two, which the memory of an earlier chunk's fits: buffers of the exact sizes left the allocator
/// 5 MB of holes.
fn read_stored<R: Read>(r: &mut R, stored: &mut Vec<u8>, count: u64, room: usize) -> TiffResult<u64> {
    let count = usize::try_from(count).map_err(|_| TiffError::LimitsExceeded)?;
    let most = count.min(room.max(1));
    let (mut got, mut size) = (0, most);
    // Not a few bytes less than all, which would then be read through the file's buffer.
    if size >= 2 * FIRST_BYTES {
        size = FIRST_BYTES;
    }
    while got < count {
        if got == size {
            size = size.saturating_mul(2);
            if count.saturating_sub(size) < crate::geotiff::LOCAL_READ_BUFFER_BYTES {
                size = count;
            }
        }
        if size > stored.capacity() {
            let capacity = if got == 0 { size } else { size.max(most) };
            let capacity = capacity.checked_next_power_of_two().unwrap_or(capacity);
            fallible::reserve(stored, capacity - stored.len(), "a TIFF chunk")?;
        }
        stored.resize(size, 0);
        match r.read(&mut stored[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    stored.truncate(got);
    Ok(got as u64)
}

/// How many of the `count` stored bytes of a Deflate chunk are read at a time: all of them below four times
/// the file reader's buffer, else equal parts of two to four times it. What a part lacks once that buffer is
/// used up must be as large as the buffer: less is read through it, which takes more from the file than the
/// chunk's bytes.
fn stored_piece(count: u64) -> u64 {
    count.div_ceil((count / (2 * crate::geotiff::LOCAL_READ_BUFFER_BYTES as u64)).max(1))
}

/// The error of chunk `idx` whose file ends before its `count` stored bytes do.
fn cut_chunk(idx: u32, bytes: u64, count: u64) -> TiffError {
    invalid(format!("TIFF chunk {idx}: {bytes} bytes, {count} expected"))
}

/// The error of a chunk that ends before its samples do.
fn short_chunk(bytes: usize, expected: usize) -> TiffError {
    invalid(format!("TIFF chunk decompressed to {bytes} bytes, {expected} expected"))
}

/// The first `limit` bytes of a TIFF LZW stream (codes of 9 to 12 bits, most significant bit
/// first, widened one code early as libtiff writes them), or `None` when the stream gives fewer or
/// does anything unusual (a code past the table, a table filled without a clear): `weezl` then
/// decodes it, and reports what is wrong. Every string is a copy of earlier output, so the table
/// holds where each one starts in the output and its length, and a short one is copied as 16
/// bytes. The output starts with the 256 single bytes, removed at the end, so that a literal is
/// such a copy too: one path for every code (a code for 1.4 bytes on Float32 tiles with the
/// floating-point predictor). A code with no string (a clear, the end, one not added yet) is told
/// by the length loaded with the entry: no test of the code against a clear, the end and the next
/// code added.
///
/// The loop's variables take every register: what it seldom does is in functions of their own ([`last_bits`],
/// [`longer`], [`forget`]), without which some are kept in memory, the bits read among them or not by chance
/// (6 to 9% slower). It takes 18 to 20% less time so on Float32 and UInt16 tiles.
#[inline(never)]
fn lzw_bytes(raw: &[u8], limit: usize) -> Option<Vec<u8>> {
    const CLEAR: usize = LZW_CLEAR;
    const ROOM: usize = LZW_ROOM;
    const EOI: usize = 257;
    // The single bytes, and room for a 16-byte copy of the last.
    const HEAD: usize = 256 + 16;
    // A string's length is in the upper half of its table entry, its start in the lower.
    const LEN: u64 = 1 << 32;
    // The table's offsets are 32-bit: larger chunks are left to `weezl`.
    if limit > u32::MAX as usize - ROOM - HEAD {
        return None;
    }
    let end = HEAD + limit;
    let mut out: Vec<u8> = (0..=255).chain([0; 16]).collect();
    // Each code's string, as its length and start in `out`. Length 0 is no string: a clear, the
    // end, or a code not added yet.
    let mut table = [0u64; 4096];
    for (c, entry) in table.iter_mut().enumerate().take(256) {
        *entry = LEN | c as u64;
    }
    let (mut bits, mut nbits, mut i) = (0u64, 0u32, 0usize);
    // The code width, 64 minus it, the next code added, and the next at which the width grows (the
    // table's end at twelve bits, where only a clear or the end may follow).
    let (mut width, mut shift, mut next, mut grow) = (9u32, 55u32, 258usize, 511usize);
    // The previous string, as a table entry for its place in `out`.
    let mut prev: u64;
    let mut pos = HEAD;
    // The lesser of `end` and what `out` holds less `ROOM`: below it, the output is short of the
    // chunk's end and a string and its 16-byte copy fit in `out`.
    let mut room = 0;
    // The code at the stream's current place; returns `None` from `lzw_bytes` when the stream gives
    // too few bits.
    macro_rules! code {
        () => {{
            if nbits < width {
                if let Some(word) = raw.get(i..i + 8) {
                    // Eight bytes at once, the whole ones counted: the bits past them are the next
                    // bytes' own, ORed again unchanged by the next refill.
                    bits |= u64::from_be_bytes(word.try_into().unwrap()) >> nbits;
                    let whole = (63 - nbits) / 8;
                    (i, nbits) = (i + whole as usize, nbits + whole * 8);
                } else {
                    (bits, nbits, i) = last_bits(raw, bits, nbits, i);
                    if nbits < width {
                        return None;
                    }
                }
            }
            let code = (bits >> shift) as usize;
            (bits, nbits) = (bits << width, nbits - width);
            code
        }};
    }
    // Ends the chunk (breaks to `$chunk`) when `pos` reaches `end`, and otherwise grows `out` when
    // `pos` has reached `room`, so that `pos + ROOM <= out.len()` holds afterwards. The copies below
    // rely on it, unchecked: nothing else grows `pos` before the next call. The output grows as the
    // stream backs it, from eight times the stream (LZW rarely packs more): a chunk size from the
    // header is not allocated up front.
    macro_rules! ensure_room {
        ($chunk:lifetime) => {{
            if pos >= room {
                if pos >= end {
                    break $chunk;
                }
                room = longer(&mut out, pos, end, raw.len())?;
                assert!(room + ROOM <= out.len());
            }
        }};
    }
    // A clear: the codes added are forgotten, and the width goes back to nine bits.
    macro_rules! clear {
        () => {{
            forget(&mut table, next);
            (width, shift, next, grow) = (9, 55, 258, 511);
        }};
    }
    'chunk: loop {
        // At the start and after a clear nothing precedes: the first code is a byte.
        loop {
            ensure_room!('chunk);
            match code!() {
                CLEAR => {}
                EOI => break 'chunk,
                byte if byte < CLEAR => {
                    out[pos] = byte as u8;
                    prev = LEN | pos as u64;
                    pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        loop {
            ensure_room!('chunk);
            let code = code!();
            let entry = table[code & 4095];
            let mut len = (entry >> 32) as usize;
            if len != 0 {
                // `ensure_room!` above kept `pos + ROOM <= out.len()` (a per-code release assertion
                // costs 4 to 10% of the decode). A string is a code's: at most 4096 bytes, as the
                // table has 4096 codes.
                debug_assert!(len + 16 <= ROOM && entry as u32 as usize + len <= pos);
                // SAFETY: each entry's string ends at or before `pos` (a byte of the head, earlier
                // output, or the previous string and the byte after it, written when it was added),
                // and `room` left `ROOM` bytes past `pos`, more than the longest string and a 16-byte
                // copy.
                unsafe { copy_earlier(&mut out, entry as u32 as usize, len, pos) };
            } else if code == next {
                // The previous string and its own first byte.
                let (start, prev_len) = (prev as u32 as usize, (prev >> 32) as usize);
                debug_assert!(prev_len + 16 <= ROOM);
                // SAFETY: the previous string ends at `pos`; the room is as above.
                unsafe { copy_earlier(&mut out, start, prev_len, pos) };
                out[pos + prev_len] = out[start];
                len = prev_len + 1;
            } else if code == CLEAR {
                clear!();
                break;
            } else if code == EOI {
                break 'chunk;
            } else {
                return None;
            }
            // The previous string and the first byte of this one, which follows it in `out`.
            table[next & 4095] = prev + LEN;
            next += 1;
            prev = (len as u64) << 32 | pos as u64;
            pos += len;
            if next == grow {
                if width < 12 {
                    (width, shift) = (width + 1, shift - 1);
                    grow = if width < 12 { (1 << width) - 1 } else { 4096 };
                } else {
                    // The table is full: only a clear or the end can follow.
                    ensure_room!('chunk);
                    match code!() {
                        CLEAR => {
                            clear!();
                            break;
                        }
                        EOI => break 'chunk,
                        _ => return None,
                    }
                }
            }
        }
    }
    (pos >= end).then(|| {
        out.truncate(end);
        out.drain(..HEAD);
        out
    })
}

/// The code of an LZW stream that empties its table.
const LZW_CLEAR: usize = 256;

/// The room [`lzw_bytes`] keeps past the string being written: the longest string (under 4096 bytes) and a
/// 16-byte copy.
const LZW_ROOM: usize = 4096 + 16;

/// Adds the last bytes of `raw`, from the `i`th on, to the `nbits` bits that [`lzw_bytes`] has read in `bits`.
#[cold]
#[inline(never)]
fn last_bits(raw: &[u8], mut bits: u64, mut nbits: u32, mut i: usize) -> (u64, u32, usize) {
    while nbits <= 56 && i < raw.len() {
        bits |= u64::from(raw[i]) << (56 - nbits);
        nbits += 8;
        i += 1;
    }
    (bits, nbits, i)
}

/// Lengthens the output of [`lzw_bytes`], written up to `pos`, for a stream of `packed` bytes and a chunk that
/// ends at `end`, and gives its new `room`; `None` when there is no memory for it.
#[cold]
#[inline(never)]
fn longer(out: &mut Vec<u8>, pos: usize, end: usize, packed: usize) -> Option<usize> {
    let len = (end + LZW_ROOM).min(out.len().saturating_mul(2).max(pos + LZW_ROOM).max(packed.saturating_mul(8)));
    let extra = len - out.len();
    fallible::reserve(out, extra, "a TIFF chunk").ok()?;
    out.resize(len, 0);
    Some((out.len() - LZW_ROOM).min(end))
}

/// Removes the strings of the codes added before `next`.
#[cold]
#[inline(never)]
fn forget(table: &mut [u64; 4096], next: usize) {
    table[LZW_CLEAR + 2..next].fill(0);
}

/// Copies `len` bytes of `out` from `src` to `dst`, past the end of the copied ones. Up to 16
/// bytes are copied as 16, the bytes past `len` to be overwritten.
///
/// # Safety
///
/// `src + len <= dst` and `dst + len.max(16) <= out.len()`.
#[inline(always)]
unsafe fn copy_earlier(out: &mut [u8], src: usize, len: usize, dst: usize) {
    debug_assert!(src + len <= dst && dst + len.max(16) <= out.len());
    let base = out.as_mut_ptr();
    // SAFETY: a short copy reads 16 bytes from `src` (`src + 16 <= dst + 16 <= out.len()`) and
    // writes 16 at `dst`, unaligned; a long one's ranges are within `out` and do not overlap.
    unsafe {
        if len <= 16 {
            let bytes = base.add(src).cast::<[u8; 16]>().read_unaligned();
            base.add(dst).cast::<[u8; 16]>().write_unaligned(bytes);
        } else {
            std::ptr::copy_nonoverlapping(base.add(src), base.add(dst), len);
        }
    }
}

/// A type that packed samples are read as.
trait Unpacked: Copy + Default {
    /// The sample of value `v`, which the type holds.
    fn of(v: u32) -> Self;
}

macro_rules! unpacked {
    ($($t:ty),*) => {$(
        impl Unpacked for $t {
            #[inline(always)]
            fn of(v: u32) -> Self {
                v as Self
            }
        }
    )*};
}
unpacked!(u8, u16, u32);

/// The bytes looked at to unpack eight samples: those of eight samples of 31 bits, and the rest of
/// the eight bytes read at the last of them.
const UNPACKED_FROM: usize = 40;

/// Unpacks samples of `bits` bits (1 to 31), most significant bit first, into rows of `per_row`
/// samples, each starting on a byte of `packed`. Samples past its end are 0.
fn unpack_rows<T: Unpacked>(packed: &[u8], out: &mut [T], per_row: usize, bits: usize) {
    let row_bytes = (per_row * bits).div_ceil(8);
    for (r, out) in out.chunks_mut(per_row).enumerate() {
        let row = packed.get(r * row_bytes..).unwrap_or_default();
        let row = &row[..row_bytes.min(row.len())];
        // Compiled for the usual widths, whose shifts are then constants: twice as fast.
        match bits {
            1 => unpack_bits(row, out),
            2 => unpack_row(row, out, 2),
            4 => unpack_row(row, out, 4),
            10 => unpack_row(row, out, 10),
            12 => unpack_row(row, out, 12),
            14 => unpack_row(row, out, 14),
            _ => unpack_row(row, out, bits),
        }
    }
}

/// Unpacks a row of samples of `bits` bits, eight at a time: they take `bits` whole bytes.
#[inline(always)]
fn unpack_row<T: Unpacked>(row: &[u8], out: &mut [T], bits: usize) {
    let eight = |bytes: &[u8; UNPACKED_FROM], out: &mut [T; 8]| {
        for (k, out) in out.iter_mut().enumerate() {
            let at = k * bits;
            let word = bytes[at / 8..].first_chunk().map_or(0, |b| u64::from_be_bytes(*b));
            *out = T::of((word << (at % 8) >> (64 - bits)) as u32);
        }
    };
    // The last bytes of a row, with zeros past its end.
    let padded = |at: usize| {
        let mut bytes = [0; UNPACKED_FROM];
        let left = row.get(at..).unwrap_or_default();
        let n = left.len().min(UNPACKED_FROM);
        bytes[..n].copy_from_slice(&left[..n]);
        bytes
    };
    let (groups, rest) = out.as_chunks_mut::<8>();
    let end = groups.len() * bits;
    for (g, out) in groups.iter_mut().enumerate() {
        let at = g * bits;
        match row.get(at..).and_then(|r| r.first_chunk()) {
            Some(bytes) => eight(bytes, out),
            None => eight(&padded(at), out),
        }
    }
    if !rest.is_empty() {
        let mut last = [T::default(); 8];
        eight(&padded(end), &mut last);
        rest.copy_from_slice(&last[..rest.len()]);
    }
}

/// The bits of `byte`, the most significant first: each is kept in a byte of its own of a word, then moved to
/// that byte's lowest bit.
#[inline(always)]
fn eight_bits(byte: u8) -> [u8; 8] {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let kept = (u64::from(byte) * ONES) & 0x0102_0408_1020_4080;
    (((kept + 0x7f * ONES) >> 7) & ONES).to_le_bytes()
}

/// [`unpack_row`] for samples of one bit, a byte at a time.
fn unpack_bits<T: Unpacked>(row: &[u8], out: &mut [T]) {
    let eight = |byte: u8| eight_bits(byte).map(|v| T::of(u32::from(v)));
    let mut bytes = row.iter().copied().chain(std::iter::repeat(0));
    let (groups, rest) = out.as_chunks_mut::<8>();
    for (out, byte) in groups.iter_mut().zip(&mut bytes) {
        *out = eight(byte);
    }
    let last = eight(bytes.next().unwrap_or(0));
    rest.copy_from_slice(&last[..rest.len()]);
}

/// The samples of one bit of `n` bytes, 0 past the end of `packed`: for rows of whole bytes. The buffer is not
/// filled with zeros first, which takes as long as this for one bit, but not for wider samples.
fn unpacked_bits(packed: &[u8], n: usize) -> TiffResult<Vec<u8>> {
    let mut out: Vec<[u8; 8]> = Vec::new();
    fallible::reserve(&mut out, n, "a TIFF chunk")?;
    crate::hugepage_alloc::populate(&mut out);
    out.extend(packed.iter().take(n).map(|&byte| eight_bits(byte)));
    out.resize(n, [0; 8]);
    Ok(out.into_flattened())
}

/// Whether Deflate chunks of an image are inflated here ([`Codec::Deflate`]) rather than by the
/// `tiff` crate: a little-endian file on a little-endian host, not YCbCr, samples of a type read
/// here (8- to 64-bit integers, Float32, Float64; not Float16), and no predictor, the
/// horizontal one on integers or the floating-point one on floats. Images matched by an earlier
/// codec arm never reach this choice.
fn inflated_here(little_endian: bool, photometric: Option<u16>, format: u16, bits: u16, predictor: u16) -> bool {
    cfg!(target_endian = "little")
        && little_endian
        && photometric != Some(6) // YCbCr may be subsampled: left to the crate
        && Sample::new(format, bits).is_some_and(|s| match predictor {
            1 => true,
            2 => !s.is_float(),
            3 => s.is_float(),
            _ => false,
        })
}

/// Whether the `tiff` crate reads the pixel-interleaved chunks of an image of `samples` samples
/// with fewer (or more) samples per pixel than the file holds: RGB and CMYK images whose
/// `ExtraSamples` leave samples beyond the color ones and an alpha, or that have more samples than
/// `ExtraSamples` accounts for. The crate's color type counts the color samples and one alpha
/// only, and its reader lays the chunk out with that count (#208).
fn crate_misreads_samples(photometric: Option<u16>, samples: usize, extra: &[u16]) -> bool {
    let colors = match photometric {
        Some(2) => 3,
        Some(5) => 4,
        _ => return false,
    };
    let alpha = matches!(extra.first(), Some(1 | 2));
    let read = match samples.checked_sub(extra.len()) {
        // The crate rejects these images when it opens them.
        None => return false,
        Some(n) if n == colors => colors + usize::from(alpha),
        Some(n) if n == colors + 1 => colors + 1,
        // The crate reports an unsupported color type.
        Some(_) => 0,
    };
    read != samples
}

/// An error with a message, as the `tiff` crate reports I/O errors.
fn invalid(msg: impl Into<String>) -> TiffError {
    TiffError::IoError(std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into()))
}

/// The error of a compression this build leaves out: terrio was built without `feature`.
#[cfg(not(all(feature = "lerc", feature = "lzma", feature = "jxl", feature = "webp")))]
fn disabled(feature: &str) -> TiffError {
    TiffError::IoError(std::io::Error::new(std::io::ErrorKind::Unsupported, format!("built without the `{feature}` feature")))
}

/// How the chunks of one image are decoded when the `tiff` crate cannot do it (alone).
#[derive(Debug, Clone)]
pub(crate) struct ChunkCodec {
    codec: Codec,
    /// The image's chunk offsets and byte counts, shared with the reader of its windows.
    tables: Arc<ChunkTables>,
    tiled: bool,
    /// The tile size, or the image width and the rows per strip.
    chunk: (usize, usize),
    /// The samples of a pixel in one chunk (one when planar).
    spp: usize,
    sample: Sample,
    big_endian: bool,
    predictor: u16,
    /// The bits of a sample in the file.
    bits: u16,
    /// `FillOrder` 2: the bits of each byte are stored least significant first.
    lsb_first: bool,
    /// LERC: the compression wrapping the blobs (0 none, 1 Deflate, 2 Zstandard).
    #[cfg_attr(not(feature = "lerc"), allow(dead_code))]
    lerc_wrapper: u32,
    /// LERC: the last sample is an alpha channel, coded as the blob's mask.
    #[cfg_attr(not(feature = "lerc"), allow(dead_code))]
    lerc_alpha: bool,
    /// JPEG: the tables the chunks share (a JPEG stream without an image).
    jpeg_tables: Vec<u8>,
    /// JPEG: the image is coded in YCbCr, to be converted to RGB.
    ycbcr: bool,
    /// `PhotometricInterpretation` 0 (WhiteIsZero), whose samples the `tiff` crate inverts.
    white_is_zero: bool,
    /// The most bytes a decoded chunk, or a stream decompressed on the way, may take
    /// ([`crate::TiffReadLimits::chunk_bytes`]).
    limit: usize,
}

impl ChunkCodec {
    /// These codecs enter terrio's CPU pool from inside a chunk decode, so a thread limit is spent
    /// by the pool and no chunk decoders run beside it. A JPEG chunk does not: terrio's decoder
    /// runs on whichever thread decodes the chunk (the caller or a decode worker), never on the
    /// pool, and the `jpeg-decoder` fallback of `jpeg::decode_file` is not reached from a TIFF.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn uses_cpu_pool(&self) -> bool {
        matches!(self.codec, Codec::Jxl)
    }

    /// Whether chunks hold samples of fewer bits than their type, unpacked into a buffer of their own.
    pub(crate) fn unpacks(&self) -> bool {
        matches!(self.codec, Codec::Packed(_) | Codec::CratePacked)
    }

    /// The codec for the image the decoder is positioned on, `None` when the `tiff` crate decodes
    /// its chunks itself. A chunk decoding to more than `limit` bytes is refused. `tables` are the
    /// image's chunk tables when the caller has them; without them, they are read here.
    pub(crate) fn new<R: Read + Seek>(dec: &mut Decoder<R>, limit: usize, tables: Option<Arc<ChunkTables>>) -> TiffResult<Option<Self>> {
        let compression = dec.find_tag_unsigned::<u16>(Tag::Compression)?.unwrap_or(1);
        let first = |v: Option<Vec<u16>>, default: u16| v.and_then(|v| v.first().copied()).unwrap_or(default);
        let packed_bits = first(dec.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)?, 1);
        let samples = dec.find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?.unwrap_or(1).max(1) as usize;
        let planar = dec.find_tag_unsigned::<u16>(Tag::PlanarConfiguration)? == Some(2);
        let extra = dec.find_tag_unsigned_vec::<u16>(Tag::ExtraSamples)?.unwrap_or_default();
        let photometric = dec.find_tag_unsigned::<u16>(Tag::PhotometricInterpretation)?;
        let white_is_zero = photometric == Some(0);
        let misread = !planar && crate_misreads_samples(photometric, samples, &extra);
        // Samples of fewer than 8 bits: GDAL reads them as Byte (`GTiffBitmapBand`,
        // `GTiffOddBitsBand`), a sample per byte. The `tiff` crate gives them packed.
        let sub_byte = (1..8).contains(&packed_bits);
        let format = first(dec.find_tag_unsigned_vec::<u16>(Tag::SampleFormat)?, 1);
        // Complex samples, which the crate does not read: in the lossless compressions only.
        let complex = Sample::complex_part(format, packed_bits);
        let predictor = dec.find_tag_unsigned::<u16>(Tag::Predictor)?.unwrap_or(1);
        let little_endian = dec.byte_order() == tiff::tags::ByteOrder::LittleEndian;
        let codec = match compression {
            1 | 5 | 8 | 32946 | 32773 | LZMA | ZSTD if complex.is_some() => Codec::Complex(compression),
            _ if complex.is_some() => {
                return Err(invalid(format!("TIFF compression {compression} with complex samples is not supported")));
            }
            _ if (9..32).contains(&packed_bits) && packed_bits != 16 => Codec::Packed(compression),
            1 | 5 | 8 | 32946 | 32773 | LZMA | ZSTD if sub_byte => Codec::Packed(compression),
            _ if sub_byte => Codec::CratePacked,
            // WhiteIsZero samples, whatever their type, as stored: the crate inverts or refuses them.
            1 | 5 | 8 | 32946 | 32773 if white_is_zero => Codec::WhiteIsZero(compression),
            LERC => Codec::Lerc,
            JXL | JXL_DNG => Codec::Jxl,
            LZMA => Codec::Lzma,
            ZSTD => Codec::Zstd,
            5 => Codec::Lzw,
            7 => Codec::Jpeg,
            WEBP => Codec::WebP,
            1 | 8 | 32946 | 32773 if misread => Codec::Chunky(compression),
            8 | 32946 if inflated_here(little_endian, photometric, format, packed_bits, predictor) => Codec::Deflate,
            _ => return Ok(None),
        };
        let tiled = dec.get_chunk_type() == ChunkType::Tile;
        let tables = match tables {
            Some(tables) => tables,
            None => Arc::new(ChunkTables::read(dec)?),
        };
        let (cw, ch) = dec.chunk_dimensions();
        let bits = packed_bits;
        // A complex sample's real and imaginary parts are two samples of the chunk.
        let spp = if planar { 1 } else { samples } * if complex.is_some() { 2 } else { 1 };
        // JPEG of 8-bit samples: 12-bit JPEG is left to the `tiff` crate.
        if codec == Codec::Jpeg && bits != 8 {
            return Ok(None);
        }
        // LZW of other sample types is left to the `tiff` crate. WhiteIsZero images are decoded
        // here under every compression the crate would decode (`Codec::WhiteIsZero`), and under
        // Zstandard (the crate is built without it): as stored, as libtiff leaves them.
        if matches!(codec, Codec::Lzw | Codec::Chunky(_)) && Sample::new(format, bits).is_none() {
            return Ok(None);
        }
        let sample = match (codec, complex) {
            (Codec::Complex(_), Some(part)) => part,
            // Float16, given as the `tiff` crate gives it (read as Float32, as GDAL's Float16).
            (Codec::Zstd | Codec::WhiteIsZero(_), _) if (format, bits) == (3, 16) => Sample::F16,
            // Whatever the sample format, as GDAL (Byte, the bits as stored).
            (Codec::Packed(_) | Codec::CratePacked, _) if sub_byte => Sample::U8,
            (Codec::Packed(_), _) if format != 1 => {
                return Err(invalid(format!("TIFF samples of {bits} bits (format {format}) are not supported")));
            }
            (Codec::Packed(_), _) => {
                if bits <= 16 {
                    Sample::U16
                } else {
                    Sample::U32
                }
            }
            _ => Sample::new(format, bits).ok_or_else(|| {
                invalid(format!("TIFF compression {compression} with {bits}-bit samples (format {format}) is not supported"))
            })?,
        };
        // libtiff's predictors are those of its codecs that take one: uncompressed and PackBits
        // complex and WhiteIsZero chunks are read as stored, whatever the tag says.
        let predictor = if matches!(codec, Codec::Complex(1 | 32773) | Codec::WhiteIsZero(1 | 32773)) { 1 } else { predictor };
        // libtiff's predictors need 8, 16, 32 or 64-bit samples.
        if matches!(codec, Codec::Packed(_) | Codec::CratePacked) && predictor != 1 {
            return Err(invalid(format!("TIFF predictor {predictor} with {bits}-bit samples is not supported")));
        }
        // Its horizontal predictor adds a complex sample as one word of its whole width (carrying
        // from one part to the other): not read here.
        if matches!(codec, Codec::Complex(_)) && predictor != 1 {
            return Err(invalid(format!("TIFF predictor {predictor} with complex samples is not supported")));
        }
        let lerc_wrapper = match codec {
            Codec::Lerc => dec.find_tag_unsigned_vec::<u32>(Tag::Unknown(LERC_PARAMETERS))?.and_then(|p| p.get(1).copied()).unwrap_or(0),
            _ => 0,
        };
        Ok(Some(Self {
            codec,
            tables,
            tiled,
            chunk: (cw as usize, ch as usize),
            spp,
            sample,
            big_endian: dec.byte_order() == tiff::tags::ByteOrder::BigEndian,
            predictor,
            bits,
            lsb_first: dec.find_tag_unsigned::<u16>(Tag::FillOrder)? == Some(2),
            lerc_wrapper,
            lerc_alpha: !planar && samples > 1 && extra.last() == Some(&2) && sample == Sample::U8,
            jpeg_tables: match codec {
                Codec::Jpeg => dec.find_tag(Tag::JPEGTables)?.map(|v| v.into_u8_vec()).transpose()?.unwrap_or_default(),
                _ => Vec::new(),
            },
            ycbcr: codec == Codec::Jpeg && photometric == Some(6),
            white_is_zero,
            limit,
        }))
    }

    /// The largest decoded sample buffer needed by a chunk, before decoding it. Keep the
    /// configured limit's existing semantics (decoded samples, not codec working precision).
    /// Reference: GDAL 3.13.3; LERC and JPEG XL conversions use Float64 working samples here.
    pub(crate) fn allocation_bytes<R: Read + Seek>(&self, dec: &mut Decoder<R>, idx: u32) -> TiffResult<usize> {
        let (dw, dh) = dec.chunk_data_dimensions(idx);
        let (dw, dh) = (dw as usize, dh as usize);
        if self.codec == Codec::CratePacked {
            let bytes = dec.image_chunk_buffer_layout(idx)?.len.max(self.decoded_size(dw, dh)?);
            return if bytes > self.limit { Err(TiffError::LimitsExceeded) } else { Ok(bytes) };
        }
        let (w, h) = if self.tiled { self.chunk } else { (dw, dh) };
        let decoded = self.decoded_size(w, h)?;
        if decoded > self.limit {
            // Preserve the existing Deflate edge-tile fallback: the crate retains only
            // clipped image data and streams past padding instead of holding the full tile.
            if self.codec == Codec::Deflate && self.decoded_size(dw, dh)? <= self.limit {
                let bytes = dec.image_chunk_buffer_layout(idx)?.len;
                return if bytes > self.limit { Err(TiffError::LimitsExceeded) } else { Ok(bytes) };
            }
            return Err(TiffError::LimitsExceeded);
        }
        let working = if matches!(self.codec, Codec::Lerc | Codec::Jxl) {
            fallible::len(&[w, h, self.spp, size_of::<f64>()], "a TIFF chunk")?
        } else {
            decoded
        };
        Ok(decoded.max(working))
    }

    /// Decodes chunk `idx`, as `Decoder::read_chunk` does: the samples of the chunk's image data,
    /// without padding.
    pub(crate) fn read<R: Read + Seek>(&self, dec: &mut Decoder<R>, idx: u32) -> TiffResult<DecodingResult> {
        if self.codec == Codec::CratePacked {
            return self.read_crate_packed(dec, idx);
        }
        let Some((offset, count)) = self.tables.get(idx as usize) else {
            return Err(invalid(format!("no TIFF chunk {idx}")));
        };
        let (dw, dh) = dec.chunk_data_dimensions(idx);
        let (dw, dh) = (dw as usize, dh as usize);
        // Tiles are coded whole, strips with their own rows.
        let (w, h) = if self.tiled { self.chunk } else { (dw, dh) };
        // Over the limit, the chunk is refused before any of it is read. A Deflate edge tile over
        // it only with its padding is left to the `tiff` crate, as before: the crate keeps the
        // image data only, and skips the padding.
        if self.decoded_size(w, h)? > self.limit {
            if self.codec == Codec::Deflate && self.decoded_size(dw, dh)? <= self.limit {
                return dec.read_chunk(idx);
            }
            return Err(TiffError::LimitsExceeded);
        }
        let r = dec.inner();
        r.seek(SeekFrom::Start(offset))?;
        if self.codec == Codec::Deflate {
            return self.deflate(r, idx, count, (w, h), (dw, dh));
        }
        let mut raw = Vec::new();
        let got = read_stored(r, &mut raw, count, self.decoded_size(w, h)?)?;
        if got != count {
            return Err(cut_chunk(idx, got, count));
        }
        let bytes = match self.codec {
            Codec::Zstd => {
                // Samples of several bytes are decoded in place; those of one are the bytes decoded.
                let samples = if self.sample.size() > 1 { Some(self.samples(w, h)?) } else { self.spare(w, h)? };
                match samples {
                    Some(samples) => return self.zstd(&raw, samples, (w, h), (dw, dh)),
                    None => self.lossless(raw, w, h)?,
                }
            }
            Codec::Lzma | Codec::Lzw | Codec::Chunky(_) | Codec::Complex(_) | Codec::WhiteIsZero(_) => self.lossless(raw, w, h)?,
            Codec::Lerc => {
                let mut res = self.lerc(raw, w, h)?;
                if (dw, dh) == (w, h) {
                    return Ok(res);
                }
                return self.result(res.as_buffer(0).as_bytes(), w, dw, dh);
            }
            Codec::Jxl => self.jxl(&raw, w, h)?,
            Codec::Jpeg => self.jpeg(&raw, w, h)?,
            Codec::WebP => self.webp(&raw, w, h)?,
            Codec::Packed(compression) => {
                let row_bytes = (w * self.spp).checked_mul(usize::from(self.bits)).map(|b| b.div_ceil(8));
                let size = row_bytes.and_then(|r| r.checked_mul(h)).ok_or_else(|| invalid("TIFF chunk too large"))?;
                let mut res = self.unpack(decompress(compression, raw, size)?, w, h)?;
                if (dw, dh) == (w, h) {
                    return Ok(res);
                }
                return self.result(res.as_buffer(0).as_bytes(), w, dw, dh);
            }
            Codec::CratePacked | Codec::Deflate => unreachable!("decoded above"),
        };
        self.result_owned(bytes, w, dw, dh)
    }

    /// Decodes chunk `idx` of samples of 1 to 7 bits under a compression only the `tiff` crate
    /// decodes: the crate gives the chunk's image data, each row starting on a byte, which is
    /// unpacked to a byte per sample. The crate inverts WhiteIsZero samples, which libtiff (and
    /// GDAL) return as stored: they are inverted back.
    fn read_crate_packed<R: Read + Seek>(&self, dec: &mut Decoder<R>, idx: u32) -> TiffResult<DecodingResult> {
        let (dw, dh) = dec.chunk_data_dimensions(idx);
        let (dw, dh) = (dw as usize, dh as usize);
        let layout = dec.image_chunk_buffer_layout(idx)?;
        // Over the limit, packed or unpacked, the chunk is refused before its buffer is allocated.
        if layout.len > self.limit || self.decoded_size(dw, dh)? > self.limit {
            return Err(TiffError::LimitsExceeded);
        }
        let mut packed = fallible::filled_now(layout.len, 0u8, "a TIFF chunk")?;
        dec.read_chunk_bytes(idx, &mut packed)?;
        if self.white_is_zero {
            for b in &mut packed {
                *b = !*b;
            }
        }
        self.unpack(packed, dw, dh)
    }

    /// Inflates Deflate chunk `idx`, the next `count` bytes of `r`, of `h` rows of `w` pixels, straight into
    /// the result, and undoes its horizontal predictor; a chunk with padding (an edge tile) is then cut to its
    /// `dw` x `dh` image data. A stream ending before the chunk's samples is an error, and so is a
    /// wrong Adler-32 right after them; one cut in its trailer after the samples is accepted, as
    /// libtiff 4.5's zlib decoder accepts it (libtiff built with libdeflate, as GDAL 3.8.4's
    /// reference build here, refuses it), and a stream going on past the samples is accepted, its
    /// Adler-32 unchecked, as libtiff's zlib decoder stops once the samples are out.
    fn deflate<R: Read>(
        &self,
        r: &mut R,
        idx: u32,
        count: u64,
        (w, h): (usize, usize),
        (dw, dh): (usize, usize),
    ) -> TiffResult<DecodingResult> {
        let mut res = self.samples(w, h)?;
        // Read on after the output is full, so an Adler-32 right after the samples is checked; a
        // stream cut in its trailer then reads no more and is accepted, as libtiff's zlib decoder
        // accepts it.
        {
            let mut z = crate::deflate_decompress::Inflater::zlib();
            let mut buf = res.as_buffer(0);
            let out = buf.as_bytes_mut();
            let (mut left, mut written, mut full) = (count, 0, false);
            // Inflated as it is read: the threads hold no chunk's stored bytes beside its samples.
            let (mut stored, part) = (Vec::new(), stored_piece(count));
            loop {
                stored.clear();
                let piece = left.min(part);
                let got = read_stored(r, &mut stored, piece, part as usize)?;
                left -= got;
                if got < piece {
                    return Err(cut_chunk(idx, count - left, count));
                }
                let mut used = 0;
                // Past the samples the rest is read only, so that a file cut there is still an error.
                while !full && !z.is_done() {
                    let (i, o) = z.read(&stored[used..], out, written).map_err(|e| invalid(format!("Deflate: {e}")))?;
                    (used, written) = (used + i, written + o);
                    if i == 0 && o == 0 {
                        // The output is full and the stream goes on: the extra data is left. Or these
                        // bytes are used up.
                        full = used < stored.len();
                        break;
                    }
                }
                if left == 0 {
                    break;
                }
            }
            if written < out.len() {
                return Err(invalid(format!("Deflate: chunk of {written} bytes, {} expected", out.len())));
            }
        }
        self.unpredict_samples(&mut res, w)?;
        if (dw, dh) == (w, h) {
            return Ok(res);
        }
        self.result(res.as_buffer(0).as_bytes(), w, dw, dh)
    }

    /// Decodes a Zstandard chunk of `h` rows of `w` pixels straight into `res`, the buffer of its samples, as
    /// [`Self::lossless`] does into bytes, its predictor undone; a chunk with padding (an edge tile)
    /// is then cut to its `dw` x `dh` image data.
    fn zstd(&self, raw: &[u8], mut res: DecodingResult, (w, h): (usize, usize), (dw, dh): (usize, usize)) -> TiffResult<DecodingResult> {
        {
            let mut buf = res.as_buffer(0);
            let out = buf.as_bytes_mut();
            let written = crate::zstandard::frames_into(raw, out)?;
            if written < out.len() {
                return Err(short_chunk(written, out.len()));
            }
            self.native_endian(out);
        }
        self.unpredict_samples(&mut res, w)?;
        if (dw, dh) == (w, h) {
            return Ok(res);
        }
        self.result(res.as_buffer(0).as_bytes(), w, dw, dh)
    }

    /// Whether chunks are decoded into the buffers of tiles that the read has placed ([`Self::spare`] and
    /// [`spare_bytes`]): the other codecs allocate their own, beside which those would only be held.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn reuses_tiles(&self) -> bool {
        match self.codec {
            Codec::Deflate | Codec::Zstd | Codec::Jpeg | Codec::WebP | Codec::Packed(_) | Codec::CratePacked => true,
            Codec::Lerc | Codec::Jxl | Codec::Lzma | Codec::Lzw | Codec::Chunky(_) | Codec::Complex(_) | Codec::WhiteIsZero(_) => false,
        }
    }

    /// The buffer of a tile that the read has placed, for `h` rows of `w` pixels of samples, with that
    /// tile's samples, if there is one.
    fn spare(&self, w: usize, h: usize) -> TiffResult<Option<DecodingResult>> {
        macro_rules! like {
            ($($s:ident),*) => {
                match self.sample {
                    $(Sample::$s => DecodingResult::$s(Vec::new()),)*
                }
            };
        }
        let like = like!(U8, I8, U16, I16, U32, I32, U64, I64, F16, F32, F64);
        Ok(crate::geotiff::spare_tile(&like, self.decoded_size(w, h)?))
    }

    /// A buffer for `h` rows of `w` pixels of samples, all of which the caller is to write: a spare one,
    /// else zeros.
    fn samples(&self, w: usize, h: usize) -> TiffResult<DecodingResult> {
        match self.spare(w, h)? {
            Some(spare) => Ok(spare),
            None => self.zeros(w, h),
        }
    }

    /// A buffer of zeros for `h` rows of `w` pixels of samples.
    fn zeros(&self, w: usize, h: usize) -> TiffResult<DecodingResult> {
        let what = "a TIFF chunk";
        let len = fallible::len(&[w, h, self.spp], what)?;
        macro_rules! zeros {
            ($($s:ident: $z:expr),*) => {
                match self.sample {
                    $(Sample::$s => DecodingResult::$s(fallible::filled_now(len, $z, what)?),)*
                }
            };
        }
        Ok(zeros!(U8: 0, I8: 0, U16: 0, I16: 0, U32: 0, I32: 0, U64: 0, I64: 0, F16: half::f16::ZERO, F32: 0.0, F64: 0.0))
    }

    /// Puts decoded bytes in native-endian order. The floating-point predictor's byte planes give
    /// native-endian samples whatever the file's byte order, as libtiff's.
    fn native_endian(&self, bytes: &mut [u8]) {
        let size = self.sample.size();
        if self.big_endian && size > 1 && self.predictor != 3 {
            for v in bytes.chunks_exact_mut(size) {
                v.reverse();
            }
        }
    }

    /// Undoes a predictor on rows of `w` pixels of native-endian samples.
    fn unpredict_samples(&self, res: &mut DecodingResult, w: usize) -> TiffResult<()> {
        if self.predictor == 2 && w > 0 {
            let (row, spp) = (w * self.spp, self.spp);
            macro_rules! acc {
                ($($s:ident),*) => {
                    match res {
                        $(DecodingResult::$s(v) => {
                            for r in v.chunks_exact_mut(row) {
                                if spp == 1 {
                                    // a running sum: no index, so no bounds check per sample
                                    let mut acc = r[0];
                                    for x in &mut r[1..] {
                                        acc = acc.wrapping_add(*x);
                                        *x = acc;
                                    }
                                } else {
                                    for i in spp..row {
                                        r[i] = r[i].wrapping_add(r[i - spp]);
                                    }
                                }
                            }
                        })*
                        // The bits of floating-point samples, as integers.
                        _ => self.unpredict(res.as_buffer(0).as_bytes_mut(), w)?,
                    }
                };
            }
            acc!(U8, I8, U16, I16, U32, I32, U64, I64);
        } else if self.predictor == 3 {
            self.unpredict(res.as_buffer(0).as_bytes_mut(), w)?;
        }
        Ok(())
    }

    /// The bytes of `h` rows of `w` pixels of decoded samples.
    fn decoded_size(&self, w: usize, h: usize) -> TiffResult<usize> {
        w.checked_mul(h)
            .and_then(|n| n.checked_mul(self.spp))
            .and_then(|n| n.checked_mul(self.sample.size()))
            .ok_or_else(|| invalid("TIFF chunk too large"))
    }

    /// Decodes an LZMA, LZW or other lossless chunk of `h` rows of `w` pixels into native-endian
    /// samples, its predictor undone.
    fn lossless(&self, raw: Vec<u8>, w: usize, h: usize) -> TiffResult<Vec<u8>> {
        let size = self.sample.size();
        let n = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(self.spp))
            .and_then(|n| n.checked_mul(size))
            .ok_or_else(|| invalid("TIFF chunk too large"))?;
        let mut out = if self.codec == Codec::Lzw {
            let out = decompress(5, raw, n)?;
            // A truncated stream is an error, as in libtiff, rather than missing pixels.
            if out.len() < n {
                return Err(invalid(format!("LZW: chunk of {} bytes, {n} expected", out.len())));
            }
            out
        } else {
            // At most the chunk's size, however far the stream would expand.
            let compression = match self.codec {
                Codec::Zstd => ZSTD,
                Codec::Chunky(c) | Codec::Complex(c) | Codec::WhiteIsZero(c) => c,
                _ => LZMA,
            };
            decompress(compression, raw, n)?
        };
        out.resize(n, 0);
        self.native_endian(&mut out);
        self.unpredict(&mut out, w)?;
        Ok(out)
    }

    /// Decodes a WebP chunk of `h` rows of `w` 8-bit pixels of 3 or 4 samples, as the `tiff`
    /// crate's `WebPReader` does (libtiff's `TWebPDecode()`): four samples are RGBA, opaque when
    /// the WebP image has no alpha.
    #[cfg(feature = "webp")]
    fn webp(&self, raw: &[u8], w: usize, h: usize) -> TiffResult<Vec<u8>> {
        use crate::drivers::webp::decode;
        let mut d = image_webp::WebPDecoder::new(std::io::Cursor::new(raw)).map_err(|e| invalid(format!("WebP: {e}")))?;
        let alpha = d.has_alpha();
        if !(self.spp == 4 || (self.spp == 3 && !alpha)) || self.sample != Sample::U8 {
            return Err(invalid("bad sample count for WebP compressed data"));
        }
        let (dw, dh) = d.dimensions();
        if (dw as usize, dh as usize) != (w, h) {
            return Err(invalid(format!("WebP image of {dw}x{dh}, {w}x{h} expected")));
        }
        // The sizes come from the WebP header (checked against the chunk's): allocated fallibly.
        let mut tried_fast = false;
        if self.spp == 4 && !alpha && decode::may_be_opaque(raw) {
            let mut rgba = fallible::filled_now(fallible::len(&[w, h, 4], "a TIFF chunk")?, 0u8, "a TIFF chunk")?;
            if decode::opaque::<4>(raw, &d, &mut rgba) {
                return Ok(rgba);
            }
            tried_fast = true;
        }
        let size = d.output_buffer_size().ok_or_else(|| invalid("WebP image too large"))?;
        let mut data = match spare_bytes(size) {
            Some(mut spare) => {
                spare.fill(0);
                spare
            }
            None => fallible::filled_now(size, 0u8, "a TIFF chunk")?,
        };
        if tried_fast {
            d.read_image(&mut data).map_err(|e| invalid(format!("WebP: {e}")))?;
        } else {
            decode::read_image(raw, &mut d, &mut data).map_err(|e| invalid(format!("WebP: {e}")))?;
        }
        if self.spp == 4 && !alpha {
            let mut rgba = Vec::new();
            fallible::reserve(&mut rgba, fallible::len(&[data.len() / 3, 4], "a TIFF chunk")?, "a TIFF chunk")?;
            rgba.extend(data.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]));
            data = rgba;
        }
        Ok(data)
    }

    #[cfg(not(feature = "webp"))]
    fn webp(&self, _raw: &[u8], _w: usize, _h: usize) -> TiffResult<Vec<u8>> {
        Err(disabled("webp"))
    }

    /// Unpacks `h` rows of `w` pixels of samples of `self.bits` bits, MSB first with each row
    /// starting on a byte (as libtiff packs them; with `FillOrder` 2 each byte's bits are
    /// reversed first), into samples of the output type. Those `packed` does not hold are 0.
    fn unpack(&self, mut packed: Vec<u8>, w: usize, h: usize) -> TiffResult<DecodingResult> {
        let bits = usize::from(self.bits);
        let per_row = w * self.spp;
        if self.lsb_first {
            packed.iter_mut().for_each(|b| *b = b.reverse_bits());
        }
        let spare = self.spare(w, h)?;
        if spare.is_none() && bits == 1 && self.sample == Sample::U8 && per_row > 0 && per_row.is_multiple_of(8) {
            return Ok(DecodingResult::U8(unpacked_bits(&packed, fallible::len(&[h, per_row / 8], "a TIFF chunk")?)?));
        }
        let mut res = match spare {
            Some(spare) => spare,
            None => self.zeros(w, h)?,
        };
        if per_row == 0 {
            return Ok(res);
        }
        match &mut res {
            DecodingResult::U8(out) => unpack_rows(&packed, out, per_row, bits),
            DecodingResult::U16(out) => unpack_rows(&packed, out, per_row, bits),
            DecodingResult::U32(out) => unpack_rows(&packed, out, per_row, bits),
            _ => return Err(invalid(format!("TIFF samples of {bits} bits are not supported"))),
        }
        Ok(res)
    }

    /// Undoes a predictor on native-endian samples, row by row.
    fn unpredict(&self, data: &mut [u8], w: usize) -> std::io::Result<()> {
        unpredict(data, w, self.spp, self.sample.size(), self.predictor)
    }

    /// Bound each LERC header before allowing mask or pixel inspection, and count the blobs.
    /// Layouts follow lerc-reader 0.5's Lerc1/Lerc2 header readers. Their public
    /// inspection APIs can allocate masks, so bounds must precede those calls.
    #[cfg(feature = "lerc")]
    fn lerc_headers(&self, blob: &[u8], w: usize, h: usize) -> TiffResult<usize> {
        let read = |bytes: &[u8], offset: usize| -> TiffResult<u32> {
            let value = bytes
                .get(offset..offset.checked_add(4).ok_or(TiffError::LimitsExceeded)?)
                .ok_or_else(|| invalid("LERC: truncated header"))?;
            let bytes: [u8; 4] = value.try_into().map_err(|_| invalid("LERC: truncated header"))?;
            Ok(u32::from_le_bytes(bytes))
        };
        let expected = w.checked_mul(h).ok_or(TiffError::LimitsExceeded)?;
        let (mut offset, mut channels, mut bytes_total, mut blobs) = (0usize, 0usize, 0usize, 0usize);
        let mut lerc1_mask: Option<Vec<u8>> = None;
        while offset < blob.len() {
            let data = &blob[offset..];
            let (width, height, depth, size, length) = if data.starts_with(b"Lerc2 ") {
                let version = read(data, 6)?;
                if !(1..=6).contains(&version) {
                    return Err(invalid("LERC: unsupported Lerc2 header version"));
                }
                let shift = usize::from(version >= 3) * 4;
                let height = read(data, 10 + shift)? as usize;
                let width = read(data, 14 + shift)? as usize;
                let depth = if version >= 4 { read(data, 18 + shift)? as usize } else { 1 };
                let extra = usize::from(version >= 4) * 4;
                let length = read(data, 26 + shift + extra)? as usize;
                let kind = read(data, 30 + shift + extra)? as i32;
                let size = lerc_core::DataType::from_code(kind).map_err(|e| invalid(format!("LERC: {e}")))?.byte_len();
                lerc1_mask = None;
                (width, height, depth, size, length)
            } else if data.starts_with(b"CntZImage") {
                let height = read(data, 18)? as usize;
                let width = read(data, 22)? as usize;
                // Lerc1 can either include its mask or inherit the preceding
                // band's mask. Let the decoder select the actual boundary below,
                // only after checking this header's dimensions.
                (width, height, 1, 4, 0)
            } else {
                return Err(invalid("LERC: invalid blob header"));
            };
            let pixels = width.checked_mul(height).ok_or(TiffError::LimitsExceeded)?;
            let bytes = pixels.checked_mul(depth).and_then(|n| n.checked_mul(size)).ok_or(TiffError::LimitsExceeded)?;
            bytes_total = bytes_total.checked_add(bytes).ok_or(TiffError::LimitsExceeded)?;
            if bytes_total > self.limit {
                return Err(TiffError::LimitsExceeded);
            }
            channels = channels.checked_add(depth).ok_or(TiffError::LimitsExceeded)?;
            if pixels > expected {
                return Err(invalid(format!("LERC: a {width} x {height} blob for a {w} x {h} chunk")));
            }
            if channels > self.spp || pixels == 0 || depth == 0 {
                return Err(invalid("LERC: blob dimensions or channels exceed the TIFF chunk"));
            }
            let length = if data.starts_with(b"CntZImage") {
                // Legacy inspection can decode pixels to determine the range;
                // use its bounded first-blob decoder to retain the actual mask
                // and follow inline as well as inherited masks without guessing.
                let decoded = match lerc1_mask.as_deref() {
                    Some(mask) => lerc_reader::decode_first_with_mask(data, mask),
                    None => lerc_reader::decode_first(data),
                }
                .map_err(|e| invalid(format!("LERC: {e}")))?;
                lerc1_mask = decoded.mask;
                decoded.info.blob_size
            } else {
                length
            };
            if length == 0 || length > data.len() {
                return Err(invalid("LERC: invalid blob length"));
            }
            offset = offset.checked_add(length).ok_or(TiffError::LimitsExceeded)?;
            blobs += 1;
        }
        if channels != self.spp && !(self.lerc_alpha && channels.checked_add(1) == Some(self.spp)) {
            return Err(invalid("LERC: decoded channel count differs from TIFF"));
        }

        Ok(blobs)
    }

    /// Decodes LERC blobs into the chunk's `w` x `h` samples, as libtiff's LERC codec does: masked
    /// pixels of floating-point images are NaN, a mask coding the alpha channel becomes 0 or 255.
    #[cfg(feature = "lerc")]
    fn lerc(&self, raw: Vec<u8>, w: usize, h: usize) -> TiffResult<DecodingResult> {
        // A blob holds the chunk's samples, at most, with a mask and headers: one inflating past
        // twice that, past every sample as a double with a mask and headers, or past the limit,
        // is not inflated further.
        let decoded = self.decoded_size(w, h)?;
        let most = fallible::len(&[w, h, self.spp.max(1), 9], "a LERC blob")?.saturating_add(1 << 20);
        let cap = decoded.saturating_mul(2).saturating_add(4096 * (self.spp + 1)).min(most);
        let bound = cap.min(self.limit).saturating_add(1);
        // Blobs of `len` bytes, `bound` for a stream going on past it.
        let check = |len: usize| {
            if len > self.limit {
                Err(TiffError::LimitsExceeded)
            } else if len > cap {
                Err(invalid(format!("LERC: blobs of over {cap} bytes for a {w} x {h} chunk")))
            } else {
                Ok(())
            }
        };
        // The stored bytes are dropped once inflated, before the tile is decoded beside them.
        let blob = match self.lerc_wrapper {
            0 => raw,
            1 => {
                let mut out = Vec::new();
                flate2::read::ZlibDecoder::new(&raw[..]).take(bound as u64).read_to_end(&mut out)?;
                drop(raw);
                check(out.len())?;
                out
            }
            // In one pass, into a buffer of the stream's size, rather than read as a stream.
            2 => match zrip::decompress_with_limit(&raw, bound) {
                Ok(out) => {
                    drop(raw);
                    check(out.len()).map(|_| out)?
                }
                // Past `bound`, so past the blob's size or the limit: `check` says which.
                Err(zrip::DecompressError::OutputTooSmall) => {
                    check(bound)?;
                    return Err(TiffError::LimitsExceeded);
                }
                Err(e) => return Err(invalid(format!("LERC: Zstandard: {e}"))),
            },
            other => return Err(invalid(format!("unknown LERC compression wrapper {other}"))),
        };
        // Each blob's size, checked before it is decoded; its checksum is checked once, by the decoder.
        let bands = self.lerc_headers(&blob, w, h)?;
        let lerc_err = |e: lerc_core::Error| invalid(format!("LERC: {e}"));
        let n = w * h;
        // Samples interleaved by pixel, with a validity mask per sample.
        let (mut samples, masks): (Vec<f64>, Vec<Option<Vec<u8>>>) = if bands > 1 {
            // A floating-point image with one blob per sample.
            let count = n.checked_mul(bands).ok_or(TiffError::LimitsExceeded)?;
            count.checked_mul(std::mem::size_of::<f64>()).ok_or(TiffError::LimitsExceeded)?;
            let set = lerc_reader::decode_band_set(&blob).map_err(lerc_err)?;
            let (_, planes, masks) = set.into_parts();
            let planes: Vec<Vec<f64>> = planes.iter().map(pixels_f64).collect();
            let mut out = fallible::filled_now(count, 0.0, "a TIFF chunk")?;
            for (b, p) in planes.iter().enumerate() {
                for (i, v) in p.iter().take(n).enumerate() {
                    out[i * bands + b] = *v;
                }
            }
            (out, masks)
        } else {
            let d = lerc_reader::decode(&blob).map_err(lerc_err)?;
            if matches!(d.info.version, lerc_core::Version::Lerc2(v) if v >= 6) && d.info.remaining_band_count != 0 {
                return Err(invalid("LERC: a single Lerc2 v6 blob declaring further bands"));
            }
            // Every sample, of the image's own type: the result as decoded.
            if d.pixels.len() == n * self.spp {
                match self.lerc_native(d.pixels, d.mask.as_deref()) {
                    Ok(res) => return Ok(res),
                    Err(pixels) => (pixels_f64(&pixels), vec![d.mask]),
                }
            } else {
                (pixels_f64(&d.pixels), vec![d.mask])
            }
        };
        let depth = samples.len() / n.max(1);
        if self.lerc_alpha && depth + 1 == self.spp {
            let mask = masks.first().cloned().flatten();
            let mut out = Vec::new();
            fallible::reserve(&mut out, fallible::len(&[n, self.spp], "a TIFF chunk")?, "a TIFF chunk")?;
            for i in 0..n {
                out.extend_from_slice(&samples[i * depth..(i + 1) * depth]);
                out.push(if mask.as_ref().is_none_or(|m| m[i] != 0) { 255.0 } else { 0.0 });
            }
            samples = out;
        } else if self.sample.is_float() {
            for (b, mask) in masks.iter().enumerate() {
                let Some(mask) = mask else { continue };
                for (i, valid) in mask.iter().enumerate().take(n) {
                    if *valid == 0 {
                        if masks.len() > 1 {
                            samples[i * depth + b] = f64::NAN;
                        } else {
                            samples[i * depth..(i + 1) * depth].fill(f64::NAN);
                        }
                    }
                }
            }
        }
        if samples.len() != n * self.spp {
            return Err(invalid(format!("LERC: {} samples for a {w} x {h} chunk of {} samples per pixel", samples.len(), self.spp)));
        }
        self.result(&self.to_bytes(&samples)?, w, w, h)
    }

    /// A single blob's samples (all of the chunk's) as the result when they are of the image's
    /// type, without a conversion: floating-point ones NaN where the mask says invalid, as through
    /// `f64` (but for signaling NaNs, kept as stored: the bits as decoded; GDAL's behaviour for
    /// them was not compared). Other types are given back.
    #[cfg(feature = "lerc")]
    fn lerc_native(&self, pixels: lerc_core::PixelData, mask: Option<&[u8]>) -> Result<DecodingResult, lerc_core::PixelData> {
        use lerc_core::PixelData as P;
        let spp = self.spp;
        macro_rules! nan {
            ($v:ident, $nan:expr) => {{
                for (valid, px) in mask.unwrap_or(&[]).iter().zip($v.chunks_exact_mut(spp)) {
                    if *valid == 0 {
                        px.fill($nan);
                    }
                }
            }};
        }
        Ok(match (pixels, self.sample) {
            (P::F32(mut v), Sample::F32) => {
                nan!(v, f32::NAN);
                DecodingResult::F32(v)
            }
            (P::F64(mut v), Sample::F64) => {
                nan!(v, f64::NAN);
                DecodingResult::F64(v)
            }
            (P::U8(v), Sample::U8) => DecodingResult::U8(v),
            (P::I8(v), Sample::I8) => DecodingResult::I8(v),
            (P::U16(v), Sample::U16) => DecodingResult::U16(v),
            (P::I16(v), Sample::I16) => DecodingResult::I16(v),
            (P::U32(v), Sample::U32) => DecodingResult::U32(v),
            (P::I32(v), Sample::I32) => DecodingResult::I32(v),
            (p, _) => return Err(p),
        })
    }

    #[cfg(not(feature = "lerc"))]
    fn lerc(&self, _raw: Vec<u8>, _w: usize, _h: usize) -> TiffResult<DecodingResult> {
        Err(disabled("lerc"))
    }

    /// Decodes a JPEG XL codestream into native-endian samples: the colour channels, then the extra
    /// channels, interleaved by pixel, as libtiff's JPEG XL codec does.
    #[cfg(feature = "jxl")]
    fn jxl(&self, raw: &[u8], w: usize, h: usize) -> TiffResult<Vec<u8>> {
        use jxl_oxide::image::BitDepth;
        // On terrio's thread pool: `jxl-oxide` decodes with rayon (see `par`).
        let (image, render) = crate::par::install(|| {
            let image = jxl_oxide::JxlImage::builder().read(raw).map_err(|e| invalid(format!("JPEG XL: {e}")))?;
            // The codestream's size, checked before it is rendered: at most the tile, or the strip.
            let (iw, ih) = (image.width() as usize, image.height() as usize);
            if iw > self.chunk.0.max(w) || ih > self.chunk.1.max(h) {
                return Err(invalid(format!("JPEG XL: a {iw} x {ih} image for a {w} x {h} chunk")));
            }
            if self.decoded_size(iw, ih)? > self.limit {
                return Err(TiffError::LimitsExceeded);
            }
            let render = image.render_frame(0).map_err(|e| invalid(format!("JPEG XL: {e}")))?;
            Ok::<_, tiff::TiffError>((image, render))
        })?;
        let meta = &image.image_header().metadata;
        // Each channel's bit depth: the colour channels', then each extra channel's.
        let planes = render.image_planar();
        let depths: Vec<BitDepth> = std::iter::repeat_n(meta.bit_depth, planes.len().saturating_sub(meta.ec_info.len()))
            .chain(meta.ec_info.iter().map(|e| e.bit_depth))
            .collect();
        if planes.len() != self.spp {
            return Err(invalid(format!("JPEG XL: {} channels, {} expected", planes.len(), self.spp)));
        }
        let n = w * h;
        let mut samples = fallible::filled_now(fallible::len(&[n, self.spp], "a TIFF chunk")?, 0.0f64, "a TIFF chunk")?;
        for (c, (plane, depth)) in planes.iter().zip(depths).enumerate() {
            if plane.width() < w || plane.height() < h {
                return Err(invalid("JPEG XL: channel smaller than the chunk"));
            }
            // Rendered samples: integers nominally from 0 to 1, floating-point values as they are.
            let max = match depth {
                BitDepth::IntegerSample { bits_per_sample } => Some(((1u64 << bits_per_sample.min(63)) - 1) as f64),
                BitDepth::FloatSample { .. } => None,
            };
            let buf = plane.buf();
            for i in 0..n {
                let v = buf[(i / w) * plane.width() + i % w] as f64;
                samples[i * self.spp + c] = match max {
                    Some(max) => (v * max).round().clamp(0.0, max),
                    None => v,
                };
            }
        }
        self.to_bytes(&samples)
    }

    #[cfg(not(feature = "jxl"))]
    fn jxl(&self, _raw: &[u8], _w: usize, _h: usize) -> TiffResult<Vec<u8>> {
        Err(disabled("jxl"))
    }

    /// Decodes a JPEG chunk, its stream completed with the shared tables.
    fn jpeg(&self, raw: &[u8], w: usize, h: usize) -> TiffResult<Vec<u8>> {
        // The tables without their end marker, then the chunk without its start marker.
        let stream = match (self.jpeg_tables.len() >= 4, raw.len() >= 2) {
            (true, true) => [&self.jpeg_tables[..self.jpeg_tables.len() - 2], &raw[2..]].concat(),
            _ => raw.to_vec(),
        };
        // Read SOF metadata before the decoder allocates its component planes.
        let (jw, jh, components) = crate::jpeg::frame_dimensions(&stream).map_err(|e| invalid(format!("JPEG: {e}")))?;
        if self.sample != Sample::U8 || components != self.spp {
            return Err(invalid("JPEG sample layout differs from TIFF"));
        }
        let len = jw.checked_mul(jh).and_then(|n| n.checked_mul(components)).ok_or(TiffError::LimitsExceeded)?;
        if len > self.limit {
            return Err(TiffError::LimitsExceeded);
        }
        let color = if self.ycbcr { crate::jpeg::Color::Rgb } else { crate::jpeg::Color::Raw };
        let image = crate::jpeg::decode_into(&stream, color, spare_bytes).map_err(|e| {
            if crate::jpeg::is_resource_refusal(&e) {
                TiffError::IoError(std::io::Error::new(std::io::ErrorKind::OutOfMemory, format!("JPEG: {e}")))
            } else {
                invalid(format!("JPEG: {e}"))
            }
        })?;
        let (jw, jh, spp, pixels) = (image.width, image.height, image.components, image.data);
        if spp != self.spp || jw < w || jh < h {
            return Err(invalid(format!("JPEG: a {jw} x {jh} image of {spp} components for a {w} x {h} chunk of {} samples", self.spp)));
        }
        // A JPEG as wide as the chunk (the usual case) is the chunk, past its last row.
        if jw == w {
            let mut pixels = pixels;
            pixels.truncate(h * w * spp);
            // A JPEG taller than its chunk: the block cache weighs chunks by their capacity.
            if pixels.capacity() > pixels.len() {
                pixels.shrink_to_fit();
            }
            return Ok(pixels);
        }
        let mut out = Vec::new();
        fallible::reserve(&mut out, fallible::len(&[h, w, spp], "a TIFF chunk")?, "a TIFF chunk")?;
        for row in pixels.chunks_exact(jw * spp).take(h) {
            out.extend_from_slice(&row[..w * spp]);
        }
        Ok(out)
    }

    /// Native-endian bytes of samples of the image's type.
    fn to_bytes(&self, samples: &[f64]) -> TiffResult<Vec<u8>> {
        let mut out = Vec::new();
        fallible::reserve(&mut out, fallible::len(&[samples.len(), self.sample.size()], "a TIFF chunk")?, "a TIFF chunk")?;
        for &v in samples {
            match self.sample {
                Sample::U8 => out.push(v as u8),
                Sample::I8 => out.extend((v as i8).to_ne_bytes()),
                Sample::U16 => out.extend((v as u16).to_ne_bytes()),
                Sample::I16 => out.extend((v as i16).to_ne_bytes()),
                Sample::U32 => out.extend((v as u32).to_ne_bytes()),
                Sample::I32 => out.extend((v as i32).to_ne_bytes()),
                Sample::U64 => out.extend((v as u64).to_ne_bytes()),
                Sample::I64 => out.extend((v as i64).to_ne_bytes()),
                Sample::F16 => out.extend(half::f16::from_f64(v).to_ne_bytes()),
                Sample::F32 => out.extend((v as f32).to_ne_bytes()),
                Sample::F64 => out.extend(v.to_ne_bytes()),
            }
        }
        Ok(out)
    }

    /// [`ChunkCodec::result`] of decoded bytes the result can take: Byte samples of rows as wide
    /// as the chunk's image data are its first rows, without a copy.
    fn result_owned(&self, mut bytes: Vec<u8>, w: usize, dw: usize, dh: usize) -> TiffResult<DecodingResult> {
        if self.sample != Sample::U8 || w != dw {
            return self.result(&bytes, w, dw, dh);
        }
        let what = "a TIFF chunk";
        let row = dw * self.spp;
        let total = fallible::len(&[dh, row], what)?;
        // The rows the bytes hold whole, then zeros, as `result` gives them.
        let whole = bytes.len().checked_div(row).map_or(0, |n| n * row);
        bytes.truncate(whole.min(total));
        let missing = total - bytes.len();
        fallible::reserve(&mut bytes, missing, what)?;
        bytes.resize(total, 0);
        // The block cache weighs chunks by their capacity.
        if bytes.capacity() > total {
            bytes.shrink_to_fit();
        }
        Ok(DecodingResult::U8(bytes))
    }

    /// The `dw` x `dh` image data of a chunk decoded `w` samples wide, typed in one pass over
    /// `bytes`: rows past their end are left out, and zeros fill the rest.
    fn result(&self, bytes: &[u8], w: usize, dw: usize, dh: usize) -> TiffResult<DecodingResult> {
        let size = self.sample.size();
        let (row, keep) = (w * self.spp * size, dw * self.spp * size);
        let what = "a TIFF chunk";
        let total = fallible::len(&[dh, keep], what)? / size;
        let rows = (0..dh).map(|r| bytes.get(r * row..r * row + keep).unwrap_or(&[]));
        macro_rules! typed {
            ($variant:ident, $t:ty) => {{
                let mut typed: Vec<$t> = Vec::new();
                fallible::reserve(&mut typed, total, what)?;
                for r in rows {
                    typed.extend(r.chunks_exact(size).map(|c| <$t>::from_ne_bytes(c.try_into().unwrap())));
                }
                typed.resize(total, <$t>::default());
                DecodingResult::$variant(typed)
            }};
        }
        Ok(match self.sample {
            Sample::U8 => {
                let mut data = Vec::new();
                fallible::reserve(&mut data, total, what)?;
                rows.for_each(|r| data.extend_from_slice(r));
                data.resize(total, 0);
                DecodingResult::U8(data)
            }
            Sample::I8 => typed!(I8, i8),
            Sample::U16 => typed!(U16, u16),
            Sample::I16 => typed!(I16, i16),
            Sample::U32 => typed!(U32, u32),
            Sample::I32 => typed!(I32, i32),
            Sample::U64 => typed!(U64, u64),
            Sample::I64 => typed!(I64, i64),
            Sample::F16 => typed!(F16, half::f16),
            Sample::F32 => typed!(F32, f32),
            Sample::F64 => typed!(F64, f64),
        })
    }
}

/// The `wc` samples of `N` bytes of a row under the floating-point predictor, from `planes`, the
/// row as stored (its byte planes, differenced along the row), into `out`. A byte's value is the
/// sum of the row's bytes up to it: each plane's sums run as a chain of their own, from the sum of
/// the planes before it, rather than one chain along the row, and each sample is written as its
/// bytes are summed: 1.3 to 1.9 times as fast on 512 x 512 Float32 tiles, 2.2 times on Float64.
#[inline(always)]
fn float_planes<const N: usize>(planes: &[u8], out: &mut [u8], wc: usize) {
    let planes: [&[u8]; N] = std::array::from_fn(|b| &planes[b * wc..(b + 1) * wc]);
    let mut sums = [0u8; N];
    let mut before = 0u8;
    for (sum, plane) in sums.iter_mut().zip(planes) {
        *sum = before;
        before = plane.iter().fold(before, |a, &x| a.wrapping_add(x));
    }
    for (v, out) in out.as_chunks_mut::<N>().0.iter_mut().enumerate() {
        for (sum, plane) in sums.iter_mut().zip(planes) {
            *sum = sum.wrapping_add(plane[v]);
        }
        // Most significant first, so big-endian, in native-endian order.
        *out = sums;
        if cfg!(target_endian = "little") {
            out.reverse();
        }
    }
}

/// [`float_planes`] of samples of 4 bytes, with SSE2 where there is: twice as fast.
fn float32_planes(planes: &[u8], out: &mut [u8], wc: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of x86-64.
        unsafe { float32_planes_sse2(planes, out, wc) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    float_planes::<4>(planes, out, wc);
}

/// [`float_planes`] of samples of 4 bytes, 16 samples at a time: the sums of 16 bytes in four steps, each
/// adding those of the 1, 2, 4 and 8 bytes before, then the planes interleaved.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
fn float32_planes_sse2(planes: &[u8], out: &mut [u8], wc: usize) {
    use std::arch::x86_64::*;
    let planes: [&[u8]; 4] = std::array::from_fn(|b| &planes[b * wc..(b + 1) * wc]);
    let (mut sums, mut before) = ([0u8; 4], 0u8);
    for (sum, plane) in sums.iter_mut().zip(planes) {
        *sum = before;
        before = plane.iter().fold(before, |a, &x| a.wrapping_add(x));
    }
    let whole = wc / 16 * 16;
    let (blocks, rest) = out[..4 * wc].split_at_mut(4 * whole);
    // The last sum of each plane, in every byte.
    let mut carry = [_mm_setzero_si128(); 4];
    for (carry, sum) in carry.iter_mut().zip(sums) {
        *carry = _mm_set1_epi8(sum as i8);
    }
    for (block, at) in blocks.as_chunks_mut::<64>().0.iter_mut().zip((0..).step_by(16)) {
        let mut v = [_mm_setzero_si128(); 4];
        for ((v, carry), plane) in v.iter_mut().zip(&mut carry).zip(planes) {
            let (lo, hi) = plane[at..at + 16].split_at(8);
            let [lo, hi] = [lo, hi].map(|half| i64::from_le_bytes(half.try_into().unwrap()));
            let x = _mm_set_epi64x(hi, lo);
            let x = _mm_add_epi8(x, _mm_slli_si128::<1>(x));
            let x = _mm_add_epi8(x, _mm_slli_si128::<2>(x));
            let x = _mm_add_epi8(x, _mm_slli_si128::<4>(x));
            let x = _mm_add_epi8(x, _mm_slli_si128::<8>(x));
            *v = _mm_add_epi8(x, *carry);
            let last = _mm_shufflehi_epi16::<0xff>(_mm_unpackhi_epi8(*v, *v));
            *carry = _mm_unpackhi_epi64(last, last);
        }
        // Least significant byte first.
        let [d, c, b, a] = v;
        let (ab, ab16) = (_mm_unpacklo_epi8(a, b), _mm_unpackhi_epi8(a, b));
        let (cd, cd16) = (_mm_unpacklo_epi8(c, d), _mm_unpackhi_epi8(c, d));
        let samples =
            [_mm_unpacklo_epi16(ab, cd), _mm_unpackhi_epi16(ab, cd), _mm_unpacklo_epi16(ab16, cd16), _mm_unpackhi_epi16(ab16, cd16)];
        for (out, x) in block.as_chunks_mut::<16>().0.iter_mut().zip(samples) {
            out[..8].copy_from_slice(&_mm_cvtsi128_si64(x).to_le_bytes());
            out[8..].copy_from_slice(&_mm_cvtsi128_si64(_mm_unpackhi_epi64(x, x)).to_le_bytes());
        }
    }
    let mut sums = carry.map(|carry| _mm_cvtsi128_si32(carry) as u8);
    for (v, out) in (whole..wc).zip(rest.as_chunks_mut::<4>().0) {
        for (sum, plane) in sums.iter_mut().zip(planes) {
            *sum = sum.wrapping_add(plane[v]);
        }
        *out = sums;
        out.reverse();
    }
}

/// Undoes a predictor on rows of `w` pixels of `spp` samples of `size` bytes, native-endian:
/// horizontal differencing (2) or the floating-point predictor (3), whose byte planes give
/// native-endian samples whatever the file's byte order, through a row of its own, allocated
/// fallibly. Other predictors leave `data` as it is.
pub(crate) fn unpredict(data: &mut [u8], w: usize, spp: usize, size: usize, predictor: u16) -> std::io::Result<()> {
    let row = w * spp * size;
    if row == 0 {
        return Ok(());
    }
    match predictor {
        2 => {
            for r in data.chunks_exact_mut(row) {
                macro_rules! acc {
                    ($t:ty) => {{
                        for i in spp..w * spp {
                            let (a, b) = (i * size, (i - spp) * size);
                            let prev = <$t>::from_ne_bytes(r[b..b + size].try_into().unwrap());
                            let cur = <$t>::from_ne_bytes(r[a..a + size].try_into().unwrap());
                            r[a..a + size].copy_from_slice(&cur.wrapping_add(prev).to_ne_bytes());
                        }
                    }};
                }
                match size {
                    1 => acc!(u8),
                    2 => acc!(u16),
                    4 => acc!(u32),
                    _ => acc!(u64),
                }
            }
        }
        3 => {
            // Byte planes, most significant first, differenced along the row.
            let wc = w * spp;
            let mut tmp = fallible::filled_now(row, 0u8, "a TIFF row of the floating-point predictor")?;
            for r in data.chunks_exact_mut(row) {
                // A sample a pixel: each plane's sums as a chain of its own, from a copy of the row.
                if spp == 1 && matches!(size, 2 | 4 | 8) {
                    tmp.copy_from_slice(r);
                    match size {
                        2 => float_planes::<2>(&tmp, r, wc),
                        4 => float32_planes(&tmp, r, wc),
                        _ => float_planes::<8>(&tmp, r, wc),
                    }
                    continue;
                }
                // The sums along the row, into `tmp`.
                if spp == 1 {
                    let mut sum = 0u8;
                    for (t, &x) in tmp.iter_mut().zip(r.iter()) {
                        sum = sum.wrapping_add(x);
                        *t = sum;
                    }
                } else {
                    tmp[..spp].copy_from_slice(&r[..spp]);
                    for i in spp..row {
                        tmp[i] = r[i].wrapping_add(tmp[i - spp]);
                    }
                }
                // Each sample from its bytes, one in each plane: most significant first, so
                // big-endian, in native-endian order.
                macro_rules! join {
                    ($n:literal, $t:ty) => {{
                        let planes: [&[u8]; $n] = std::array::from_fn(|b| &tmp[b * wc..(b + 1) * wc]);
                        for (v, out) in r.as_chunks_mut::<$n>().0.iter_mut().enumerate() {
                            *out = <$t>::from_be_bytes(std::array::from_fn(|b| planes[b][v])).to_ne_bytes();
                        }
                    }};
                }
                match size {
                    2 => join!(2, u16),
                    4 => join!(4, u32),
                    8 => join!(8, u64),
                    _ => {
                        for v in 0..wc {
                            let mut be = [0u8; 8];
                            for (b, byte) in be[..size].iter_mut().enumerate() {
                                *byte = tmp[b * wc + v];
                            }
                            let out = &mut r[v * size..(v + 1) * size];
                            out.copy_from_slice(&be[..size]);
                            if cfg!(target_endian = "little") {
                                out.reverse();
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// LERC samples as `f64`, which holds every type LERC codes exactly.
#[cfg(feature = "lerc")]
fn pixels_f64(p: &lerc_core::PixelData) -> Vec<f64> {
    use lerc_core::PixelData as P;
    match p {
        P::I8(v) => v.iter().map(|x| *x as f64).collect(),
        P::U8(v) => v.iter().map(|x| *x as f64).collect(),
        P::I16(v) => v.iter().map(|x| *x as f64).collect(),
        P::U16(v) => v.iter().map(|x| *x as f64).collect(),
        P::I32(v) => v.iter().map(|x| *x as f64).collect(),
        P::U32(v) => v.iter().map(|x| *x as f64).collect(),
        P::F32(v) => v.iter().map(|x| *x as f64).collect(),
        P::F64(v) => v.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lzw(sample: Sample, spp: usize, predictor: u16, big_endian: bool) -> ChunkCodec {
        ChunkCodec { codec: Codec::Lzw, sample, spp, predictor, big_endian, ..packed(8, spp) }
    }

    /// The images whose chunks the `tiff` crate lays out with the wrong number of samples (#208).
    #[test]
    fn rgb_and_cmyk_with_samples_besides_color_and_alpha() {
        // RGB, RGBA (with and without ExtraSamples) and CMYK the crate reads as they are.
        assert!(!crate_misreads_samples(Some(2), 3, &[]));
        assert!(!crate_misreads_samples(Some(2), 4, &[2]));
        assert!(!crate_misreads_samples(Some(2), 4, &[1]));
        assert!(!crate_misreads_samples(Some(2), 4, &[]));
        assert!(!crate_misreads_samples(Some(5), 4, &[]));
        assert!(!crate_misreads_samples(Some(5), 5, &[2]));
        // Gray and multiband images are read with all their samples.
        assert!(!crate_misreads_samples(Some(1), 4, &[0, 0, 0]));
        assert!(!crate_misreads_samples(None, 6, &[]));
        // NAIP as gdalwarp writes it, RGB with several extra samples, alpha after other samples.
        assert!(crate_misreads_samples(Some(2), 4, &[0]));
        assert!(crate_misreads_samples(Some(2), 5, &[0, 0]));
        assert!(crate_misreads_samples(Some(2), 5, &[0, 2]));
        assert!(crate_misreads_samples(Some(2), 5, &[2, 0]));
        assert!(crate_misreads_samples(Some(2), 6, &[0]));
        assert!(crate_misreads_samples(Some(2), 5, &[]));
        assert!(crate_misreads_samples(Some(5), 5, &[0]));
    }

    /// Byte chunks taken without a copy are the chunks `result` copies: as wide as their image
    /// data or wider (cropped), short of their rows (whole rows kept, then zeros) or longer.
    #[test]
    fn byte_chunks_taken_whole_are_the_chunks_copied() {
        for spp in [1, 3] {
            let codec = lzw(Sample::U8, spp, 1, false);
            for (w, dw, dh) in [(4, 4, 3), (5, 3, 2), (4, 4, 0)] {
                for len in [0, 1, w * spp, w * spp + 1, w * spp * dh, w * spp * dh + 5] {
                    let bytes: Vec<u8> = (0..len).map(|i| i as u8 + 1).collect();
                    let (DecodingResult::U8(owned), DecodingResult::U8(copied)) =
                        (codec.result_owned(bytes.clone(), w, dw, dh).unwrap(), codec.result(&bytes, w, dw, dh).unwrap())
                    else {
                        panic!("not Byte")
                    };
                    assert_eq!(owned, copied, "{spp} samples, {w} wide, {dw} x {dh}, {len} bytes");
                }
            }
        }
    }

    /// The first `limit` bytes `weezl` decodes, as `decompress` read them before.
    fn weezl_first(raw: &[u8], limit: usize) -> Option<Vec<u8>> {
        let mut dec = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
        let (mut out, mut consumed, mut written) = (vec![0; limit], 0, 0);
        while written < limit {
            let r = dec.decode_bytes(&raw[consumed..], &mut out[written..]);
            (consumed, written) = (consumed + r.consumed_in, written + r.consumed_out);
            match r.status.ok()? {
                weezl::LzwStatus::Done => break,
                weezl::LzwStatus::NoProgress if r.consumed_in == 0 && r.consumed_out == 0 => break,
                _ => {}
            }
        }
        (written == limit).then_some(out)
    }

    /// The first `limit` bytes `weezl` decodes before it fails, if it gets that far: it reads a
    /// code ahead, so it can refuse a stream whose bytes it has already given.
    fn weezl_prefix(raw: &[u8], limit: usize) -> Option<Vec<u8>> {
        let mut dec = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
        let (mut out, mut consumed, mut written) = (vec![0; limit], 0, 0);
        while written < limit {
            let r = dec.decode_bytes(&raw[consumed..], &mut out[written..]);
            (consumed, written) = (consumed + r.consumed_in, written + r.consumed_out);
            match r.status {
                Ok(weezl::LzwStatus::NoProgress) if r.consumed_in == 0 && r.consumed_out == 0 => break,
                Ok(weezl::LzwStatus::Done) | Err(_) => break,
                Ok(_) => {}
            }
        }
        (written == limit).then_some(out)
    }

    fn lzw_encode(bytes: &[u8]) -> Vec<u8> {
        weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8).encode(bytes).unwrap()
    }

    /// Big- and little-endian LZW chunks with the horizontal predictor, coded as libtiff codes
    /// them: samples differenced along the row, then stored in the file's byte order.
    #[test]
    fn lzw_with_the_horizontal_predictor() {
        let (w, h, spp) = (5, 3, 2);
        let values: Vec<u16> = (0..w * h * spp).map(|i| (i * 7919 % 65521) as u16).collect();
        for big_endian in [false, true] {
            let mut coded = Vec::new();
            for row in values.chunks(w * spp) {
                for (i, v) in row.iter().enumerate() {
                    let d = if i < spp { *v } else { v.wrapping_sub(row[i - spp]) };
                    coded.extend(if big_endian { d.to_be_bytes() } else { d.to_le_bytes() });
                }
            }
            let out = lzw(Sample::U16, spp, 2, big_endian).lossless(lzw_encode(&coded), w, h).unwrap();
            let back: Vec<u16> = out.as_chunks::<2>().0.iter().map(|c| u16::from_ne_bytes(*c)).collect();
            assert_eq!(back, values, "big endian {big_endian}");
        }
    }

    /// LZW chunks with the floating-point predictor, coded as libtiff codes them: each row's
    /// samples split into byte planes, most significant first, then differenced byte by byte. The
    /// planes are the same in big- and little-endian files.
    #[test]
    fn lzw_with_the_floating_point_predictor() {
        let (w, h) = (6, 4);
        let values: Vec<f32> = (0..w * h).map(|i| (i as f32 * 1.37).sin() * 1000.0).collect();
        let mut coded = Vec::new();
        for row in values.chunks(w) {
            let mut planes = vec![0u8; w * 4];
            for (i, v) in row.iter().enumerate() {
                for (b, byte) in v.to_be_bytes().iter().enumerate() {
                    planes[b * w + i] = *byte;
                }
            }
            for i in (1..planes.len()).rev() {
                planes[i] = planes[i].wrapping_sub(planes[i - 1]);
            }
            coded.extend(planes);
        }
        for big_endian in [false, true] {
            let out = lzw(Sample::F32, 1, 3, big_endian).lossless(lzw_encode(&coded), w, h).unwrap();
            let back: Vec<f32> = out.as_chunks::<4>().0.iter().map(|c| f32::from_ne_bytes(*c)).collect();
            assert_eq!(back, values, "big endian {big_endian}");
        }
    }

    /// Deflate chunks of three samples a pixel with the floating-point predictor, coded as libtiff
    /// codes them: each row's samples split into byte planes, then differenced byte by byte with
    /// a stride of the samples a pixel.
    #[test]
    fn deflate_with_the_floating_point_predictor_over_several_samples() {
        let (w, h, spp) = (5, 4, 3);
        let wc = w * spp;
        let values: Vec<f32> = (0..wc * h).map(|i| (i as f32 * 0.73).cos() * 500.0).collect();
        let mut coded = Vec::new();
        for row in values.chunks(wc) {
            let mut planes = vec![0u8; wc * 4];
            for (i, v) in row.iter().enumerate() {
                for (b, byte) in v.to_be_bytes().iter().enumerate() {
                    planes[b * wc + i] = *byte;
                }
            }
            for i in (spp..planes.len()).rev() {
                planes[i] = planes[i].wrapping_sub(planes[i - spp]);
            }
            coded.extend(planes);
        }
        let c = ChunkCodec { codec: Codec::Deflate, sample: Sample::F32, spp, predictor: 3, big_endian: false, ..packed(8, spp) };
        let DecodingResult::F32(out) = inflate(&c, &zlib(&coded), w, h).unwrap() else { panic!("Float32 expected") };
        assert_eq!(out, values);
    }

    /// Zstandard chunks decode (with the zstd C library natively with the `libzstd` feature, with
    /// `zrip` otherwise), whichever encoder wrote them.
    #[test]
    fn zstandard_chunks_decode_in_pure_rust() {
        let c = ChunkCodec { codec: Codec::Zstd, ..lzw(Sample::U16, 1, 2, false) };
        // A 4 x 4 UInt16 ramp, differenced by row (predictor 2).
        let rows: Vec<u8> =
            (0..4u16).flat_map(|r| (0..4u16).map(move |i| if i == 0 { r * 100 } else { 3 })).flat_map(u16::to_ne_bytes).collect();
        let want: Vec<u8> = (0..4u16).flat_map(|r| (0..4u16).map(move |i| r * 100 + 3 * i)).flat_map(u16::to_ne_bytes).collect();
        assert_eq!(c.lossless(crate::zstandard::compress(&rows, 9).unwrap(), 4, 4).unwrap(), want);
        assert_eq!(c.lossless(zrip::compress(&rows, 1).unwrap(), 4, 4).unwrap(), want);
        // A short stream is an error.
        assert!(c.lossless(crate::zstandard::compress(&rows[..8], 9).unwrap(), 4, 4).is_err());
    }

    /// LZW streams decoded here give the bytes `weezl` gives; a stream that does not give all the
    /// bytes asked for is left to `weezl`.
    #[test]
    fn lzw_decodes_as_weezl_decodes() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Random bytes (the table fills and clears), runs (codes read before they are in the
        // table), a smooth Float32 surface and a short image of each.
        let surface: Vec<u8> = (0..200_000).flat_map(|i| ((i as f32 * 0.01).sin() * 900.0).to_le_bytes()).collect();
        let inputs = [
            (0..300_000).map(|_| rand() as u8).collect::<Vec<u8>>(),
            (0..300_000).map(|i| (i / 997) as u8).collect(),
            vec![7; 100_000],
            surface,
            (0..300_000).map(|_| (rand() % 3) as u8).collect(),
            vec![1, 2, 3],
            vec![],
        ];
        // Chunks past the table's 32-bit offsets are left to `weezl`.
        assert_eq!(lzw_bytes(&lzw_encode(&[1, 2]), u32::MAX as usize), None);
        for data in &inputs {
            let raw = lzw_encode(data);
            assert_eq!(lzw_bytes(&raw, data.len()).as_deref(), Some(&data[..]));
            // The first bytes only, and more than the stream holds.
            assert_eq!(lzw_bytes(&raw, data.len() / 2).as_deref(), Some(&data[..data.len() / 2]));
            assert_eq!(lzw_bytes(&raw, data.len() + 1), None);
            // A cut stream gives no result, or the bytes it holds.
            let cut = &raw[..raw.len() * 2 / 3];
            if let Some(out) = lzw_bytes(cut, data.len() / 3) {
                assert_eq!(out, data[..data.len() / 3]);
            }
        }
        // Random streams: where both give the bytes asked for, they agree. `weezl` reads a code
        // ahead and refuses a bad one past those bytes; libtiff, as here, stops at them.
        let mut agreed = 0;
        for _ in 0..20_000 {
            let raw: Vec<u8> = (0..rand() % 64).map(|_| rand() as u8).collect();
            let limit = (rand() % 64) as usize;
            if let (Some(ours), Some(theirs)) = (lzw_bytes(&raw, limit), weezl_first(&raw, limit)) {
                assert_eq!(ours, theirs, "{raw:?}, {limit} bytes");
                agreed += usize::from(limit > 0);
            }
        }
        assert!(agreed > 100, "{agreed} random streams compared with a nonzero length");
    }

    /// The table's end: streams of literals fill the table to every width change and to its last
    /// code, then a clear, the end, or something else follows (only a clear or the end may).
    #[test]
    fn lzw_table_filling_exactly_then_clear_end_or_more() {
        // Codes packed most significant bit first, each with its width.
        let pack = |codes: &[(u32, u32)]| {
            let (mut out, mut acc, mut n) = (Vec::new(), 0u64, 0u32);
            for &(code, width) in codes {
                (acc, n) = ((acc << width) | u64::from(code), n + width);
                while n >= 8 {
                    out.push((acc >> (n - 8)) as u8);
                    n -= 8;
                }
            }
            if n > 0 {
                out.push((acc << (8 - n)) as u8);
            }
            out
        };
        let mut state = 77u64;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for total in [1usize, 250, 253, 254, 255, 256, 600, 1100, 1790, 1791, 1792, 3836, 3837, 3838, 3839, 3840, 3841, 3842, 4000, 8000] {
            // Literals only, at the width the decoder reads them (early change); no clear mid-stream.
            for tail in 0..5 {
                let (mut codes, mut data) = (vec![(256u32, 9u32)], Vec::new());
                let (mut next, mut width) = (258usize, 9u32);
                for n in 0..total {
                    let byte = (rand() % 256) as u32;
                    codes.push((byte, width));
                    data.push(byte as u8);
                    if n > 0 {
                        next += 1;
                        if next + 1 >= 1 << width && width < 12 {
                            width += 1;
                        }
                    }
                    if next == 4096 {
                        // The table is full: this is where a clear can follow.
                        break;
                    }
                }
                let full = next == 4096;
                let mut expected = Some(data.clone());
                match tail {
                    0 => codes.push((257, width)),
                    1 => {
                        codes.extend([(256, width), (65, 9), (257, 9)]);
                        expected = Some([&data[..], &[65]].concat());
                    }
                    // A literal, or a code past the table, where only a clear or the end may follow
                    // when the table is full; the stream ends there otherwise.
                    2 => {
                        codes.extend([(66, width), (257, width)]);
                        expected = (!full).then(|| [&data[..], &[66]].concat());
                    }
                    3 => {
                        // A code past the table (any code, when it is full).
                        if next + 1 > 4095 && !full {
                            continue;
                        }
                        codes.extend([((next as u32 + 1).min(4095), width), (257, width)]);
                        expected = None;
                    }
                    _ => {
                        codes.extend([(256, width), (256, 9), (7, 9)]);
                        expected = Some([&data[..], &[7]].concat());
                    }
                }
                let raw = pack(&codes);
                if let Some(want) = &expected {
                    assert_eq!(lzw_bytes(&raw, want.len()).as_deref(), Some(&want[..]), "{total} literals, tail {tail}");
                    // Past the stream's end is no result.
                    assert_eq!(lzw_bytes(&raw, want.len() + 1), None, "{total} literals, tail {tail}");
                } else {
                    // Only the bytes before the bad code, which are not read when enough are asked for.
                    assert_eq!(lzw_bytes(&raw, data.len() + 1), None, "{total} literals, tail {tail}");
                    assert_eq!(lzw_bytes(&raw, data.len()).as_deref(), Some(&data[..]), "{total} literals, tail {tail}");
                }
            }
        }
    }

    /// Random data of every shape through the encoder and back, and the same streams corrupted
    /// (bits flipped, cut short): no panic, and a result is the bytes `weezl` gives.
    #[test]
    fn lzw_random_round_trips_and_corrupt_streams_decode_as_weezl_does() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut rand = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut agreed = 0;
        for round in 0..300 {
            let len = (rand() % 40_000) as usize;
            // An alphabet of 1 to 256 symbols, in runs or not, repeated stretches or not.
            let alphabet = 1 + rand() % 256;
            let run = 1 + rand() % 40;
            let mut data: Vec<u8> =
                (0..len).map(|i| ((if rand() % 4 == 0 { rand() } else { (i as u64 / run) * 7 }) % alphabet) as u8).collect();
            if round % 3 == 0 && len > 2000 {
                let (from, to) = (rand() as usize % (len / 2), len / 2 + rand() as usize % (len / 2));
                let copy = data[from..from + 1000].to_vec();
                data[to - 1000..to].copy_from_slice(&copy);
            }
            let raw = lzw_encode(&data);
            assert_eq!(lzw_bytes(&raw, data.len()).as_deref(), Some(&data[..]), "round {round}");
            for _ in 0..4 {
                let cut = if rand() % 4 == 0 { rand() as usize % (raw.len().min(50) + 1) } else { 0 };
                let mut bad = raw[..raw.len() - cut].to_vec();
                for _ in 0..rand() % 3 {
                    if !bad.is_empty() {
                        let at = rand() as usize % bad.len();
                        bad[at] ^= 1 << (rand() % 8);
                    }
                }
                let limit = data.len() - (rand() as usize % (data.len().min(100) + 1));
                // Bytes given here are the bytes weezl gives (it may decline more streams, not fewer).
                if let Some(ours) = lzw_bytes(&bad, limit) {
                    assert_eq!(Some(ours), weezl_prefix(&bad, limit), "round {round}");
                    agreed += 1;
                }
            }
        }
        assert!(agreed > 100, "{agreed} corrupt streams compared");
    }

    /// A truncated LZW chunk is an error, and a header's chunk size overflowing is refused.
    #[test]
    fn short_and_oversized_lzw_chunks_are_errors() {
        let c = lzw(Sample::U8, 1, 1, false);
        assert!(c.lossless(lzw_encode(&[1, 2, 3]), 4, 4).is_err());
        assert!(c.lossless(lzw_encode(&[1; 16]), 4, 4).is_ok());
        assert!(c.lossless(lzw_encode(&[1]), usize::MAX, 2).is_err());
    }

    /// Float32 rows of any width under the floating-point predictor are those of the plain loop.
    #[test]
    fn float32_rows_of_any_width_are_summed_alike() {
        let mut seed = 1u32;
        let coded: Vec<u8> = (0..4 * 200)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect();
        for wc in (0..70).chain([127, 128, 200]) {
            let (mut plain, mut fast) = (vec![0; 4 * wc], vec![0; 4 * wc]);
            float_planes::<4>(&coded[..4 * wc], &mut plain, wc);
            float32_planes(&coded[..4 * wc], &mut fast, wc);
            assert!(plain == fast, "{wc} samples");
        }
    }

    /// Deflate is inflated here for little-endian, non-YCbCr images of integer samples (with or
    /// without the horizontal predictor) or Float32/Float64 samples (with or without the
    /// floating-point predictor); every other image is left to the `tiff` crate.
    #[test]
    fn deflate_is_inflated_here_only_for_the_images_it_reads_as_the_crate() {
        let gray = Some(1);
        // (little-endian, photometric, SampleFormat, BitsPerSample, Predictor, inflated here)
        let cases = [
            (true, gray, 1, 8, 1, true),
            (true, gray, 1, 16, 2, true),
            (true, gray, 2, 32, 2, true),
            (true, gray, 1, 64, 2, true),
            (true, Some(2), 1, 8, 2, true),
            (true, None, 2, 8, 1, true),
            (true, gray, 3, 32, 1, true),
            (true, gray, 3, 64, 1, true),
            (true, Some(6), 1, 8, 1, false),
            (true, gray, 3, 16, 1, false),
            (false, gray, 1, 16, 1, false),
            (true, gray, 3, 32, 2, false),
            (true, gray, 3, 64, 2, false),
            (true, gray, 1, 16, 3, false),
            (true, gray, 3, 32, 3, true),
            (true, gray, 3, 64, 3, true),
            (true, gray, 3, 16, 3, false),
            (true, gray, 3, 32, 4, false),
            (true, gray, 5, 32, 1, false),
            (true, gray, 1, 12, 1, false),
        ];
        for (le, photometric, format, bits, predictor, here) in cases {
            assert_eq!(
                inflated_here(le, photometric, format, bits, predictor),
                here && cfg!(target_endian = "little"),
                "little-endian {le}, photometric {photometric:?}, format {format}, {bits} bits, predictor {predictor}"
            );
        }
    }

    /// A Deflate chunk inflates to its pixels; one ending short, or whose Adler-32 is wrong, is an
    /// error even when its pixels are all there; data past the chunk's pixels is left.
    #[test]
    fn deflate_chunks_short_or_corrupt_are_errors_and_trailer_cuts_are_read() {
        let c = ChunkCodec { codec: Codec::Deflate, sample: Sample::U8, spp: 1, predictor: 1, big_endian: false, ..packed(8, 1) };
        let pixels: Vec<u8> = (0..16).collect();
        let good = zlib(&pixels);
        assert_eq!(format!("{:?}", inflate(&c, &good, 4, 4).unwrap()), format!("{:?}", DecodingResult::U8(pixels.clone())));
        assert!(inflate(&c, &good[..good.len() - 6], 4, 4).is_err());
        let mut bad_sum = good.clone();
        *bad_sum.last_mut().unwrap() ^= 1;
        assert!(inflate(&c, &bad_sum, 4, 4).is_err());
        assert!(inflate(&c, &zlib(&pixels[..12]), 4, 4).is_err());
        assert!(inflate(&c, &zlib(&[pixels.as_slice(), &[9; 8]].concat()), 4, 4).is_ok());
        // Cut in its trailer (the Adler-32) after every sample: accepted, as libtiff's zlib path does.
        for cut in 1..=4 {
            assert!(inflate(&c, &good[..good.len() - cut], 4, 4).is_ok(), "trailer cut by {cut}");
        }
        // Predictor 2 on a chunk of no width: nothing to undo, no panic.
        let p = ChunkCodec { predictor: 2, ..c };
        assert!(inflate(&p, &zlib(&[]), 0, 4).is_ok());
    }

    /// The bytes asked for or those there are, whatever the reader gives at a time, without room for more.
    #[test]
    fn stored_bytes_are_read_as_the_file_holds_them() {
        struct Slow<'a>(&'a [u8], usize);
        impl Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                if self.1.is_multiple_of(3) {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                let n = buf.len().min(700);
                self.0.read(&mut buf[..n])
            }
        }
        let bytes: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        for (count, room) in [(0, 0), (1, 0), (5000, 5000), (4999, 10_000), (5000, 1), (3000, 1024), (1 << 40, 4096)] {
            let mut stored = Vec::new();
            if usize::try_from(count).is_err() {
                assert!(matches!(read_stored(&mut &bytes[..], &mut stored, count, room), Err(TiffError::LimitsExceeded)));
                continue;
            }
            let there = (count as usize).min(5000);
            assert_eq!(read_stored(&mut Slow(&bytes, 0), &mut stored, count, room).unwrap(), there as u64);
            assert!(stored == bytes[..there], "{count} bytes, room for {room}");
            assert!(stored.capacity() <= 16 << 10, "{} bytes for {there}", stored.capacity());
            stored.clear();
            assert_eq!(read_stored(&mut &bytes[..], &mut stored, count, room).unwrap(), there as u64);
        }
    }

    /// A chunk said to be large in a file that ends soon takes no more memory than its first bytes; one that is
    /// there is read whole, without a last read of a few bytes.
    #[test]
    fn many_stored_bytes_are_asked_for_as_they_arrive() {
        struct Asked<'a>(&'a [u8], Vec<usize>);
        impl Read for Asked<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1.push(buf.len());
                self.0.read(buf)
            }
        }
        let bytes: Vec<u8> = (0..3 * FIRST_BYTES + 5).map(|i| (i % 251) as u8).collect();
        let read = |there: usize, count: usize| {
            let (mut r, mut stored) = (Asked(&bytes[..there], Vec::new()), Vec::new());
            assert_eq!(read_stored(&mut r, &mut stored, count as u64, count).unwrap(), there.min(count) as u64);
            assert!(stored == bytes[..there.min(count)]);
            (r.1, stored.capacity())
        };
        assert_eq!(read(10, 64 << 20), (vec![FIRST_BYTES, FIRST_BYTES - 10], FIRST_BYTES));
        assert_eq!(read(bytes.len(), 2 * FIRST_BYTES - 1).0, [2 * FIRST_BYTES - 1]);
        assert_eq!(read(bytes.len(), 2 * FIRST_BYTES + 5).0, [FIRST_BYTES, FIRST_BYTES + 5]);
        assert_eq!(read(bytes.len(), bytes.len()).0, [FIRST_BYTES, FIRST_BYTES, FIRST_BYTES + 5]);
        // Grown once: each step copies the buffer.
        assert_eq!(read(FIRST_BYTES + 1, 64 << 20).1, 64 << 20);
    }

    /// The bytes `stored` inflated as chunk 0, whole.
    fn inflate(c: &ChunkCodec, stored: &[u8], w: usize, h: usize) -> TiffResult<DecodingResult> {
        c.deflate(&mut &stored[..], 0, stored.len() as u64, (w, h), (w, h))
    }

    /// A chunk read in several pieces, whose ends fall anywhere in its stream: its pixels, the errors of a
    /// stream or a file cut in any piece, and what follows the stream or the pixels left.
    #[test]
    fn deflate_chunks_are_inflated_piece_by_piece() {
        let piece = 2 * crate::geotiff::LOCAL_READ_BUFFER_BYTES;
        for (count, part) in
            [(0, 0), (1, 1), (piece, piece), (2 * piece - 1, 2 * piece - 1), (2 * piece, piece), (3 * piece - 1, (3 * piece).div_ceil(2))]
        {
            assert_eq!(stored_piece(count as u64), part as u64, "{count}");
        }
        let c = ChunkCodec { codec: Codec::Deflate, sample: Sample::U8, spp: 1, predictor: 1, big_endian: false, ..packed(8, 1) };
        // Barely compressible: some 430 kB of 524 kB.
        let mut seed = 1u32;
        let mut pixels: Vec<u8> = Vec::new();
        for _ in 0..512 * 1024 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.push((seed >> 24) as u8 % 90);
        }
        let good = zlib(&pixels);
        assert!(good.len() > 3 * piece, "{} bytes", good.len());
        let same = |res: TiffResult<DecodingResult>| matches!(res, Ok(DecodingResult::U8(v)) if v == pixels);
        assert!(same(inflate(&c, &good, 512, 1024)));
        // The end of the stream, of its trailer and of the pixels on either side of the end of a piece.
        for extra in (0..12).chain([piece - 3, piece, piece + 5]) {
            let mut longer = good.clone();
            longer.resize(good.len() + extra, 7);
            assert!(same(inflate(&c, &longer, 512, 1024)), "{extra} bytes after the stream");
        }
        // As the stream given whole.
        let whole = |stored: &[u8]| {
            let (mut z, mut out, mut used, mut written) = (fdeflate::Decompressor::new(), vec![0; pixels.len()], 0, 0);
            while !z.is_done() {
                let (i, o) = z.read(&stored[used..], &mut out, written, true).ok()?;
                (used, written) = (used + i, written + o);
                if i == 0 && o == 0 {
                    break;
                }
            }
            (written == out.len()).then_some(out)
        };
        let part = stored_piece(good.len() as u64) as usize;
        for n in (2 * piece - 9..2 * piece + 9).chain(2 * part - 9..2 * part + 9).chain([piece]).chain(good.len() - 20..good.len()) {
            let given = whole(&good[..n]);
            assert!(given.is_none() || n > good.len() - 10, "{n} bytes give every pixel");
            match inflate(&c, &good[..n], 512, 1024) {
                Ok(DecodingResult::U8(v)) => assert!(given.is_some_and(|given| given == v), "a stream of {n} bytes"),
                res => assert!(res.is_err() && given.is_none(), "a stream of {n} bytes"),
            }
            let cut = c.deflate(&mut &good[..n], 3, good.len() as u64, (512, 1024), (512, 1024));
            assert!(cut.unwrap_err().to_string().contains(&format!("TIFF chunk 3: {n} bytes, {} expected", good.len())));
        }
        // Fewer rows than the stream holds, then the file cut after them.
        let DecodingResult::U8(top) = inflate(&c, &good, 512, 100).unwrap() else { panic!("bytes expected") };
        assert!(top == pixels[..512 * 100]);
        assert!(c.deflate(&mut &good[..good.len() - 1], 0, good.len() as u64, (512, 100), (512, 100)).is_err());
        let mut bad_sum = good.clone();
        *bad_sum.last_mut().unwrap() ^= 1;
        assert!(inflate(&c, &bad_sum, 512, 1024).is_err());
        // Stored blocks and streams of an exact number of pieces.
        for len in [piece - 11, piece - 10, 2 * piece - 16, 2 * piece - 11] {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
            std::io::Write::write_all(&mut z, &pixels[..len]).unwrap();
            let DecodingResult::U8(v) = inflate(&c, &z.finish().unwrap(), len, 1).unwrap() else { panic!("bytes expected") };
            assert!(v == pixels[..len], "{len} stored bytes");
        }
    }

    /// A little-endian BigTIFF of one 4 x 4 byte strip of `data`, LZW-coded, whose
    /// StripByteCounts says `count`.
    fn bigtiff_strip(data: &[u8], count: u64) -> Vec<u8> {
        let tags: [(u16, u16, u64); 9] =
            [(256, 3, 4), (257, 3, 4), (258, 3, 8), (259, 3, 5), (262, 3, 1), (273, 16, 0), (277, 3, 1), (278, 3, 4), (279, 16, count)];
        let data_offset = 16 + 8 + tags.len() as u64 * 20 + 8;
        let mut b = b"II\x2b\0\x08\0\0\0".to_vec();
        b.extend(16u64.to_le_bytes());
        b.extend((tags.len() as u64).to_le_bytes());
        for (tag, typ, value) in tags {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(1u64.to_le_bytes());
            b.extend((if tag == 273 { data_offset } else { value }).to_le_bytes());
        }
        b.extend(0u64.to_le_bytes());
        b.extend(data);
        b
    }

    /// A zlib stream of `data`.
    fn zlib(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    /// A little-endian BigTIFF of one gray image of `width` x `height` samples of `bits` bits and
    /// `SampleFormat` `format`, in 16 x 16 Deflate tiles stored as `tiles` (row by row), with
    /// `Predictor` `predictor`.
    fn bigtiff_tiled(width: u64, height: u64, bits: u64, format: u64, predictor: u64, tiles: &[Vec<u8>]) -> Vec<u8> {
        let n = tiles.len() as u64;
        // The header, then the IFD of 12 tags of 20 bytes, then the tile offsets and byte counts
        // (8 bytes each), then the tiles.
        let arrays = 16 + 8 + 12 * 20 + 8;
        let mut offset = arrays + 16 * n;
        let mut offsets = Vec::new();
        for t in tiles {
            offsets.push(offset);
            offset += t.len() as u64;
        }
        let tags: [(u16, u16, u64, u64); 12] = [
            (256, 16, 1, width),
            (257, 16, 1, height),
            (258, 3, 1, bits),
            (259, 3, 1, 8),
            (262, 3, 1, 1),
            (277, 3, 1, 1),
            (317, 3, 1, predictor),
            (322, 3, 1, 16),
            (323, 3, 1, 16),
            (324, 16, n, arrays),
            (325, 16, n, arrays + 8 * n),
            (339, 3, 1, format),
        ];
        let mut b = b"II\x2b\0\x08\0\0\0".to_vec();
        b.extend(16u64.to_le_bytes());
        b.extend((tags.len() as u64).to_le_bytes());
        for (tag, typ, count, value) in tags {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend(value.to_le_bytes());
        }
        b.extend(0u64.to_le_bytes());
        offsets.iter().for_each(|o| b.extend(o.to_le_bytes()));
        tiles.iter().for_each(|t| b.extend((t.len() as u64).to_le_bytes()));
        tiles.iter().for_each(|t| b.extend(t));
        b
    }

    /// A Deflate edge tile over the chunk limit only with its padding is read as the `tiff` crate
    /// reads it, which limits the image data: 100 bytes hold the 4 x 16 pixels of the edge tile
    /// of a 20 x 16 image in 16 x 16 tiles, not its 16 x 16 stored ones. A whole tile over the
    /// limit is refused.
    #[test]
    fn a_deflate_edge_tile_over_the_limit_only_with_its_padding_is_read() {
        let tile = |v: u8| zlib(&(0..=255u8).map(|i| i.wrapping_mul(v)).collect::<Vec<_>>());
        let b = bigtiff_tiled(20, 16, 8, 1, 1, &[tile(3), tile(5)]);
        let mut dec = Decoder::new(std::io::Cursor::new(&b)).unwrap();
        let codec = ChunkCodec::new(&mut dec, 100, None).unwrap().expect("Deflate is inflated here");
        assert!(matches!(codec.read(&mut dec, 0), Err(TiffError::LimitsExceeded)));
        let edge = codec.read(&mut dec, 1).unwrap();
        assert_eq!(format!("{edge:?}"), format!("{:?}", dec.read_chunk(1).unwrap()));
        let expected: Vec<u8> = (0..16u8).flat_map(|r| (0..4u8).map(move |c| (r * 16 + c).wrapping_mul(5))).collect();
        assert_eq!(format!("{edge:?}"), format!("{:?}", DecodingResult::U8(expected)));
    }

    /// Deflate tiles inflated here give what the `tiff` crate gives, the edge tiles of a 37 x 23
    /// image in 16 x 16 tiles included: the horizontal and floating-point predictors are undone
    /// over the stored tile width, padding included, before the tile is cut to its image data.
    #[test]
    fn deflate_tiles_decode_as_the_tiff_crate_decodes_them() {
        // Every byte of every sample set: a 64-bit multiplicative hash of the tile and position.
        macro_rules! samples {
            ($t:ty, $tile:expr) => {
                (0..256u64).map(|i| (($tile as u64 * 1000 + i).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 1) as $t).collect::<Vec<$t>>()
            };
        }
        macro_rules! case {
            ($t:ty, $bits:expr, $format:expr, $predictor:expr, $encode:expr) => {
                let tiles: Vec<Vec<u8>> = (0..6)
                    .map(|t| {
                        let mut v = samples!($t, t);
                        $encode(&mut v);
                        zlib(&v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>())
                    })
                    .collect();
                let b = bigtiff_tiled(37, 23, $bits, $format, $predictor, &tiles);
                let mut dec = Decoder::new(std::io::Cursor::new(&b)).unwrap();
                let codec = ChunkCodec::new(&mut dec, usize::MAX, None).unwrap().expect("Deflate is inflated here");
                assert_eq!(codec.codec, Codec::Deflate);
                assert_eq!(dec.tile_count().unwrap(), 6);
                for idx in 0..6 {
                    let ours = codec.read(&mut dec, idx).unwrap();
                    let crate_ = dec.read_chunk(idx).unwrap();
                    assert_eq!(format!("{ours:?}"), format!("{crate_:?}"), "tile {idx}, {}, predictor {}", stringify!($t), $predictor);
                }
            };
        }
        // Horizontal differencing, row by row: what the predictor undoes.
        macro_rules! differenced {
            ($t:ty) => {
                |v: &mut Vec<$t>| {
                    for row in v.chunks_mut(16) {
                        for i in (1..16).rev() {
                            row[i] = row[i].wrapping_sub(row[i - 1]);
                        }
                    }
                }
            };
        }
        let none = |_: &mut Vec<_>| {};
        case!(u8, 8, 1, 1, none);
        case!(u8, 8, 1, 2, differenced!(u8));
        case!(u16, 16, 1, 2, differenced!(u16));
        case!(i32, 32, 2, 2, differenced!(i32));
        case!(u64, 64, 1, 2, differenced!(u64));
        case!(f32, 32, 3, 1, |_: &mut Vec<f32>| {});
        // Any bytes are a valid floating-point predictor's planes: the predictor is undone as the
        // crate undoes it, over the stored tile width.
        case!(f32, 32, 3, 3, |_: &mut Vec<f32>| {});
        case!(f64, 64, 3, 3, |_: &mut Vec<f64>| {});
    }

    /// Deflate chunks inflated here give what the `tiff` crate gives, for every sample type
    /// inflated here: integers of 8 to 64 bits, signed or not, with and without the horizontal
    /// predictor, Float32 and Float64 without it, and RGB of 8, 16 and 64 bits (the predictor over
    /// several samples a pixel); the last strip shorter than the others.
    #[test]
    fn deflate_chunks_decode_as_the_tiff_crate_decodes_them() {
        use tiff::encoder::{Compression, DeflateLevel, TiffEncoder, colortype};
        use tiff::tags::Predictor;
        let (w, h) = (37u32, 23u32);
        let both = [Predictor::None, Predictor::Horizontal];
        macro_rules! case {
            ($ct:ident, $t:ty, $channels:expr, $predictors:expr) => {
                // Every byte of every sample set: a 64-bit multiplicative hash.
                let data: Vec<$t> = (0..u64::from(w * h * $channels)).map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 1) as $t).collect();
                for predictor in $predictors {
                    let mut b = std::io::Cursor::new(Vec::new());
                    let mut enc = TiffEncoder::new(&mut b)
                        .unwrap()
                        .with_compression(Compression::Deflate(DeflateLevel::Fast))
                        .with_predictor(predictor);
                    let mut img = enc.new_image::<colortype::$ct>(w, h).unwrap();
                    img.rows_per_strip(5).unwrap();
                    img.write_data(&data).unwrap();
                    let file = b.into_inner();
                    let mut dec = Decoder::new(std::io::Cursor::new(&file)).unwrap();
                    let codec = ChunkCodec::new(&mut dec, usize::MAX, None).unwrap().expect("Deflate is inflated here");
                    assert_eq!(codec.codec, Codec::Deflate);
                    for idx in 0..dec.strip_count().unwrap() {
                        let ours = codec.read(&mut dec, idx).unwrap();
                        let crate_ = dec.read_chunk(idx).unwrap();
                        assert_eq!(format!("{ours:?}"), format!("{crate_:?}"), "strip {idx}, {}, {predictor:?}", stringify!($ct));
                    }
                }
            };
        }
        case!(Gray8, u8, 1, both);
        case!(GrayI8, i8, 1, both);
        case!(Gray16, u16, 1, both);
        case!(GrayI16, i16, 1, both);
        case!(Gray32, u32, 1, both);
        case!(GrayI32, i32, 1, both);
        case!(Gray64, u64, 1, both);
        case!(GrayI64, i64, 1, both);
        case!(Gray32Float, f32, 1, [Predictor::None]);
        case!(Gray64Float, f64, 1, [Predictor::None]);
        case!(RGB8, u8, 3, both);
        case!(RGB16, u16, 3, both);
        case!(RGB64, u64, 3, both);
    }

    /// A chunk's byte count from the header is not allocated before the file backs it: a corrupt
    /// count is an error, where allocating it would abort the process.
    #[test]
    fn a_corrupt_chunk_byte_count_is_an_error() {
        let data = lzw_encode(&[7; 16]);
        for (count, ok) in [(data.len() as u64, true), (1 << 50, false)] {
            let mut dec = Decoder::new(std::io::Cursor::new(bigtiff_strip(&data, count))).unwrap();
            let codec = ChunkCodec::new(&mut dec, usize::MAX, None).unwrap().unwrap();
            assert_eq!(codec.read(&mut dec, 0).is_ok(), ok, "byte count {count}");
        }
    }

    /// A LERC chunk's Deflate or Zstandard stream inflates no further than twice its chunk, or
    /// than the limit; a blob larger than its chunk is not decoded.
    #[cfg(feature = "lerc")]
    #[test]
    fn lerc_streams_inflate_no_further_than_the_chunk_or_the_limit() {
        use std::io::Write;
        let codec = |lerc_wrapper, limit| ChunkCodec { codec: Codec::Lerc, sample: Sample::U8, lerc_wrapper, limit, ..packed(8, 1) };
        let encode = |w: u32, h: u32| {
            let pixels: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
            lerc_writer::encode(lerc_writer::RasterView::new(w, h, 1, &pixels[..]).unwrap(), None, lerc_writer::EncodeOptions::new())
                .unwrap()
        };
        let deflate = |b: &[u8]| {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
            z.write_all(b).unwrap();
            z.finish().unwrap()
        };
        let zstd = |b: &[u8]| zrip::compress(b, 1).unwrap();
        // 64 MiB of zeros in a few kilobytes.
        let bomb = vec![0u8; 64 << 20];
        for (wrapper, wrap) in [(1, &deflate as &dyn Fn(&[u8]) -> Vec<u8>), (2, &zstd)] {
            let raw = wrap(&bomb);
            assert!(raw.len() < 1 << 20);
            // A 4 x 4 chunk: corrupt past 2 x 16 + 8192 bytes.
            let e = codec(wrapper, usize::MAX).lerc(raw.clone(), 4, 4).unwrap_err();
            assert!(e.to_string().contains("blobs of over 8224 bytes"), "{e}");
            // A 1024 x 1024 chunk under a limit of 1 MiB: the limit stops the stream.
            let e = codec(wrapper, 1 << 20).lerc(raw, 1024, 1024).unwrap_err();
            assert!(matches!(e, TiffError::LimitsExceeded), "{e}");
            // A valid chunk decodes with the limit at its blob's size.
            let blob = encode(4, 4);
            let DecodingResult::U8(pixels) = codec(wrapper, blob.len()).lerc(wrap(&blob), 4, 4).unwrap() else { panic!("not U8") };
            assert_eq!(pixels, (0..16).collect::<Vec<u8>>());
        }
        // A blob larger than its chunk.
        let e = codec(0, usize::MAX).lerc(encode(64, 64), 4, 4).unwrap_err();
        assert!(e.to_string().contains("a 64 x 64 blob for a 4 x 4 chunk"), "{e}");
    }

    /// A Float32 or Float64 LERC blob decodes to its values bit for bit, NaN where its mask says
    /// invalid, and an Int16 one to its values: the samples as decoded, without a conversion.
    #[cfg(feature = "lerc")]
    #[test]
    fn lerc_blobs_of_the_image_type_decode_to_their_values_and_nan_where_masked() {
        let (w, h) = (5, 3);
        let mask: Vec<u8> = (0..w * h).map(|i| u8::from(i % 4 != 1)).collect();
        let mask = lerc_writer::MaskView::new(w as u32, h as u32, &mask).unwrap();
        macro_rules! view {
            ($values:expr) => {
                lerc_writer::RasterView::new(w as u32, h as u32, 1, $values).unwrap()
            };
        }
        let values: Vec<f64> = (0..w * h).map(|i| (i as f64 * 0.37).sin() * 100.0).collect();
        let f32s: Vec<f32> = values.iter().map(|v| *v as f32).collect();
        let codec = |sample, bits| ChunkCodec { codec: Codec::Lerc, sample, limit: usize::MAX, ..packed(bits, 1) };
        let blob = lerc_writer::encode(view!(&f32s[..]), Some(mask), lerc_writer::EncodeOptions::new()).unwrap();
        let Ok(DecodingResult::F32(out)) = codec(Sample::F32, 32).lerc(blob, w, h) else { panic!("Float32 expected") };
        let blob = lerc_writer::encode(view!(&values[..]), Some(mask), lerc_writer::EncodeOptions::new()).unwrap();
        let Ok(DecodingResult::F64(out64)) = codec(Sample::F64, 64).lerc(blob, w, h) else { panic!("Float64 expected") };
        for i in 0..w * h {
            if i % 4 == 1 {
                assert!(out[i].is_nan() && out64[i].is_nan(), "pixel {i}");
            } else {
                assert_eq!((out[i].to_bits(), out64[i].to_bits()), (f32s[i].to_bits(), values[i].to_bits()), "pixel {i}");
            }
        }
        let i16s: Vec<i16> = (0..w * h).map(|i| i as i16 * 300 - 2000).collect();
        let blob = lerc_writer::encode(view!(&i16s[..]), None, lerc_writer::EncodeOptions::new()).unwrap();
        let Ok(DecodingResult::I16(out)) = codec(Sample::I16, 16).lerc(blob, w, h) else { panic!("Int16 expected") };
        assert_eq!(out, i16s);
        // A blob whose checksum does not match its bytes is refused: the decoder checks it.
        let mut blob = lerc_writer::encode(view!(&f32s[..]), Some(mask), lerc_writer::EncodeOptions::new()).unwrap();
        *blob.last_mut().unwrap() ^= 0x55;
        let Err(e) = codec(Sample::F32, 32).lerc(blob, w, h) else { panic!("a corrupt blob decoded") };
        assert!(e.to_string().to_lowercase().contains("checksum"), "{e}");
    }

    /// The first blob of a Lerc2 v6 band set, alone in a chunk, declares a band the chunk does not
    /// hold, and is refused, as `lerc_reader::get_band_count` refused it.
    #[cfg(feature = "lerc")]
    #[test]
    fn lerc_single_v6_blob_declaring_further_bands_is_refused() {
        let (w, h, depth) = (3usize, 2usize, 2usize);
        // Two bands of two values a pixel, one of them no-data in a pixel: mixed no-data, so v6.
        let mut values: Vec<f32> = (0..w * h * depth * 2).map(|i| i as f32).collect();
        values[0] = -9999.0;
        values[w * h * depth] = -9999.0;
        let set = lerc_core::BandSetView::new(w as u32, h as u32, depth as u32, 2, lerc_core::BandLayout::Bsq, &values).unwrap();
        let options = lerc_writer::EncodeOptions::new().with_no_data_value(-9999.0);
        let blobs = lerc_writer::encode_band_set(set, None, options).unwrap();
        let info = lerc_reader::decode_first(&blobs).unwrap().info;
        assert_eq!((info.version, info.remaining_band_count), (lerc_core::Version::Lerc2(6), 1));
        let first = blobs[..info.blob_size].to_vec();
        let codec = ChunkCodec { codec: Codec::Lerc, sample: Sample::F32, limit: usize::MAX, ..packed(32, depth) };
        let Err(e) = codec.lerc(first, w, h) else { panic!("a blob declaring further bands decoded") };
        assert!(e.to_string().contains("declaring further bands"), "{e}");
    }

    /// Floating-point samples of the image's type keep their bits, signaling NaNs included (the
    /// conversion through `f64` this path skips quieted them), and masked pixels become NaN.
    #[cfg(feature = "lerc")]
    #[test]
    fn lerc_native_samples_keep_signaling_nan_bits_and_mask_to_nan() {
        let codec = |sample, bits| ChunkCodec { codec: Codec::Lerc, sample, limit: usize::MAX, ..packed(bits, 1) };
        let mask = [1u8, 0, 1];
        let snan32 = f32::from_bits(0x7fa0_0001);
        let Ok(DecodingResult::F32(out)) =
            codec(Sample::F32, 32).lerc_native(lerc_core::PixelData::F32(vec![snan32, 1.0, 2.5]), Some(&mask))
        else {
            panic!("Float32 expected")
        };
        assert_eq!(out[0].to_bits(), 0x7fa0_0001);
        assert!(out[1].is_nan());
        assert_eq!(out[2], 2.5);
        let snan64 = f64::from_bits(0x7ff4_0000_0000_0001);
        let Ok(DecodingResult::F64(out)) =
            codec(Sample::F64, 64).lerc_native(lerc_core::PixelData::F64(vec![snan64, 1.0, 2.5]), Some(&mask))
        else {
            panic!("Float64 expected")
        };
        assert_eq!(out[0].to_bits(), 0x7ff4_0000_0000_0001);
        assert!(out[1].is_nan());
        assert_eq!(out[2], 2.5);
        // Samples of another type are handed back for the conversion.
        assert!(codec(Sample::F64, 64).lerc_native(lerc_core::PixelData::F32(vec![1.0; 3]), None).is_err());
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn codec_header_limits_lerc_before_mask_inspection() {
        // Lerc2 v2 has no checksum. A partial mask's header must be checked
        // before the library allocates its bitmap, including in appended bands.
        let header = |width: u32, masked: bool| {
            let mut blob = b"Lerc2 ".to_vec();
            for value in [2, 1, width, if masked { 1 } else { width }, 8, if masked { 64 } else { 62 }, 1] {
                blob.extend_from_slice(&value.to_le_bytes());
            }
            for _ in 0..3 {
                blob.extend_from_slice(&0.0_f64.to_le_bytes());
            }
            blob.extend_from_slice(&(if masked { 2_u32 } else { 0 }).to_le_bytes());
            if masked {
                blob.extend_from_slice(&i16::MIN.to_le_bytes());
            }
            blob
        };
        let large = header(1 << 26, true);
        for blob in [large.clone(), [header(16, false), large].concat()] {
            let codec = ChunkCodec { codec: Codec::Lerc, limit: 1024, ..packed(8, 2) };
            let error = codec.lerc(blob, 4, 4).unwrap_err();
            assert!(matches!(error, TiffError::LimitsExceeded), "{error}");
        }
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn lerc_header_counts_allow_full_channels_and_mask_alpha_only() {
        for alpha in [false, true] {
            let codec = ChunkCodec { codec: Codec::Lerc, sample: Sample::U8, limit: 1024, lerc_alpha: alpha, ..packed(8, 3) };
            for bands in 1..=4 {
                let pixels = vec![1_u8; 4 * bands];
                let view = lerc_writer::BandSetView::new(2, 2, 1, bands, lerc_core::BandLayout::Bsq, &pixels).unwrap();
                let raw = lerc_writer::encode_band_set(view, None, lerc_writer::EncodeOptions::new()).unwrap();
                let allowed = bands == 3 || (alpha && bands == 2);
                assert_eq!(codec.lerc_headers(&raw, 2, 2).is_ok(), allowed, "alpha={alpha}, bands={bands}");
                if allowed {
                    let DecodingResult::U8(pixels) = codec.lerc(raw, 2, 2).unwrap() else { panic!("not U8") };
                    let expected = if bands == 2 { [1, 1, 255] } else { [1, 1, 1] };
                    assert_eq!(pixels, expected.repeat(4));
                }
            }
        }
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn legacy_lerc_headers_follow_inline_and_inherited_masks() {
        let blob = |inline_mask: bool, width: u32| {
            let mut raw = b"CntZImage ".to_vec();
            for value in [11_u32, 8, 2, width] {
                raw.extend_from_slice(&value.to_le_bytes());
            }
            raw.extend_from_slice(&0.0_f64.to_le_bytes());
            if inline_mask {
                // Implicit all-invalid mask; the next band may inherit it.
                raw.extend_from_slice(&[0; 16]);
            }
            for value in [1_u32, 1, 1, 0] {
                raw.extend_from_slice(&value.to_le_bytes());
            }
            raw.push(2); // Constant zero pixel block.
            raw
        };
        let codec = ChunkCodec { codec: Codec::Lerc, sample: Sample::F32, limit: 1024, ..packed(32, 2) };
        for inline_mask in [false, true] {
            let raw = [blob(true, 2), blob(inline_mask, 2)].concat();
            codec.lerc_headers(&raw, 2, 2).unwrap();
            assert_eq!(lerc_reader::get_band_count(&raw).unwrap(), 2);
            let raw = [blob(true, 2), blob(inline_mask, 1 << 26)].concat();
            assert!(matches!(codec.lerc_headers(&raw, 2, 2), Err(TiffError::LimitsExceeded)));
        }
    }

    #[test]
    fn codec_header_limits_jpeg_before_decoding() {
        let mut raw = Vec::new();
        jpeg_encoder::Encoder::new(&mut raw, 90).encode(&[0; 64 * 64], 64, 64, jpeg_encoder::ColorType::Luma).unwrap();
        let codec = ChunkCodec { codec: Codec::Jpeg, sample: Sample::U8, limit: 1024, ..packed(8, 1) };
        let error = codec.jpeg(&raw, 4, 4).unwrap_err();
        assert!(matches!(error, TiffError::LimitsExceeded), "{error}");
        let codec = ChunkCodec { limit: 4096, ..codec };
        assert_eq!(codec.jpeg(&raw, 4, 4).unwrap(), vec![0; 16]);
        let codec = ChunkCodec { sample: Sample::U16, ..codec };
        assert!(codec.jpeg(&raw, 4, 4).unwrap_err().to_string().contains("sample layout"));
    }

    fn packed(bits: u16, spp: usize) -> ChunkCodec {
        ChunkCodec {
            codec: Codec::Packed(1),
            tables: Arc::default(),
            tiled: false,
            chunk: (0, 0),
            spp,
            sample: if bits < 8 {
                Sample::U8
            } else if bits <= 16 {
                Sample::U16
            } else {
                Sample::U32
            },
            big_endian: false,
            predictor: 1,
            bits,
            lsb_first: false,
            lerc_wrapper: 0,
            lerc_alpha: false,
            jpeg_tables: vec![],
            ycbcr: false,
            white_is_zero: false,
            limit: usize::MAX,
        }
    }

    /// Packs samples MSB first, each row starting on a byte, as libtiff does.
    fn pack(rows: &[Vec<u32>], bits: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for row in rows {
            let mut bitbuf = vec![0u8; (row.len() * bits).div_ceil(8)];
            for (i, v) in row.iter().enumerate() {
                for b in 0..bits {
                    if v >> (bits - 1 - b) & 1 == 1 {
                        let at = i * bits + b;
                        bitbuf[at / 8] |= 0x80 >> (at % 8);
                    }
                }
            }
            out.extend(bitbuf);
        }
        out
    }

    #[test]
    fn unpacks_packed_samples_by_row() {
        // 15 and 12 bits (UInt16) and 24 bits (UInt32), with rows that end mid-byte.
        for (bits, max) in [(15u16, (1u32 << 15) - 1), (12, 4095), (24, (1 << 24) - 1)] {
            let rows: Vec<Vec<u32>> = (0..3).map(|r| (0..5).map(|c| (r * 7919 + c * 104_729) % (max + 1)).collect()).collect();
            let codec = packed(bits, 1);
            let got: Vec<u32> = match codec.unpack(pack(&rows, bits as usize), 5, 3).unwrap() {
                DecodingResult::U16(v) => v.into_iter().map(u32::from).collect(),
                DecodingResult::U32(v) => v,
                _ => unreachable!(),
            };
            assert_eq!(got, rows.concat(), "{bits} bits");
        }
    }

    #[test]
    fn reads_lsb_first_bytes() {
        // FillOrder 2: the same packed samples with each byte's bits reversed.
        let rows = vec![vec![1u32, 32_767, 12_345, 7], vec![0, 1 << 14, 3, 32_000]];
        let mut codec = packed(15, 1);
        codec.lsb_first = true;
        let lsb: Vec<u8> = pack(&rows, 15).iter().map(|b| b.reverse_bits()).collect();
        let DecodingResult::U16(got) = codec.unpack(lsb, 4, 2).unwrap() else { unreachable!() };
        assert_eq!(got.iter().map(|v| u32::from(*v)).collect::<Vec<_>>(), rows.concat());
    }

    /// Samples of 1 to 7 bits, one, two or three per pixel, unpacked to a byte each with rows that
    /// end mid-byte.
    #[test]
    fn unpacks_sub_byte_samples_to_bytes() {
        for bits in 1u16..8 {
            for spp in [1usize, 3] {
                let (w, h) = (5, 3);
                let max = (1u32 << bits) - 1;
                let rows: Vec<Vec<u32>> =
                    (0..h).map(|r| (0..w * spp).map(|c| (r as u32 * 7 + c as u32 * 5 + 1) % (max + 1)).collect()).collect();
                let codec = packed(bits, spp);
                let DecodingResult::U8(got) = codec.unpack(pack(&rows, bits as usize), w, h).unwrap() else {
                    panic!("{bits} bits: not Byte")
                };
                let want: Vec<u8> = rows.concat().into_iter().map(|v| v as u8).collect();
                assert_eq!(got, want, "{bits} bits, {spp} samples");
            }
        }
    }

    /// Samples of every width, in rows of any length, are those that reading them a bit at a time
    /// gives, and 0 where the packed bytes are cut.
    #[test]
    fn rows_of_every_width_unpack_as_bit_by_bit() {
        fn check<T: Unpacked + PartialEq + std::fmt::Debug>(bits: usize) {
            let noise = |i: usize| ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as u8;
            for per_row in (1..75).chain([512]) {
                let row_bytes = (per_row * bits).div_ceil(8);
                for cut in [0, 1, row_bytes, row_bytes + 3] {
                    let packed: Vec<u8> = (0..(3 * row_bytes).saturating_sub(cut)).map(noise).collect();
                    let bit = |at: usize| packed.get(at / 8).map_or(0, |b| u32::from(b >> (7 - at % 8) & 1));
                    let want: Vec<T> = (0..3 * per_row)
                        .map(|i| i / per_row * row_bytes * 8 + i % per_row * bits)
                        .map(|at| T::of((at..at + bits).fold(0, |v, at| v << 1 | bit(at))))
                        .collect();
                    // Written over whatever a buffer used again holds.
                    let mut got = vec![T::of(1); want.len()];
                    unpack_rows(&packed, &mut got, per_row, bits);
                    assert_eq!(got, want, "{bits} bits, rows of {per_row}, {cut} bytes cut");
                    if bits == 1 && per_row % 8 == 0 {
                        let got: Vec<T> = unpacked_bits(&packed, 3 * row_bytes).unwrap().iter().map(|v| T::of(u32::from(*v))).collect();
                        assert_eq!(got, want, "rows of {per_row}, {cut} bytes cut, into a new buffer");
                    }
                }
            }
        }
        (1..8).for_each(check::<u8>);
        (9..16).for_each(check::<u16>);
        (17..32).for_each(check::<u32>);
    }

    /// Deflate streams of any size decompress to their data, or its first bytes when it goes on past
    /// the chunk's; one that ends short, is cut or has a wrong checksum is an error.
    #[test]
    fn deflate_streams_decompress_up_to_the_chunk() {
        use std::io::Write;
        for (len, period) in [(1usize, 1usize), (300, 7), (70_000, 251), (3_000_000, 3), (200_000, usize::MAX)] {
            let data: Vec<u8> = (0..len).map(|i| ((i % period) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes()[2]).collect();
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(&data).unwrap();
            let raw = z.finish().unwrap();
            for compression in [8, 32946] {
                assert_eq!(decompress(compression, raw.clone(), len).unwrap(), data, "{len} bytes");
                assert_eq!(decompress(compression, raw.clone(), len.div_ceil(2)).unwrap(), data[..len.div_ceil(2)], "{len} bytes, half");
                assert!(decompress(compression, raw.clone(), len + 1).is_err(), "{len} bytes, one short");
                assert!(decompress(compression, raw[..raw.len() / 3].to_vec(), len).is_err(), "{len} bytes, cut");
                let mut wrong = raw.clone();
                *wrong.last_mut().unwrap() ^= 0x55;
                assert!(decompress(compression, wrong, len).is_err(), "{len} bytes, a wrong Adler-32");
            }
        }
        assert!(decompress(8, Vec::new(), 10).is_err());
    }

    /// A little-endian classic TIFF of one strip: `width` x `height` samples of `bits` bits,
    /// `photometric`, its strip `data` as stored under `compression`.
    fn tiff_strip(width: u16, height: u16, bits: u16, compression: u16, photometric: u16, data: &[u8]) -> Vec<u8> {
        tiff_strip_with(width, height, bits, compression, photometric, &[], data)
    }

    /// As [`tiff_strip`], with the tags `more` (numbered above StripByteCounts, in order).
    fn tiff_strip_with(
        width: u16,
        height: u16,
        bits: u16,
        compression: u16,
        photometric: u16,
        more: &[(u16, u16, u32)],
        data: &[u8],
    ) -> Vec<u8> {
        let mut tags: Vec<(u16, u16, u32)> = vec![
            (256, 3, u32::from(width)),
            (257, 3, u32::from(height)),
            (258, 3, u32::from(bits)),
            (259, 3, u32::from(compression)),
            (262, 3, u32::from(photometric)),
            (273, 4, 0),
            (277, 3, 1),
            (278, 3, u32::from(height)),
            (279, 4, data.len() as u32),
        ];
        tags.extend_from_slice(more);
        let data_offset = 8 + 2 + tags.len() as u32 * 12 + 4;
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        b.extend((tags.len() as u16).to_le_bytes());
        for (tag, typ, value) in tags {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend((if tag == 273 { data_offset } else { value }).to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b.extend(data);
        b
    }

    /// The codecs whose tiles a read keeps for their buffers are those that ask for one. The others would hold
    /// a tile for nothing (LZW did), and one missing from the list would no longer reuse any.
    #[cfg(all(feature = "lerc", feature = "lzma", feature = "jxl", feature = "webp"))]
    #[test]
    fn placed_tiles_are_kept_for_the_codecs_that_decode_into_them() {
        let gray: Vec<u8> = (0..64).map(|i| i * 3).collect();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90).encode(&gray, 8, 8, jpeg_encoder::ColorType::Luma).unwrap();
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp).encode(&[7; 8 * 8 * 3], 8, 8, image_webp::ColorType::Rgb8).unwrap();
        let view = lerc_writer::RasterView::new(8, 8, 1, &gray[..]).unwrap();
        let lerc = lerc_writer::encode(view, None, lerc_writer::EncodeOptions::new()).unwrap();
        // 64 zeros, as `xz -0` writes them.
        let xz = vec![
            0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x02, 0x00, 0x21, 0x01, 0x0c, 0x00, 0x00, 0x00, 0x8f,
            0x98, 0x41, 0x9c, 0xe0, 0x00, 0x3f, 0x00, 0x06, 0x5d, 0x00, 0x00, 0x6e, 0x58, 0x46, 0x98, 0x00, 0x00, 0x00, 0x00, 0x02, 0x24,
            0x30, 0x16, 0xa5, 0x7a, 0x54, 0xde, 0x00, 0x01, 0x22, 0x40, 0x9b, 0xb2, 0xe8, 0xf1, 0x1f, 0xb6, 0xf3, 0x7d, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x04, 0x59, 0x5a,
        ];
        let luma =
            zune_core::options::EncoderOptions::new(8, 8, zune_core::colorspace::ColorSpace::Luma, zune_core::bit_depth::BitDepth::Eight);
        let mut jxl = Vec::new();
        crate::drivers::jxl_encoder::JxlSimpleEncoder::new(&gray, luma.set_num_threads(1))
            .with_channels(1, vec![])
            .encode(&mut jxl)
            .unwrap();
        // Eight white rows of CCITT T.6, each the code V0 (1), then the end of the block.
        let fax = vec![0xff, 0x00, 0x10, 0x01];
        let cases = [
            (Codec::Deflate, 1, zlib(&gray)),
            (Codec::Zstd, 1, zrip::compress(&gray, 1).unwrap()),
            (Codec::Jpeg, 1, jpeg),
            (Codec::WebP, 3, webp),
            (Codec::Packed(1), 1, gray.clone()),
            (Codec::CratePacked, 1, fax),
            (Codec::Lerc, 1, lerc),
            (Codec::Jxl, 1, jxl),
            (Codec::Lzma, 1, xz),
            (Codec::Lzw, 1, lzw_encode(&gray)),
            (Codec::Chunky(1), 1, gray.clone()),
            (Codec::Complex(1), 1, gray.clone()),
            (Codec::WhiteIsZero(1), 1, gray.clone()),
        ];
        for (codec, spp, stored) in cases {
            let (bits, compression) = if codec == Codec::CratePacked { (1, 4) } else { (8, 1) };
            let file = tiff_strip(8, 8, bits, compression, 1, &stored);
            let mut dec = Decoder::new(std::io::Cursor::new(file)).unwrap();
            let tables = Arc::new(ChunkTables::read(&mut dec).unwrap());
            let codec = ChunkCodec { codec, sample: Sample::U8, tables, ..packed(bits, spp) };
            let asked = crate::geotiff::SPARE_TILES_ASKED.get();
            codec.read(&mut dec, 0).unwrap_or_else(|e| panic!("{:?}: {e}", codec.codec));
            assert_eq!(crate::geotiff::SPARE_TILES_ASKED.get() > asked, codec.reuses_tiles(), "{:?}", codec.codec);
        }
    }

    /// Bilevel and 2- and 4-bit images are decoded by terrio, a byte per sample, their values as
    /// stored (WhiteIsZero ones too, as libtiff and GDAL read them), uncompressed or compressed.
    /// The `tiff` crate gives such chunks packed; read as they come, each byte would be a pixel.
    #[test]
    fn sub_byte_images_are_read_a_byte_per_sample() {
        let (w, h) = (13u16, 3u16);
        for bits in [1u16, 2, 4] {
            let max = (1u32 << bits) - 1;
            let rows: Vec<Vec<u32>> = (0..h).map(|r| (0..w).map(|c| (u32::from(r) * 5 + u32::from(c) * 3) % (max + 1)).collect()).collect();
            let want: Vec<u8> = rows.concat().into_iter().map(|v| v as u8).collect();
            let raw = pack(&rows, bits as usize);
            for (compression, data) in [(1u16, raw.clone()), (5, lzw_encode(&raw))] {
                for photometric in [1u16, 0] {
                    let file = tiff_strip(w, h, bits, compression, photometric, &data);
                    let mut dec = Decoder::new(std::io::Cursor::new(file)).unwrap();
                    let codec = ChunkCodec::new(&mut dec, usize::MAX, None).unwrap().expect("terrio decodes sub-byte samples");
                    let DecodingResult::U8(got) = codec.read(&mut dec, 0).unwrap() else { panic!("not Byte") };
                    assert_eq!(got, want, "{bits} bits, compression {compression}, photometric {photometric}");
                }
            }
        }
    }

    /// WhiteIsZero UInt16 samples, which the `tiff` crate inverts, are decoded by terrio as stored
    /// (as libtiff gives them to GDAL); uncompressed and PackBits ones whatever their `Predictor`
    /// tag says, libtiff's predictor being a part of the codecs that take one (LZW, Deflate).
    #[test]
    fn white_is_zero_samples_are_read_as_stored_whatever_the_predictor_tag() {
        let (w, h) = (6u16, 2u16);
        let values: Vec<u16> = (0..w * h).map(|i| i * 4099 % 65521).collect();
        let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        // One PackBits literal run: its length less one, then the bytes.
        let packbits: Vec<u8> = [vec![raw.len() as u8 - 1], raw.clone()].concat();
        for (compression, data) in [(1u16, raw), (32773, packbits)] {
            for predictor in [None, Some(2u32)] {
                let more: Vec<(u16, u16, u32)> = predictor.map(|p| (317, 3, p)).into_iter().collect();
                let file = tiff_strip_with(w, h, 16, compression, 0, &more, &data);
                let mut dec = Decoder::new(std::io::Cursor::new(file)).unwrap();
                let codec = ChunkCodec::new(&mut dec, usize::MAX, None).unwrap().expect("terrio decodes WhiteIsZero samples");
                let DecodingResult::U16(got) = codec.read(&mut dec, 0).unwrap() else { panic!("not UInt16") };
                assert_eq!(got, values, "compression {compression}, predictor {predictor:?}");
            }
        }
    }

    #[test]
    fn decompresses_packbits() {
        // A literal run of 3, a repeat of 4, the -128 no-op, a literal of 1.
        let raw = vec![2, 1, 2, 3, 0xFD, 9, 0x80, 0, 7];
        assert_eq!(decompress(32773, raw.clone(), 8).unwrap(), vec![1, 2, 3, 9, 9, 9, 9, 7]);
        // A chunk that ends short is an error; one that would expand further is cut.
        assert!(decompress(32773, raw.clone(), 9).is_err());
        assert_eq!(decompress(32773, raw, 4).unwrap(), vec![1, 2, 3, 9]);
    }

    /// The floating-point predictor (3) is undone for Float16, Float32 and Float64 samples, one to
    /// four per pixel, in rows of 1 to 513 pixels, each against the values the rows were built from.
    #[test]
    fn floating_point_predictor_is_undone_for_every_sample_size_and_count() {
        let cases = [Sample::F16, Sample::F32, Sample::F64].into_iter().flat_map(|s| (1..=4).map(move |p| (s, p)));
        for ((sample, spp), w) in cases.flat_map(|c| [1, 2, 7, 33, 513].map(|w| (c, w))) {
            let (size, rows) = (sample.size(), 3);
            let wc = w * spp;
            let bits = (size * 8) as u16;
            let codec = ChunkCodec { codec: Codec::Lzma, sample, spp, predictor: 3, bits, ..packed(8, spp) };
            // Samples of arbitrary bytes, most significant first.
            let mut seed = 0x9E37_79B9u32;
            let mut next = move || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            };
            let values: Vec<Vec<u8>> = (0..rows * wc).map(|_| (0..size).map(|_| next()).collect()).collect();
            let (mut stored, mut expected) = (Vec::new(), Vec::new());
            for row in values.chunks(wc) {
                // The row as byte planes, then differenced at the distance of a pixel's samples.
                let planes: Vec<u8> = (0..size).flat_map(|b| row.iter().map(move |v| v[b])).collect();
                stored.extend((0..planes.len()).map(|i| if i < spp { planes[i] } else { planes[i].wrapping_sub(planes[i - spp]) }));
                for v in row {
                    expected.extend(if cfg!(target_endian = "little") { v.iter().rev().copied().collect::<Vec<u8>>() } else { v.clone() });
                }
            }
            codec.unpredict(&mut stored, w).unwrap();
            assert_eq!(stored, expected, "{sample:?} with {spp} samples, {w} pixels");
        }
    }

    #[test]
    fn floating_point_predictor_is_undone() {
        let codec = ChunkCodec {
            codec: Codec::Lzma,
            tables: Arc::default(),
            tiled: false,
            chunk: (2, 1),
            spp: 1,
            sample: Sample::F32,
            big_endian: false,
            predictor: 3,
            bits: 32,
            lsb_first: false,
            lerc_wrapper: 0,
            lerc_alpha: false,
            jpeg_tables: Vec::new(),
            ycbcr: false,
            white_is_zero: false,
            limit: usize::MAX,
        };
        // 1.5 and -2.0, as byte planes (most significant first), then differenced.
        let (a, b) = (1.5f32.to_be_bytes(), (-2.0f32).to_be_bytes());
        let planes = [a[0], b[0], a[1], b[1], a[2], b[2], a[3], b[3]];
        let mut row: Vec<u8> = (0..8).map(|i| if i == 0 { planes[0] } else { planes[i].wrapping_sub(planes[i - 1]) }).collect();
        codec.unpredict(&mut row, 2).unwrap();
        let values: Vec<f32> = row.as_chunks::<4>().0.iter().map(|c| f32::from_ne_bytes(*c)).collect();
        assert_eq!(values, [1.5, -2.0]);
    }
}
