// SPDX-FileCopyrightText: Copyright (c) 2021  The Blosc Developers <blosc@blosc.org>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   c-blosc v1.21.6:
//     blosc/blosc.c (the chunk format and the default block size)
//
// `blosclz_compress` is original: a greedy hash matcher written for this file, which writes the
// BloscLZ (FastLZ) stream format that the decoder in `zarr.rs` (translated from c-blosc's
// blosclz.c, itself based on FastLZ) reads. No code of blosclz.c or FastLZ is in it.

//! The chunk encodings of GDAL's Zarr creation options beyond Deflate and Zstandard: `COMPRESS=BLOSC`
//! (`BLOSC_CNAME`, `BLOSC_CLEVEL`, `BLOSC_SHUFFLE`, `BLOSC_BLOCKSIZE`) and `COMPRESS=LZ4`
//! (`LZ4_ACCELERATION`, Zarr v2 only, as in GDAL), and `BLOCKSIZE`, the chunk shape.
//!
//! A Blosc chunk is written in format version 2, as GDAL's c-blosc does: a 16-byte header, the
//! offsets of its blocks, and for each block one stream per byte of the element (when the block is
//! split) or one stream. The default block size follows c-blosc's rules for the compressor and
//! level. The streams are encoded by the pure-Rust encoders of this crate: LZ4 (and LZ4HC, written
//! as LZ4: a valid stream, larger than the high-compression encoder's), Deflate, Zstandard and a
//! greedy BloscLZ, so a chunk is as GDAL's decodes but its bytes are not the same.

use super::*;

/// Blosc's compressors that terrio writes (its snappy is not written: terrio does not read it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Cname {
    Blosclz,
    Lz4,
    Lz4hc,
    Zlib,
    Zstd,
}

impl Cname {
    fn name(self) -> &'static str {
        match self {
            Cname::Blosclz => "blosclz",
            Cname::Lz4 => "lz4",
            Cname::Lz4hc => "lz4hc",
            Cname::Zlib => "zlib",
            Cname::Zstd => "zstd",
        }
    }

    /// The compressor's code in a chunk header's flags.
    fn code(self) -> u8 {
        match self {
            Cname::Blosclz => 0,
            Cname::Lz4 | Cname::Lz4hc => 1,
            Cname::Zlib => 3,
            Cname::Zstd => 4,
        }
    }

    /// The compressors for high compression ratios, which get larger blocks.
    fn high_ratio(self) -> bool {
        matches!(self, Cname::Lz4hc | Cname::Zlib | Cname::Zstd)
    }
}

/// `BLOSC_SHUFFLE`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Shuffle {
    None,
    Byte,
    Bit,
}

/// A Blosc compressor's parameters.
#[derive(Debug, Clone)]
pub(super) struct Blosc {
    cname: Cname,
    clevel: u32,
    shuffle: Shuffle,
    /// The block size given (0: chosen from the compressor and level).
    blocksize: u32,
}

/// The value of the creation option `key` (the last one given, the key in any case).
fn opt<'a>(co: &'a [(String, String)], key: &str) -> Option<&'a str> {
    co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// The integer value of the creation option `key` in `min..=max`, or `default` when it is not given.
fn int_opt(co: &[(String, String)], key: &str, min: u32, max: u32, default: u32) -> Result<u32> {
    match opt(co, key) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| Error::InvalidArgument(format!("invalid {key} '{v}' ({min} to {max})"))),
    }
}

/// The compressor for GDAL's `COMPRESS` value `name` when it is `BLOSC` or `LZ4` (read with its
/// options in `co`); `None` for another one. A bad option value is an error, before anything is
/// written; the options of the codecs not chosen are not read.
pub(super) fn compressor(name: Option<&str>, co: &[(String, String)], version: Version) -> Result<Option<Compressor>> {
    let v3 = version == Version::V3;
    match name.map(str::to_ascii_uppercase).as_deref() {
        Some("BLOSC") => {
            let cname = match opt(co, "BLOSC_CNAME").map(|v| v.trim().to_ascii_lowercase()).as_deref() {
                None | Some("lz4") => Cname::Lz4,
                Some("lz4hc") => Cname::Lz4hc,
                Some("blosclz") => Cname::Blosclz,
                Some("zlib") => Cname::Zlib,
                Some("zstd") => Cname::Zstd,
                Some(other) => {
                    return Err(Error::InvalidArgument(format!(
                        "BLOSC_CNAME '{other}' is not supported (lz4, lz4hc, blosclz, zlib, zstd)"
                    )));
                }
            };
            let clevel = int_opt(co, "BLOSC_CLEVEL", 1, 9, 5)?;
            let shuffle = match opt(co, "BLOSC_SHUFFLE").map(|v| v.trim().to_ascii_uppercase()).as_deref() {
                None | Some("BYTE") | Some("1") => Shuffle::Byte,
                Some("NONE") | Some("0") => Shuffle::None,
                Some("BIT") | Some("2") => Shuffle::Bit,
                Some(other) => return Err(Error::InvalidArgument(format!("BLOSC_SHUFFLE '{other}' is not supported (NONE, BYTE, BIT)"))),
            };
            let blocksize = int_opt(co, "BLOSC_BLOCKSIZE", 0, i32::MAX as u32, 0)?;
            // Chunks are compressed in parallel by terrio's own pool: the thread count is checked, not used.
            if let Some(n) = opt(co, "BLOSC_NUM_THREADS")
                && !n.trim().eq_ignore_ascii_case("ALL_CPUS")
                && n.trim().parse::<u32>().ok().filter(|n| *n >= 1).is_none()
            {
                return Err(Error::InvalidArgument(format!("invalid BLOSC_NUM_THREADS '{n}' (a count, or ALL_CPUS)")));
            }
            let b = Blosc { cname, clevel, shuffle, blocksize };
            let meta = if v3 { b.meta_v3(None) } else { b.meta_v2() };
            Ok(Some((Some((Codec::Blosc, clevel)), meta, Some(b))))
        }
        Some("LZ4") if v3 => {
            Err(Error::InvalidArgument("COMPRESS=LZ4 is not supported with Zarr v3 (GDAL does not write it either)".into()))
        }
        Some("LZ4") => {
            let acceleration = int_opt(co, "LZ4_ACCELERATION", 1, i32::MAX as u32, 1)?;
            Ok(Some((Some((Codec::Lz4, acceleration)), json!({"id": "lz4", "acceleration": acceleration}), None)))
        }
        _ => Ok(None),
    }
}

impl Blosc {
    /// The `compressor` of a Zarr v2 array, as numcodecs' Blosc codec takes it (the shuffle as its
    /// number: GDAL writes the option's text, which numcodecs does not read).
    fn meta_v2(&self) -> Value {
        let shuffle = match self.shuffle {
            Shuffle::None => 0,
            Shuffle::Byte => 1,
            Shuffle::Bit => 2,
        };
        json!({"id": "blosc", "cname": self.cname.name(), "clevel": self.clevel, "shuffle": shuffle, "blocksize": self.blocksize})
    }

    /// The `blosc` codec of a Zarr v3 array of elements of `typesize` bytes (none: left out; it is
    /// also left out of an array that is not shuffled).
    pub(super) fn meta_v3(&self, typesize: Option<usize>) -> Value {
        let shuffle = match self.shuffle {
            Shuffle::None => "noshuffle",
            Shuffle::Byte => "shuffle",
            Shuffle::Bit => "bitshuffle",
        };
        let mut c = json!({"cname": self.cname.name(), "clevel": self.clevel, "shuffle": shuffle, "blocksize": self.blocksize});
        // As GDAL writes it: the element size is not needed without a shuffle.
        if let (Some(t), false) = (typesize, self.shuffle == Shuffle::None) {
            c["typesize"] = json!(t);
        }
        json!({"name": "blosc", "configuration": c})
    }

    /// Whether a block is one stream rather than one per byte of the element: Zstandard's is.
    fn whole_blocks(&self) -> bool {
        self.cname == Cname::Zstd
    }

    /// The block size for a chunk of `nbytes` of elements of `ts` bytes: the size given, or c-blosc's
    /// default for the compressor and level.
    fn block_size(&self, nbytes: usize, ts: usize) -> usize {
        const L1: usize = 32 * 1024;
        let mut bs = nbytes;
        if self.blocksize > 0 {
            bs = (self.blocksize as usize).max(128);
        } else if nbytes >= L1 {
            let hcr = self.cname.high_ratio();
            bs = if hcr { 2 * L1 } else { L1 };
            bs = match self.clevel {
                1 => bs / 2,
                2 => bs,
                3 => bs * 2,
                4 | 5 => bs * 4,
                6..=8 => bs * 8,
                _ if hcr => bs * 16,
                _ => bs * 8,
            };
            if !self.whole_blocks() {
                // Split blocks hold a stream per byte of the element.
                bs = (bs * ts).clamp(64 * 1024, (256 * 1024 * ts).min(1 << 20));
            }
        }
        bs = bs.min(nbytes);
        if bs > ts { bs / ts * ts } else { bs }
    }

    /// `data`, elements of `typesize` bytes, as a Blosc chunk.
    pub(super) fn compress(&self, data: &[u8], typesize: usize) -> Result<Vec<u8>> {
        let nbytes = data.len();
        let ts = typesize.clamp(1, 255);
        let mut flags = self.cname.code() << 5;
        if self.whole_blocks() {
            flags |= 0x10;
        }
        match self.shuffle {
            Shuffle::Byte if ts > 1 => flags |= 0x01,
            Shuffle::Bit => flags |= 0x04,
            _ => {}
        }
        let header = |flags: u8, bs: usize, cbytes: usize| {
            let mut h = [2, 1, flags, ts as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            h[4..8].copy_from_slice(&(nbytes as u32).to_le_bytes());
            h[8..12].copy_from_slice(&(bs as u32).to_le_bytes());
            h[12..16].copy_from_slice(&(cbytes as u32).to_le_bytes());
            h
        };
        // The chunk's buffer, allocated once (fallibly) at the most it can hold: a chunk that does not
        // shrink is stored in it, with no second copy.
        let mut out = Vec::new();
        crate::dataset::fallible::reserve(&mut out, nbytes + 16, "a Blosc chunk")?;
        // Stored, as c-blosc does for a chunk too small to compress or that does not shrink.
        let stored = |mut out: Vec<u8>, bs: usize| {
            out.clear();
            out.extend_from_slice(&header(flags | 0x02, bs, nbytes + 16));
            out.extend_from_slice(data);
            out
        };
        if nbytes < 128 || u32::try_from(nbytes).is_err() {
            return Ok(stored(out, nbytes));
        }
        let bs = self.block_size(nbytes, ts);
        let nblocks = nbytes.div_ceil(bs);
        out.extend_from_slice(&header(flags, bs, 0));
        out.resize(16 + 4 * nblocks, 0);
        let mut scratch = crate::dataset::fallible::filled(bs, 0u8, "a Blosc block")?;
        for (j, block) in data.chunks(bs).enumerate() {
            let size = block.len();
            let shuffled: &[u8] = match self.shuffle {
                Shuffle::Byte if ts > 1 => {
                    byte_shuffle(block, &mut scratch[..size], ts);
                    &scratch[..size]
                }
                // Format version 2 leaves a block whose elements are not a multiple of 8 as it is.
                Shuffle::Bit if size >= ts && (size / ts).is_multiple_of(8) => {
                    bit_shuffle(block, &mut scratch[..size], ts);
                    &scratch[..size]
                }
                _ => block,
            };
            // The split of c-blosc's decoder (and terrio's): the flags, the element size, and a
            // whole block.
            let split = flags & 0x10 == 0 && ts <= 16 && bs / ts >= 128 && size == bs;
            let neblock = size / if split { ts } else { 1 };
            let at = out.len();
            out[16 + 4 * j..][..4].copy_from_slice(&(at as u32).to_le_bytes());
            for part in shuffled.chunks_exact(neblock) {
                let c = self.stream(part)?;
                // A stream that does not shrink is stored.
                let stream = match &c {
                    Some(c) if c.len() < neblock => &c[..],
                    _ => part,
                };
                // A chunk no smaller than its data is stored whole: out never outgrows its buffer.
                if out.len() + 4 + stream.len() >= nbytes + 16 {
                    return Ok(stored(out, bs));
                }
                out.extend_from_slice(&(stream.len() as u32).to_le_bytes());
                out.extend_from_slice(stream);
            }
        }
        let cbytes = out.len();
        out[12..16].copy_from_slice(&(cbytes as u32).to_le_bytes());
        out.shrink_to_fit();
        Ok(out)
    }

    /// The bytes one call of [`Blosc::compress`] holds besides its data, for a chunk of `nbytes` of
    /// elements of `typesize` bytes: the chunk's buffer, and a block and a stream.
    pub(super) fn peak_bytes(&self, nbytes: usize, typesize: usize) -> usize {
        nbytes.saturating_add(self.block_size(nbytes, typesize.clamp(1, 255)).saturating_mul(2))
    }

    /// One stream of a block, by the chunk's compressor.
    fn stream(&self, part: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(Some(match self.cname {
            Cname::Blosclz => return blosclz_compress(part),
            Cname::Lz4 | Cname::Lz4hc => lz4_flex::block::compress(part),
            Cname::Zlib => {
                let level =
                    crate::deflate_compress::Level::new(self.clevel).ok_or_else(|| bad(format!("Deflate level {}", self.clevel)))?;
                crate::deflate_compress::zlib_compress(part, level)
            }
            Cname::Zstd => {
                let level = zstd_level(self.clevel);
                crate::zstandard::compress(part, level).map_err(|e| bad(format!("Blosc zstd: {e}")))?
            }
        }))
    }
}

/// Zstandard's level for a Blosc level, as c-blosc 1.21 maps it (checked against the chunks of GDAL
/// 3.13.3, whose Blosc gives level 15 for 8): 1, 3, 5, ... 15 for the levels 1 to 8, and 22 for 9.
fn zstd_level(clevel: u32) -> i32 {
    if clevel >= 9 { 22 } else { 2 * clevel as i32 - 1 }
}

/// Blosc's byte shuffle: byte `k` of element `e` of `src` goes to byte `e` of plane `k` of `dst`;
/// the bytes past the last whole element are copied.
fn byte_shuffle(src: &[u8], dst: &mut [u8], ts: usize) {
    let n = src.len() / ts;
    for k in 0..ts {
        let plane = &mut dst[k * n..(k + 1) * n];
        for (d, e) in plane.iter_mut().zip(src.chunks_exact(ts)) {
            *d = e[k];
        }
    }
    dst[n * ts..].copy_from_slice(&src[n * ts..]);
}

/// Blosc's bit shuffle over a multiple of 8 elements: bit `kk` of byte `j` of element `i` goes to bit
/// `(j * 8 + kk) * n + i` of `dst` (least significant bit first); the bytes past the last whole
/// element are copied. The inverse of `bit_unshuffle`.
fn bit_shuffle(src: &[u8], dst: &mut [u8], ts: usize) {
    let n = src.len() / ts;
    let row = n / 8;
    for j in 0..ts {
        for g in 0..row {
            let word = u64::from_le_bytes(std::array::from_fn(|e| src[(8 * g + e) * ts + j]));
            let bits = transpose_bits_8x8(word).to_le_bytes();
            for (kk, b) in bits.iter().enumerate() {
                dst[(j * 8 + kk) * row + g] = *b;
            }
        }
    }
    dst[n * ts..].copy_from_slice(&src[n * ts..]);
}

/// A BloscLZ stream (a FastLZ variant): literal runs of up to 32 bytes, and matches of at least 4
/// bytes at distances up to 8191 found by a hash of 4 bytes, taking the first. A stream starts and
/// ends with literals, as c-blosc's decoder requires. `None` when the stream would not be shorter
/// than `src`: its buffer is allocated once, fallibly, at that length.
fn blosclz_compress(src: &[u8]) -> Result<Option<Vec<u8>>> {
    const MAX_DISTANCE: usize = 8190;
    const HASH_BITS: u32 = 13;
    let n = src.len();
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, n, "a BloscLZ stream")?;
    // The bytes of the literal runs of `run` bytes.
    let literal_bytes = |run: usize| run + run.div_ceil(32);
    let literals = |out: &mut Vec<u8>, run: &[u8]| {
        for part in run.chunks(32) {
            out.push((part.len() - 1) as u8);
            out.extend_from_slice(part);
        }
    };
    let mut table = crate::dataset::fallible::filled(1 << HASH_BITS, 0u32, "a BloscLZ table")?;
    let (mut ip, mut anchor) = (0usize, 0usize);
    // A match leaves at least the last byte to a literal run: c-blosc refuses a stream ending in a match.
    while ip + 5 <= n {
        let word = u32::from_le_bytes([src[ip], src[ip + 1], src[ip + 2], src[ip + 3]]);
        let h = (word.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize;
        let cand = table[h] as usize;
        table[h] = ip as u32 + 1;
        if cand > 0 {
            let c = cand - 1;
            let dist = ip - c;
            if dist <= MAX_DISTANCE && src[c..c + 4] == src[ip..ip + 4] {
                let mut len = 4;
                while ip + len + 1 < n && src[c + len] == src[ip + len] {
                    len += 1;
                }
                let (v, d) = (len - 3, dist - 1);
                let match_bytes = if v < 6 { 2 } else { 3 + (v - 6) / 255 };
                if out.len() + literal_bytes(ip - anchor) + match_bytes >= n {
                    return Ok(None);
                }
                literals(&mut out, &src[anchor..ip]);
                if v < 6 {
                    out.push(((v + 1) << 5) as u8 | (d >> 8) as u8);
                } else {
                    out.push((7 << 5) as u8 | (d >> 8) as u8);
                    let mut rest = v - 6;
                    while rest >= 255 {
                        out.push(255);
                        rest -= 255;
                    }
                    out.push(rest as u8);
                }
                out.push(d as u8);
                ip += len;
                anchor = ip;
                continue;
            }
        }
        ip += 1;
    }
    if out.len() + literal_bytes(n - anchor) >= n {
        return Ok(None);
    }
    literals(&mut out, &src[anchor..]);
    Ok(Some(out))
}

/// GDAL's `BLOCKSIZE`: the chunk size along each dimension, `[Y, X]` or, with several bands,
/// `[Band, Y, X]` (one value for each of the `defaults`, those of the array); a 0 is the default of
/// that dimension. `None` when not given. Refused: a count of values other than the array's, a
/// value that is not a number, and a chunk over 1 GiB (`bytes` the size of an element).
pub(super) fn block_shape(value: Option<&str>, defaults: &[usize], bytes: usize) -> Result<Option<Vec<usize>>> {
    let Some(v) = value else { return Ok(None) };
    let sizes = v
        .split(',')
        .map(|s| s.trim().parse::<u32>().map(|n| n as usize))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| Error::InvalidArgument(format!("invalid BLOCKSIZE '{v}' (a comma-separated list of chunk sizes)")))?;
    if sizes.len() != defaults.len() {
        return Err(Error::InvalidArgument(format!("BLOCKSIZE '{v}' has {} values, {} expected", sizes.len(), defaults.len())));
    }
    // A 0 is the default of its dimension (the array's size, at most 256; a band: 1).
    let total = sizes.iter().zip(defaults).map(|(s, d)| if *s > 0 { *s } else { *d }).try_fold(bytes, |a, s| a.checked_mul(s));
    if total.is_none_or(|b| b > 1 << 30) {
        return Err(Error::InvalidArgument(format!("BLOCKSIZE '{v}': a chunk of more than 1 GiB")));
    }
    Ok(Some(sizes))
}

/// terrio's `SHARD_SIZE` (Zarr v3): the shard shape, `[Y, X]` or, with several bands, `[Band, Y,
/// X]`, as one value for each dimension (as `BLOCKSIZE`), named ones (`y=4096,x=4096,band=4`, as
/// terrazarr's `--shard-size`), or one size for Y and X. A 0, or a dimension not named or not given
/// by one size, is the chunk of that dimension. `None` when not given, empty or `NONE` (as
/// `OVERVIEW_LEVELS`). Refused: a count of values other than the array's, an unknown name, a name
/// given twice (`band` and `bands` are one), and a value that is not a number, a band's on a 2-D
/// array included.
pub(super) fn shard_shape(value: Option<&str>, nd: usize) -> Result<Option<Vec<usize>>> {
    let Some(v) = value.filter(|v| !v.trim().is_empty() && !v.trim().eq_ignore_ascii_case("NONE")) else { return Ok(None) };
    let invalid = || Error::InvalidArgument(format!("invalid SHARD_SIZE '{v}' (a size, or one for each dimension, as BLOCKSIZE)"));
    let number = |s: &str| s.trim().parse::<u32>().map(|n| n as usize).map_err(|_| invalid());
    let parts: Vec<&str> = v.split(',').collect();
    if parts.iter().any(|p| p.contains('=')) {
        let mut shape = vec![0; nd];
        let mut named: Vec<&str> = Vec::new();
        for p in parts {
            let (name, n) = p.split_once('=').ok_or_else(invalid)?;
            let name = match name.trim().to_ascii_lowercase().as_str() {
                "y" => "y",
                "x" => "x",
                "band" | "bands" => "band",
                _ => return Err(invalid()),
            };
            if named.contains(&name) {
                return Err(Error::InvalidArgument(format!("SHARD_SIZE '{v}' gives the size of {name} twice")));
            }
            named.push(name);
            let d = match name {
                "y" => nd - 2,
                "x" => nd - 1,
                _ if nd == 3 => 0,
                // A 2-D array has no band dimension: the size of its one band is that of every
                // band, as with several, rather than a refusal the band count would decide.
                _ => {
                    number(n)?;
                    continue;
                }
            };
            shape[d] = number(n)?;
        }
        return Ok(Some(shape));
    }
    let sizes = parts.into_iter().map(number).collect::<Result<Vec<_>>>()?;
    match sizes.len() {
        1 => Ok(Some((0..nd).map(|d| if d + 2 >= nd { sizes[0] } else { 0 }).collect())),
        n if n == nd => Ok(Some(sizes)),
        n => Err(Error::InvalidArgument(format!("SHARD_SIZE '{v}' has {n} values, 1 or {nd} expected"))),
    }
}

/// The shard of an array of `shape` and `chunks` for a `SHARD_SIZE` of `requested` (see
/// [`shard_shape`]): a 0 is the chunk; a size past the array's, the array's rounded up to chunks.
/// Refused: a size within the array's that is not a multiple of its dimension's chunk. A size past
/// the array's is clamped first, as an overview's chunk can be smaller than the full resolution's
/// (its own size), of which the size given is a multiple: [`write_with`](super::write_with)
/// refuses a size that is not a multiple of the full resolution's chunks.
pub(super) fn level_shard(requested: &[usize], shape: &[usize], chunks: &[usize]) -> Result<Vec<usize>> {
    (0..shape.len())
        .map(|d| {
            let c = chunks[d];
            let n = if requested[d] == 0 { c } else { requested[d] };
            let n = n.min(shape[d].div_ceil(c).max(1) * c);
            if n % c != 0 {
                return Err(Error::InvalidArgument(format!(
                    "SHARD_SIZE: {} is not a multiple of the chunk size {c} of its dimension (BLOCKSIZE)",
                    requested[d]
                )));
            }
            Ok(n)
        })
        .collect()
}

/// A Zarr v3 shard of its inner chunks (`None`: absent), in C order, with the index at the end:
/// the `(offset, length)` of each chunk as `u64` little-endian (an absent one: both `u64::MAX`),
/// then the index's CRC32C (little-endian), as zarr-python's `sharding_indexed` codec writes it.
pub(super) fn shard(chunks: &[Option<Vec<u8>>]) -> Vec<u8> {
    let data: usize = chunks.iter().flatten().map(Vec::len).sum();
    let mut out = Vec::with_capacity(data + chunks.len() * 16 + 4);
    let mut index = Vec::with_capacity(chunks.len() * 16);
    for c in chunks {
        let (offset, length) = match c {
            Some(c) => {
                let at = out.len() as u64;
                out.extend_from_slice(c);
                (at, c.len() as u64)
            }
            None => (u64::MAX, u64::MAX),
        };
        index.extend_from_slice(&offset.to_le_bytes());
        index.extend_from_slice(&length.to_le_bytes());
    }
    let checksum = crc32c(&index);
    out.extend_from_slice(&index);
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}

/// CRC-32C (Castagnoli, the reflected polynomial 0x82F63B78), as Zarr v3's `crc32c` codec computes it.
pub(super) fn crc32c(bytes: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    !bytes.iter().fold(!0u32, |c, &b| table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CRC-32C of the standard check input, and of nothing.
    #[test]
    fn crc32c_gives_the_castagnoli_checksum() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    /// `SHARD_SIZE`: one size for Y and X, one for each dimension, or named ones; a 0 the chunk.
    #[test]
    fn shard_size_accepts_one_size_per_dimension_or_named_sizes() {
        for absent in [None, Some(""), Some(" "), Some("NONE"), Some("none")] {
            assert_eq!(shard_shape(absent, 2).unwrap(), None, "{absent:?}");
        }
        assert_eq!(shard_shape(Some("4096"), 2).unwrap(), Some(vec![4096, 4096]));
        assert_eq!(shard_shape(Some("4096"), 3).unwrap(), Some(vec![0, 4096, 4096]));
        assert_eq!(shard_shape(Some("4, 512,0"), 3).unwrap(), Some(vec![4, 512, 0]));
        assert_eq!(shard_shape(Some("y=8192,x=4096,band=4"), 3).unwrap(), Some(vec![4, 8192, 4096]));
        assert_eq!(shard_shape(Some("X=512"), 2).unwrap(), Some(vec![0, 512]));
        assert_eq!(shard_shape(Some("y=512,band=4"), 2).unwrap(), Some(vec![512, 0]));
        for bad in ["x", "1,2,3", "z=4", "y=a", "-1", "y", "y=512,band=abc", "band=-1", "y=512,Y=1024", "band=2,bands=4"] {
            assert!(shard_shape(Some(bad), 2).is_err(), "{bad}");
        }
        assert_eq!(level_shard(&[0, 512, 512], &[3, 1000, 300], &[1, 256, 256]).unwrap(), vec![1, 512, 512]);
        assert_eq!(level_shard(&[4, 4096, 4096], &[3, 100, 300], &[1, 100, 256]).unwrap(), vec![3, 100, 512]);
        assert!(level_shard(&[0, 300], &[1000, 1000], &[256, 256]).is_err());
    }

    /// A shard holds its chunks in order, then their offsets and lengths (absent: `u64::MAX`), then
    /// the index's CRC32C.
    #[test]
    fn shards_index_their_chunks_and_checksum_the_index() {
        let s = shard(&[Some(vec![1, 2, 3]), None, Some(vec![9])]);
        assert_eq!(&s[..4], &[1, 2, 3, 9]);
        let index = &s[4..4 + 48];
        let pair = |i: usize| {
            let at = |o: usize| u64::from_le_bytes(index[i * 16 + o..i * 16 + o + 8].try_into().unwrap());
            (at(0), at(8))
        };
        assert_eq!([pair(0), pair(1), pair(2)], [(0, 3), (u64::MAX, u64::MAX), (3, 1)]);
        assert_eq!(&s[52..], &crc32c(index).to_le_bytes());
        assert_eq!(s.len(), 56);
    }

    fn blosc(cname: Cname, clevel: u32, shuffle: Shuffle, blocksize: u32) -> Blosc {
        Blosc { cname, clevel, shuffle, blocksize }
    }

    /// Samples with structure and noise, `n` elements of `ts` bytes.
    fn samples(n: usize, ts: usize) -> Vec<u8> {
        let mut state = 12345u32;
        (0..n * ts)
            .map(|i| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let e = i / ts;
                if i % ts == 0 { ((e / 3) as u8).wrapping_add((state >> 29) as u8) } else { (e / (ts * 40 + 1)) as u8 }
            })
            .collect()
    }

    /// Every compressor, shuffle, element size and block size writes a chunk that terrio's Blosc decoder reads back.
    #[test]
    fn blosc_chunks_decode_to_their_samples() {
        for cname in [Cname::Blosclz, Cname::Lz4, Cname::Lz4hc, Cname::Zlib, Cname::Zstd] {
            for shuffle in [Shuffle::None, Shuffle::Byte, Shuffle::Bit] {
                for ts in [1usize, 2, 4, 8] {
                    // Sizes under the minimum, a block, several blocks with a short one, and elements not a multiple of 8.
                    for (n, blocksize) in [(30, 0), (700, 0), (20_000, 0), (1000, 1024), (1003, 4096), (4096, 100)] {
                        let data = samples(n, ts);
                        let chunk = blosc(cname, 5, shuffle, blocksize).compress(&data, ts).unwrap();
                        assert_eq!(chunk.len(), u32::from_le_bytes(chunk[12..16].try_into().unwrap()) as usize);
                        let back = blosc_decompress(&chunk, data.len()).unwrap();
                        assert!(back == data, "{cname:?} {shuffle:?} typesize {ts} {n} elements, block size {blocksize}");
                    }
                }
            }
        }
    }

    /// Data that does not compress is stored, as the chunk (not a stream) in c-blosc, and read back.
    #[test]
    fn blosc_stores_what_does_not_shrink() {
        let mut state = 7u64;
        let data: Vec<u8> = (0..4096)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect();
        let chunk = blosc(Cname::Lz4, 5, Shuffle::Byte, 0).compress(&data, 2).unwrap();
        assert_eq!(chunk[2] & 0x02, 0x02);
        assert_eq!(chunk.len(), data.len() + 16);
        assert_eq!(blosc_decompress(&chunk, data.len()).unwrap(), data);
    }

    /// The default block size of GDAL 3.13.3's c-blosc, for chunks of 1024 x 1024 elements (the sizes
    /// it wrote), a 180 x 100 chunk and a 8 x 8 chunk.
    #[test]
    fn default_block_sizes_are_those_of_c_blosc() {
        // (compressor, level, element size, chunk bytes, block size)
        let cases = [
            (Cname::Lz4, 1, 1, 1 << 20, 65536),
            (Cname::Lz4, 5, 1, 1 << 20, 131072),
            (Cname::Lz4, 9, 1, 1 << 20, 262144),
            (Cname::Lz4, 3, 2, 2 << 20, 131072),
            (Cname::Lz4, 5, 2, 2 << 20, 262144),
            (Cname::Lz4, 2, 4, 4 << 20, 131072),
            (Cname::Lz4, 9, 4, 4 << 20, 1 << 20),
            (Cname::Lz4, 6, 8, 8 << 20, 1 << 20),
            (Cname::Lz4, 1, 8, 8 << 20, 131072),
            (Cname::Lz4hc, 3, 1, 1 << 20, 131072),
            (Cname::Lz4hc, 9, 1, 1 << 20, 262144),
            (Cname::Lz4hc, 1, 8, 8 << 20, 262144),
            (Cname::Zlib, 1, 4, 4 << 20, 131072),
            (Cname::Zlib, 4, 4, 4 << 20, 1 << 20),
            (Cname::Zlib, 9, 1, 1 << 20, 262144),
            (Cname::Zlib, 9, 2, 2 << 20, 524288),
            (Cname::Blosclz, 4, 4, 4 << 20, 524288),
            (Cname::Zstd, 1, 2, 2 << 20, 32768),
            (Cname::Zstd, 3, 4, 4 << 20, 131072),
            (Cname::Zstd, 6, 1, 1 << 20, 524288),
            (Cname::Zstd, 9, 4, 4 << 20, 1 << 20),
            (Cname::Lz4, 1, 2, 36000, 36000),
            (Cname::Lz4, 1, 4, 72000, 65536),
            (Cname::Zstd, 1, 2, 36000, 32768),
            (Cname::Zstd, 5, 2, 36000, 36000),
            (Cname::Lz4, 5, 8, 7200, 7200),
        ];
        for (cname, level, ts, nbytes, bs) in cases {
            assert_eq!(
                blosc(cname, level, Shuffle::Byte, 0).block_size(nbytes, ts),
                bs,
                "{cname:?} level {level} typesize {ts} {nbytes} bytes"
            );
        }
        // A given size is used, to a multiple of the element size and at most the chunk.
        assert_eq!(blosc(Cname::Lz4, 5, Shuffle::Byte, 8192).block_size(131072, 2), 8192);
        assert_eq!(blosc(Cname::Lz4, 5, Shuffle::Byte, 10_000_000).block_size(131072, 2), 131072);
        assert_eq!(blosc(Cname::Lz4, 5, Shuffle::Byte, 1001).block_size(131072, 4), 1000);
    }

    /// The BloscLZ encoder's streams decode to their input, for runs, long matches and distances up to the limit.
    #[test]
    fn blosclz_streams_decode_to_their_input() {
        let mut data = b"abcabcabcabcabcabc".to_vec();
        data.extend((0..9000u32).map(|i| (i * i % 251) as u8));
        data.extend(std::iter::repeat_n(7u8, 1000));
        data.extend_from_slice(&data.clone()[..8000]);
        for len in [0usize, 1, 3, 31, 32, 33, 100, data.len()] {
            let src = &data[..len];
            if src.is_empty() {
                continue;
            }
            // A stream that would not be shorter than its input is not written.
            if let Some(stream) = blosclz_compress(src).unwrap() {
                assert!(stream.len() < len);
                assert_eq!(blosclz_decompress(&stream, len).unwrap(), src, "{len} bytes");
            }
        }
        assert!(blosclz_compress(&data).unwrap().unwrap().len() < data.len() / 2);
        assert_eq!(blosclz_compress(&[1, 2, 3, 4, 5, 6, 7]).unwrap(), None);
        // c-blosc refuses a stream whose last operation is a match: the last is a literal run, and
        // the first too, whatever the input's end.
        let mut compressed = 0;
        for len in 5..60 {
            let src: Vec<u8> = (0..len).map(|i| (i % 5) as u8).collect();
            let Some(stream) = blosclz_compress(&src).unwrap() else { continue };
            compressed += 1;
            let (mut at, mut last_literal) = (0, false);
            while at < stream.len() {
                let ctrl = stream[at] as usize;
                if ctrl < 32 {
                    at += ctrl + 2;
                    last_literal = true;
                } else {
                    at += if ctrl >> 5 == 7 {
                        let mut k = at + 1;
                        while stream[k] == 255 {
                            k += 1;
                        }
                        k + 2 - at
                    } else {
                        2
                    };
                    last_literal = false;
                }
            }
            assert!(last_literal && at == stream.len() && stream[0] < 32, "{len} bytes: {stream:?}");
            assert_eq!(blosclz_decompress(&stream, len).unwrap(), src);
        }
        assert!(compressed > 30, "{compressed}");
    }

    /// The shuffles are the inverses of the decoder's: a bit shuffle of 16 elements of 2 bytes is its definition.
    #[test]
    fn shuffles_follow_their_definition() {
        let src: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(37).wrapping_add(5)).collect();
        let mut dst = vec![0u8; 32];
        byte_shuffle(&src, &mut dst, 2);
        for e in 0..16 {
            assert_eq!((dst[e], dst[16 + e]), (src[2 * e], src[2 * e + 1]));
        }
        bit_shuffle(&src, &mut dst, 2);
        for i in 0..16 {
            for j in 0..2 {
                for kk in 0..8 {
                    let bit = (j * 8 + kk) * 16 + i;
                    assert_eq!((dst[bit / 8] >> (bit % 8)) & 1, (src[i * 2 + j] >> kk) & 1);
                }
            }
        }
    }

    /// Zstandard's level for a Blosc level is c-blosc's, as measured on GDAL 3.13.3's chunks: 8 is 15 (not 20).
    #[test]
    fn blosc_levels_map_to_zstd_levels_as_c_blosc_does() {
        let levels: Vec<i32> = (1..=9).map(zstd_level).collect();
        assert_eq!(levels, [1, 3, 5, 7, 9, 11, 13, 15, 22]);
    }

    #[test]
    fn blosc_options_are_checked() {
        let co = |o: &[(&str, &str)]| o.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let get = |name: &str, o: &[(&str, &str)], v| compressor(Some(name), &co(o), v);
        for bad in [
            ("BLOSC_CNAME", "snappy"),
            ("BLOSC_CNAME", "foo"),
            ("BLOSC_CLEVEL", "0"),
            ("BLOSC_CLEVEL", "10"),
            ("BLOSC_SHUFFLE", "foo"),
            ("BLOSC_BLOCKSIZE", "-1"),
            ("BLOSC_NUM_THREADS", "0"),
            ("BLOSC_NUM_THREADS", "x"),
        ] {
            let e = get("BLOSC", &[bad], Version::V2).unwrap_err().to_string();
            assert!(e.contains(bad.0), "{e}");
        }
        assert!(get("LZ4", &[("LZ4_ACCELERATION", "0")], Version::V2).is_err());
        assert!(get("LZ4", &[], Version::V3).is_err());
        // The options of a codec not chosen are not read; ZSTD is another's.
        assert!(get("LZ4", &[("BLOSC_CLEVEL", "99")], Version::V2).is_ok());
        assert!(get("ZSTD", &[("BLOSC_CLEVEL", "99")], Version::V2).unwrap().is_none());
        let (_, meta, _) =
            get("blosc", &[("blosc_cname", "ZLIB"), ("BLOSC_SHUFFLE", "bit"), ("BLOSC_NUM_THREADS", "ALL_CPUS")], Version::V2)
                .unwrap()
                .unwrap();
        assert_eq!(meta, json!({"id": "blosc", "cname": "zlib", "clevel": 5, "shuffle": 2, "blocksize": 0}));
        let (_, meta, _) = get("BLOSC", &[("BLOSC_BLOCKSIZE", "8192")], Version::V3).unwrap().unwrap();
        assert_eq!(meta, json!({"name": "blosc", "configuration": {"cname": "lz4", "clevel": 5, "shuffle": "shuffle", "blocksize": 8192}}));
    }

    #[test]
    fn blocksize_is_checked() {
        let (two, three) = ([256, 256], [1, 256, 256]);
        assert_eq!(block_shape(None, &two, 2).unwrap(), None);
        assert_eq!(block_shape(Some(" 100, 70"), &two, 2).unwrap(), Some(vec![100, 70]));
        assert_eq!(block_shape(Some("0,70"), &two, 2).unwrap(), Some(vec![0, 70]));
        for bad in ["100", "1,2,3", "a,70", "-5,70", "", "1000000,1000000"] {
            assert!(block_shape(Some(bad), &two, 2).is_err(), "{bad}");
        }
        assert!(block_shape(Some("1,100,70"), &three, 2).is_ok());
        assert!(block_shape(Some("100,70"), &three, 2).is_err());
        // A 0 is the array's own size: one row of 5 million bytes is a chunk of 5 million.
        assert_eq!(block_shape(Some("0,5000000"), &[1, 256], 1).unwrap(), Some(vec![0, 5_000_000]));
        assert!(block_shape(Some("0,5000000"), &[100, 256], 1).is_ok());
        assert!(block_shape(Some("0,5000000"), &[100, 256], 8).is_err());
    }
}
