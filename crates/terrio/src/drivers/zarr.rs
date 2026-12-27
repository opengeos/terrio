// SPDX-FileCopyrightText: Copyright (c) 2021  The Blosc Developers <blosc@blosc.org>
// SPDX-FileCopyrightText: Copyright (C) 2005-2020 Ariya Hidayat <ariya.hidayat@gmail.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT AND BSD-3-Clause
//
// Derived from (translated to Rust and modified):
//   c-blosc v1.21.6:
//     blosc/blosclz.c (itself based on FastLZ, MIT: c-blosc's LICENSES/FASTLZ.txt)

//! Zarr v2 and v3 stores, as GDAL writes them (an array in a group, `_ARRAY_DIMENSIONS`, X/Y
//! coordinate arrays, the CRS in a `_CRS` attribute) and as xarray writes them (a `grid_mapping`
//! variable with `crs_wkt` and `GeoTransform`).
//!
//! Codecs, all in pure Rust: none, zlib, gzip, zstd, lz4 and Blosc (with the blosclz, lz4, zlib
//! and zstd compressors, and byte or bit shuffling), Fortran order (v2) and transposition (v3),
//! and Zarr v3 sharding. Not supported: v2 filters.
//!
//! GeoZarr: the [`spatial`](https://github.com/zarr-conventions/spatial),
//! [`proj`](https://github.com/zarr-conventions/proj) and
//! [`multiscales`](https://github.com/zarr-conventions/multiscales) Zarr conventions are read
//! (on the array, its group, or the group holding the multiscales, as GDAL reads them), with the
//! lower-resolution levels of a multiscales layout as overviews, read by window
//! ([`crate::LazyRaster`]).
//!
//! Rasters are written as GDAL writes them, in Zarr v2 (the default) or v3, with GDAL's
//! `GEOREFERENCING_CONVENTION` creation option: `GDAL` (the default: `_CRS` and X/Y coordinate
//! arrays), `SPATIAL_PROJ` (GeoZarr's `spatial:` and `proj:` attributes besides those, which GDAL
//! 3.12 and earlier read) or `CF` (a `spatial_ref` grid mapping variable, as rioxarray writes it). With
//! `OVERVIEW_LEVELS=2,4,...` (or `AUTO`, halving until 256 pixels), lower resolutions are written
//! in `ovr_<N>x` groups described by a `multiscales` layout, as GDAL's overview builder lays
//! them out, each resampled from the level above it with `OVERVIEW_RESAMPLING` (`NEAREST` by
//! default; any `terrio translate` method), a strip at a time when the store is written by blocks
//! ([`ZarrWriter::finish`]). terrio's `MULTISCALES_LAYOUT=LEVEL_GROUPS` writes instead every level,
//! the full resolution included, in a group of its own (`0`, `1`... or `MULTISCALES_LEVEL_NAMES`),
//! as the multiscales convention's examples and the EOPF products lay them out.
//!
//! `COMPRESS` takes `NONE`, `ZLIB` (v2), `GZIP`, `ZSTD`, `LZ4` (v2) and `BLOSC`, with GDAL's `*_LEVEL`,
//! `LZ4_ACCELERATION` and `BLOSC_*` options, and `BLOCKSIZE` sets the chunk size (the `encode`
//! module). GDAL 3.13.3 has no creation option for sharding: terrio's `SHARD_SIZE` (Zarr v3)
//! writes the chunks of every level in shards (`sharding_indexed`, the index at the end with a
//! CRC32C, as zarr-python writes it), leaving out of a shard's index the chunks all of the fill
//! value, and not writing a shard none of whose chunks remain.

use super::common;
use super::zarr_store::{ICECHUNK_FILES, Node, Range};

mod cube;
mod destination;
#[cfg(all(test, remote))]
pub(crate) use destination::remote_tests;
mod encode;
mod multidim;
mod pyramid;
use crate::drivers::vector::stored_crs::{is_crs_definition, quote_text};
use crate::formats::RasterDriver;
use crate::memfs;
use crate::ops::Resampling;
use crate::ops::window::avx2_rows;
use crate::raster::RasterData;
use crate::raster::{CrsInfo, DataType, Raster};
use crate::{Error, RasterDataset, Result};
pub(crate) use cube::write as write_cube;
use destination::Destination;
pub(crate) use multidim::{MdSource, md_open, md_write};
use serde_json::{Value, json};
use std::path::Path;

const NO_ARRAY: &str = ": no array of two or more dimensions";
const REMOTE_NO_ARRAY_HINT: &str = " (or no consolidated metadata listing its arrays: name the array)";
const TOO_MANY_POSITIONS: &str = "too many positions (";
const POSITION_PAST_PREFIX: &str = "position ";
const POSITION_PAST_INFIX: &str = " is past the ";

/// Whether `error` is a native Zarr refusal of a named position selector (a malformed,
/// out-of-range, or excess `:index` suffix) that the optional GDAL fallback must not retry.
/// GDAL's Zarr driver splits indices on `:` skipping empty tokens and parses with `atoi`, so it
/// silently accepts trailing or repeated colons (`a:`, `a:1:`, `a::1:2`) and signed or
/// whitespace-prefixed indices (`a:+1:2`, `a: 1:2`) that terrio's eager and lazy Zarr readers
/// both refuse (GDAL 3.12.1).
#[cfg(feature = "gdal")]
pub(crate) fn keeps_native(path: &str, error: &Error) -> bool {
    let Error::InvalidData(message) = error else { return false };
    let Some(detail) = message.strip_prefix("Zarr: ") else { return false };
    let Some((_, Some(array))) = parse_name(path) else { return false };
    if !array.contains(':') {
        return false;
    }
    let body = detail.strip_suffix(REMOTE_NO_ARRAY_HINT).unwrap_or(detail);
    body.ends_with(NO_ARRAY)
        || detail.starts_with(TOO_MANY_POSITIONS)
        || (detail.starts_with(POSITION_PAST_PREFIX) && detail.contains(POSITION_PAST_INFIX))
}

fn bad(msg: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("Zarr: {msg}"))
}

fn limited(message: impl std::fmt::Display) -> Error {
    Error::ResourceLimit(format!("Zarr: {message}"))
}

/// The metadata files at the root of a Zarr store (or array), one of which [`is_zarr`] requires.
pub(crate) const ROOT_FILES: [&str; 3] = [".zgroup", ".zarray", "zarr.json"];

/// Whether a directory has a Zarr metadata file at its root.
pub(super) fn has_root_file(path: &Path) -> bool {
    ROOT_FILES.iter().any(|f| memfs::is_file(&path.join(f)))
}

/// Whether a directory is a Zarr store (or array), or an Icechunk repository of one.
pub(crate) fn is_zarr(path: &Path) -> bool {
    memfs::is_dir(path) && (has_root_file(path) || super::zarr_store::is_icechunk(path))
}

/// A decompression step.
#[derive(Debug, Clone)]
enum Codec {
    Zlib,
    Gzip,
    Zstd,
    Lz4,
    Blosc,
    /// numcodecs' `pcodec`, which compresses numbers of this type rather than bytes.
    Pcodec(Stored),
    /// Zarr v3's CRC32C checksum: four trailing bytes.
    Crc32c,
    /// numcodecs' and HDF5's byte shuffle of elements of this size: byte 0 of every element, then
    /// byte 1...
    Shuffle(usize),
}

/// How elements are stored when not as the array's data type.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stored {
    /// IEEE half precision (read as Float32, as GDAL before 3.11 and xarray's float32 casts do).
    F16,
    Type(DataType),
}

impl Stored {
    fn size(self) -> usize {
        match self {
            Stored::F16 => 2,
            Stored::Type(t) => t.size_bytes(),
        }
    }

    /// Reads one element.
    fn read(self, b: &[u8], little: bool) -> f64 {
        macro_rules! num {
            ($t:ty) => {{
                let a: [u8; size_of::<$t>()] = b.try_into().unwrap_or_default();
                (if little { <$t>::from_le_bytes(a) } else { <$t>::from_be_bytes(a) }) as f64
            }};
        }
        match self {
            Stored::F16 => {
                let a: [u8; 2] = b.try_into().unwrap_or_default();
                half::f16::from_bits(if little { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }).to_f64()
            }
            Stored::Type(t) => match t {
                DataType::U8 => b[0] as f64,
                DataType::I8 => b[0] as i8 as f64,
                DataType::U16 => num!(u16),
                DataType::I16 => num!(i16),
                DataType::U32 => num!(u32),
                DataType::I32 => num!(i32),
                DataType::U64 => num!(u64),
                DataType::I64 => num!(i64),
                DataType::F32 => num!(f32),
                DataType::F64 => num!(f64),
            },
        }
    }
}

/// An array-to-array codec that changes the values (Zarr v3 extensions).
#[derive(Debug, Clone)]
enum Step {
    /// `scale_offset`: stored as `(value - offset) * scale`.
    ScaleOffset { scale: f64, offset: f64 },
    /// `cast_value`: stored in another type, with the stored values mapped to special values
    /// (`(stored, value)`, NaN matching NaN).
    Cast { decode: Vec<(f64, f64)> },
}

/// How a chunk's bytes encode its elements.
#[derive(Debug, Clone)]
struct Pipeline {
    /// The order of the stored dimensions: stored dimension `i` is the array's `order[i]`. `None`
    /// for C order.
    order: Option<Vec<usize>>,
    /// A Zarr v2 chunk in Fortran order, which GDAL's rule counts twice: GDAL transposes it into a
    /// second buffer of its size (terrio reads it in place).
    fortran: bool,
    little_endian: bool,
    /// The bytes-to-bytes codecs, in decoding order.
    codecs: Vec<Codec>,
    /// A sharded chunk: inner chunks and their index.
    shard: Option<Box<Shard>>,
    /// The stored element type, when not the array's.
    stored: Option<Stored>,
    /// The array-to-array codecs changing values, in encoding order.
    steps: Vec<Step>,
}

impl Default for Pipeline {
    fn default() -> Self {
        Self { order: None, fortran: false, little_endian: true, codecs: Vec::new(), shard: None, stored: None, steps: Vec::new() }
    }
}

/// Zarr v3 sharding: a chunk (shard) holds inner chunks, located by an index of `(offset,
/// length)` pairs.
#[derive(Debug, Clone)]
struct Shard {
    chunks: Vec<usize>,
    inner: Pipeline,
    /// The index's codecs (a CRC32C checksum adds four bytes).
    index_checksum: bool,
    index_at_start: bool,
}

impl Shard {
    /// The number of inner chunks of a shard of shape `shape`, and the length of its index. More
    /// than the address space holds is an error.
    fn index_len(&self, shape: &[usize]) -> Result<(usize, usize)> {
        let count = shape.iter().zip(&self.chunks).try_fold(1usize, |n, (c, i)| n.checked_mul(c.div_ceil(*i))).ok_or_else(too_large)?;
        let len = count.checked_mul(16).and_then(|l| l.checked_add(if self.index_checksum { 4 } else { 0 })).ok_or_else(too_large)?;
        Ok((count, len))
    }
}

/// GDAL's limit on a chunk's decoding (`ZarrArray::AllocateWorkingBuffers`: "By default the driver
/// limits to 1 GB"): a chunk whose elements take more bytes as stored is refused, unless
/// [`big_chunks_allowed`].
const MAX_CHUNK_BYTES: usize = 1 << 30;

/// The bytes a codec may output past those its chunk decodes to, which are read from the start of
/// the output (what follows them is ignored): GDAL's own slack in its codec buffers (`n + n / 3 +
/// 64`), room for a checksum or padding a writer appends without declaring it.
const CODEC_SLACK: usize = 64;

/// "Too large chunks", GDAL's error for chunk dimensions whose product overflows.
fn too_large() -> Error {
    limited("Too large chunks")
}

/// The number of elements of a chunk (or region) of shape `shape`.
fn element_count(shape: &[usize]) -> Result<usize> {
    shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d)).ok_or_else(too_large)
}

/// The bytes of `n` elements of `size` bytes.
fn bytes_of(n: usize, size: usize) -> Result<usize> {
    n.checked_mul(size).ok_or_else(too_large)
}

/// Whether chunks of more than [`MAX_CHUNK_BYTES`] are decoded: `TERRIO_ZARR_ALLOW_BIG_TILE_SIZE`,
/// else GDAL's `ZARR_ALLOW_BIG_TILE_SIZE`, true unless `NO`, `FALSE`, `OFF` or `0` (GDAL's
/// `CPLTestBool`); unset, they are refused. Read on the calling thread, before chunks are decoded
/// on the pool's, which do not see its scoped options.
fn big_chunks_allowed() -> bool {
    crate::config::get_any(&["TERRIO_ZARR_ALLOW_BIG_TILE_SIZE", "ZARR_ALLOW_BIG_TILE_SIZE"])
        .is_some_and(|v| crate::config::test_bool(v.trim()))
}

/// The most bytes `codec` encodes `n` bytes into: four more for a CRC32C checksum; for a
/// compressor, GDAL's bound for its codec buffers (`ZarrV3CodecSequence::AllocateBuffer`), above
/// the worst case of each format read here (zlib's `deflateBound`, at most `n + n / 8 + n / 64 +
/// 25` with a gzip header and trailer; Zstandard's `ZSTD_COMPRESSBOUND`, `n + n / 256 + 64`; LZ4's
/// `n + n / 255 + 16` and the 4 bytes of numcodecs' size; Blosc's `n + 16`).
fn encoded_bound(codec: &Codec, n: usize) -> Result<usize> {
    match codec {
        Codec::Crc32c => n.checked_add(4),
        Codec::Shuffle(_) => Some(n),
        _ => n.checked_add(n / 3).and_then(|b| b.checked_add(64)),
    }
    .ok_or_else(too_large)
}

impl Pipeline {
    /// The bytes the array-to-bytes codec makes of a chunk of shape `shape` and type `t`: its
    /// elements as stored, or, sharded, its inner chunks (each at most [`Pipeline::encoded_len`])
    /// and its index.
    fn stage_len(&self, shape: &[usize], t: DataType) -> Result<usize> {
        let Some(shard) = &self.shard else {
            return bytes_of(element_count(shape)?, self.stored.unwrap_or(Stored::Type(t)).size());
        };
        let (count, index_len) = shard.index_len(shape)?;
        let inner = shard.inner.encoded_len(&shard.chunks, t)?;
        count.checked_mul(inner).and_then(|b| b.checked_add(index_len)).ok_or_else(too_large)
    }

    /// The most bytes a chunk of shape `shape` takes encoded: its [`Pipeline::stage_len`] through
    /// each bytes-to-bytes codec at its worst.
    fn encoded_len(&self, shape: &[usize], t: DataType) -> Result<usize> {
        self.codecs.iter().rev().try_fold(self.stage_len(shape, t)?, |n, c| encoded_bound(c, n))
    }

    /// The most bytes each bytes-to-bytes codec (in decoding order) may output decoding a chunk of
    /// shape `shape`: the last, what the chunk decodes to and [`CODEC_SLACK`]; each before it, what
    /// the next one's input can be at most.
    fn output_bounds(&self, shape: &[usize], t: DataType) -> Result<Vec<usize>> {
        let mut most = self.stage_len(shape, t)?.checked_add(CODEC_SLACK).ok_or_else(too_large)?;
        let mut bounds = vec![0; self.codecs.len()];
        for (k, c) in self.codecs.iter().enumerate().rev() {
            bounds[k] = most;
            most = encoded_bound(c, most)?;
        }
        Ok(bounds)
    }

    /// Refuses a chunk of shape `shape` whose working buffers, as GDAL 3.12.1 counts them
    /// (`ZarrV2Array::AllocateWorkingBuffers`), take more than [`MAX_CHUNK_BYTES`] unless
    /// `allow_big`, as GDAL refuses it before reading: its elements as stored, twice for a v2 chunk
    /// in Fortran order (the copy GDAL transposes it into). A shard's elements are stored as its
    /// inner chunks store them. A byte-swapped chunk is counted once, where GDAL counts its swapped
    /// copy too: terrio swaps it in place.
    fn check_chunk_size(&self, shape: &[usize], t: DataType, allow_big: bool) -> Result<()> {
        let stored = match &self.shard {
            Some(shard) => shard.inner.stored,
            None => self.stored,
        };
        let elements = bytes_of(element_count(shape)?, stored.unwrap_or(Stored::Type(t)).size())?;
        let bytes = if self.fortran { elements.checked_mul(2).ok_or_else(|| limited("Too large chunk size"))? } else { elements };
        if bytes > MAX_CHUNK_BYTES && !allow_big {
            return Err(limited(format!(
                "tile allocation would require {bytes} bytes. By default the driver limits to 1 GB. To allow that memory \
                 allocation, set the TERRIO_ZARR_ALLOW_BIG_TILE_SIZE (or ZARR_ALLOW_BIG_TILE_SIZE) configuration option to YES."
            )));
        }
        Ok(())
    }

    /// Whether a chunk's elements are converted into a buffer of their own to be read as type `t`:
    /// stored as another type, or changed by array-to-array codecs.
    fn converts(&self, t: DataType) -> bool {
        !self.steps.is_empty() || self.stored.unwrap_or(Stored::Type(t)) != Stored::Type(t)
    }

    /// The bytes decoding a chunk of shape `shape` (not a shard) allocates beside its stored bytes:
    /// the codecs' output, reserved at once for the chunk's elements as stored and the slack (twice
    /// when what a codec decompressed is then unshuffled), and
    /// a buffer of its elements when they are converted. Nothing else: a chunk in Fortran order,
    /// or transposed, is read in the order it is stored.
    fn decoding_bytes(&self, shape: &[usize], t: DataType) -> Result<usize> {
        let decoded =
            if self.codecs.is_empty() { 0 } else { self.stage_len(shape, t)?.checked_add(CODEC_SLACK + 1).ok_or_else(too_large)? };
        let shuffled = if self.codecs.iter().skip(1).any(|c| matches!(c, Codec::Shuffle(_))) { decoded } else { 0 };
        let converted = if self.converts(t) { bytes_of(element_count(shape)?, t.size_bytes())? } else { 0 };
        decoded.checked_add(shuffled).and_then(|n| n.checked_add(converted)).ok_or_else(too_large)
    }
}

/// An array's metadata.
#[derive(Debug)]
struct Array {
    node: Node,
    shape: Vec<usize>,
    chunks: Vec<usize>,
    data_type: DataType,
    pipeline: Pipeline,
    fill: Option<f64>,
    integer_fill: Option<i128>,
    /// Chunk key prefix and separator: `("", ".")` for v2, `("c/", "/")` for v3.
    key_prefix: String,
    separator: String,
    dims: Vec<String>,
    attrs: Value,
    /// The indexes of the shards read so far, by chunk key ([`Array::shard_index`]).
    shard_indexes: ShardIndexes,
    /// The array's decoded chunks in [`crate::block_cache`] ([`decode_chunk`]).
    cache: CacheHandle,
    /// The chunk that the last reads of a part were of, and the bytes they read ([`part_read`]).
    part_run: std::sync::Mutex<(Option<usize>, usize)>,
    /// This open array, among those sharing `cache`: it places the chunks it kept itself as they
    /// were, and those of the others only from a file still as it was.
    id: u64,
    /// Whether an unsharded chunk of a remote store is fetched through the process-wide cache of
    /// remote files, as its metadata documents are ([`Node::get_document`]): a coordinate array,
    /// small and read whole by every open of the store.
    kept_remotely: bool,
}

/// An open array's identity in [`crate::block_cache`]: the chunks it decoded are dropped with the
/// last open array that has it ([`CacheHandle::of`] shares it among the arrays open at once of a
/// local store's array).
#[derive(Debug, Clone)]
struct CacheHandle(u64, std::sync::Arc<CacheOwner>);

/// Drops the chunks of a [`CacheHandle`] with its last holder.
#[derive(Debug)]
struct CacheOwner(u64);

impl Drop for CacheOwner {
    fn drop(&mut self) {
        crate::block_cache::remove_handle(self.0);
    }
}

impl Default for CacheHandle {
    fn default() -> Self {
        let id = crate::block_cache::new_handle();
        Self(id, std::sync::Arc::new(CacheOwner(id)))
    }
}

/// What [`CacheHandle::of`] shares a handle by: the store's directory (as the path, not its lossy
/// name), the node's key and its metadata document.
type SharedKey = (std::path::PathBuf, String, String);

/// The handles of the arrays open now whose chunks are shared, by [`CacheHandle::of`]'s key.
static SHARED_HANDLES: std::sync::Mutex<Option<std::collections::HashMap<SharedKey, std::sync::Weak<CacheOwner>>>> =
    std::sync::Mutex::new(None);

/// Holds the lock of [`SHARED_HANDLES`] across a fork, for [`crate::par`]: the forking thread takes
/// it before the process is copied and lets it go after, so that the child never starts with it
/// held by a thread it does not have.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    crate::par::fork_safe();
    held.push(Box::new(SHARED_HANDLES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)));
}

impl CacheHandle {
    /// The handle of the array at `node` whose metadata document is `meta`: the one the arrays
    /// open now with the same document at the same place in a local directory share, so that
    /// several readers of one array (a dataset per thread) decode each chunk once between them,
    /// within the cache's size. Another reader's own for any other store (a store in memory, a
    /// remote one, whose objects nothing tells changed), and for an array whose document differs.
    /// A chunk another reader kept is checked against its file ([`Node::stamp`]).
    fn of(node: &Node, meta: &Value) -> Self {
        let Some(root) = node.local_root().filter(|r| !crate::memfs::is_virtual(r)) else { return Self::default() };
        let key = (root.to_path_buf(), node.store_and_key().1.to_string(), meta.to_string());
        crate::par::fork_safe();
        let mut shared = SHARED_HANDLES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let shared = shared.get_or_insert_with(Default::default);
        if let Some(owner) = shared.get(&key).and_then(std::sync::Weak::upgrade) {
            return Self(owner.0, owner);
        }
        shared.retain(|_, w| w.strong_count() > 0);
        let handle = Self::default();
        shared.insert(key, std::sync::Arc::downgrade(&handle.1));
        handle
    }
}

/// Parsed shard indexes and the bytes their entries take, at most [`SHARD_INDEX_CACHE_BYTES`].
type ShardIndexes = std::sync::Mutex<(std::collections::HashMap<String, (u64, ShardIndex)>, usize)>;

/// A parsed shard index (see [`parse_index`]).
type ShardIndex = std::sync::Arc<[Option<(u64, u64)>]>;

/// The most bytes of parsed shard index entries an array keeps (24 bytes an entry): about 170
/// indexes of 128 x 128 inner chunks.
const SHARD_INDEX_CACHE_BYTES: usize = 64 << 20;

impl Array {
    /// The key of the chunk at grid position `idx`.
    fn chunk_key(&self, idx: &[usize]) -> String {
        if idx.is_empty() {
            return format!("{}0", self.key_prefix);
        }
        format!("{}{}", self.key_prefix, idx.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(&self.separator))
    }

    /// The index of the shard `key`, of `count` entries read from `range`, read once while the
    /// array is open, as zarrita keeps them: a later window, or a strip of a window, in the same
    /// shard fetches only its inner chunks. It is read again when the shard has changed since
    /// (`stamp`, [`Node::stamp`]); with no stamp (a shard changed less than the store's settle
    /// time ago) the index the array has is used as it is: indexes are each array's own, shared
    /// with its clones alone. `None` when the shard is missing.
    fn shard_index(&self, key: &str, count: usize, range: Range, stamp: Option<u64>) -> Result<Option<ShardIndex>> {
        let want = stamp.unwrap_or(0);
        if let Some(index) = self.cached_shard_index(key, stamp) {
            return Ok(Some(index));
        }
        let Some(bytes) = self.node.get(key, range)? else { return Ok(None) };
        if bytes.len() < count * 16 {
            return Err(bad("shard smaller than its index"));
        }
        let index: ShardIndex = parse_index(&bytes[..count * 16]).into();
        // Kept unless another window read it meanwhile, which counted its bytes.
        if let Ok(mut c) = self.shard_indexes.lock()
            && c.0.get(key).is_none_or(|(s, _)| stamp.is_some() && *s != want)
        {
            let size = count * std::mem::size_of::<Option<(u64, u64)>>();
            // Dropped all at once when full: an LRU would suit windows wandering over many shards.
            if size <= SHARD_INDEX_CACHE_BYTES {
                if c.0.remove(key).is_some() {
                    c.1 -= size;
                }
                if c.1 + size > SHARD_INDEX_CACHE_BYTES {
                    *c = Default::default();
                }
                c.0.insert(key.to_string(), (want, index.clone()));
                c.1 += size;
            }
        }
        Ok(Some(index))
    }

    /// Counts `bytes` about to be read of the chunk at `slot`, as [`PART_READ_COST`] at least, and
    /// whether the reads in a row of a part of that chunk, this one included, read more than the
    /// `chunk` bytes it holds. The count then starts again: a chunk that the cache does not keep after
    /// all is read whole once for that many bytes of parts, not at each read.
    fn reads_whole_chunk(&self, slot: usize, bytes: usize, chunk: usize) -> bool {
        let mut run = self.part_run.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let read = if run.0 == Some(slot) { run.1 } else { 0 }.saturating_add(bytes.max(PART_READ_COST));
        let more = read > chunk;
        *run = (Some(slot), if more { 0 } else { read });
        more
    }

    /// The index of the shard `key` this array already has ([`Array::shard_index`]).
    fn cached_shard_index(&self, key: &str, stamp: Option<u64>) -> Option<ShardIndex> {
        let want = stamp.unwrap_or(0);
        self.shard_indexes.lock().ok().and_then(|c| c.0.get(key).filter(|(s, _)| stamp.is_none() || *s == want).map(|(_, i)| i.clone()))
    }

    /// The fill value as one little-endian element.
    fn fill_bytes(&self) -> Vec<u8> {
        encode_fill_le(self.data_type, self.fill, self.integer_fill)
    }
}

fn encode_fill_le(data_type: DataType, fill: Option<f64>, integer_fill: Option<i128>) -> Vec<u8> {
    if let Some(exact) = crate::dataset::exact_nodata(integer_fill, fill) {
        match data_type {
            DataType::I64 => {
                if let Ok(v) = i64::try_from(exact) {
                    return v.to_le_bytes().to_vec();
                }
            }
            DataType::U64 => {
                if let Ok(v) = u64::try_from(exact) {
                    return v.to_le_bytes().to_vec();
                }
            }
            _ => {}
        }
    }
    let mut one = Vec::new();
    super::gtiff_write::encode_sample_le(data_type, fill.unwrap_or(0.0), &mut one);
    one
}

fn parse_fill_for(v: &Value, data_type: DataType) -> (Option<f64>, Option<i128>) {
    match data_type {
        DataType::I64 => match v {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return (Some(i as f64), Some(i128::from(i)));
                }
                (n.as_f64(), None)
            }
            Value::String(s) => {
                if let Ok(i) = s.trim().parse::<i64>() {
                    return (Some(i as f64), Some(i128::from(i)));
                }
                (parse_fill(v), None)
            }
            _ => (parse_fill(v), None),
        },
        DataType::U64 => match v {
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    return (Some(u as f64), Some(i128::from(u)));
                }
                (n.as_f64(), None)
            }
            Value::String(s) => {
                if let Ok(u) = s.trim().parse::<u64>() {
                    return (Some(u as f64), Some(i128::from(u)));
                }
                (parse_fill(v), None)
            }
            _ => (parse_fill(v), None),
        },
        _ => (parse_fill(v), None),
    }
}

fn parse_fill(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => match s.as_str() {
            "NaN" => Some(f64::NAN),
            "Infinity" => Some(f64::INFINITY),
            "-Infinity" => Some(f64::NEG_INFINITY),
            _ => s.parse().ok(),
        },
        Value::Bool(b) => Some(*b as u8 as f64),
        _ => None,
    }
}

/// A v2 data type: the array's type, whether it is little-endian, and how it is stored when not
/// as that type.
fn v2_dtype(s: &str) -> Result<(DataType, bool, Option<Stored>)> {
    let little = !s.starts_with('>');
    let rest = match s.as_bytes().first() {
        Some(b'<' | b'>' | b'|' | b'=') => &s[1..],
        _ => s,
    };
    let t = match rest {
        "u1" | "b1" => DataType::U8,
        "i1" => DataType::I8,
        "u2" => DataType::U16,
        "i2" => DataType::I16,
        "u4" => DataType::U32,
        "i4" => DataType::I32,
        "u8" => DataType::U64,
        "i8" => DataType::I64,
        "f2" => return Ok((DataType::F32, little, Some(Stored::F16))),
        "f4" => DataType::F32,
        "f8" => DataType::F64,
        other => return Err(Error::Unsupported(format!("Zarr data type '{other}' is not supported"))),
    };
    Ok((t, little, None))
}

/// A v3 data type, and how it is stored when not as the type terrio reads it as.
fn v3_dtype(s: &str) -> Result<(DataType, Option<Stored>)> {
    Ok((
        match s {
            "bool" | "uint8" => DataType::U8,
            "int8" => DataType::I8,
            "uint16" => DataType::U16,
            "int16" => DataType::I16,
            "uint32" => DataType::U32,
            "int32" => DataType::I32,
            "uint64" => DataType::U64,
            "int64" => DataType::I64,
            "float16" => return Ok((DataType::F32, Some(Stored::F16))),
            "float32" => DataType::F32,
            "float64" => DataType::F64,
            other => return Err(Error::Unsupported(format!("Zarr data type '{other}' is not supported"))),
        },
        None,
    ))
}

fn v2_codec(c: &Value) -> Result<Option<Codec>> {
    if c.is_null() {
        return Ok(None);
    }
    Ok(Some(match c["id"].as_str().unwrap_or_default() {
        "zlib" => Codec::Zlib,
        "gzip" => Codec::Gzip,
        "zstd" => Codec::Zstd,
        "lz4" => Codec::Lz4,
        "blosc" => Codec::Blosc,
        other => return Err(Error::Unsupported(format!("Zarr compressor '{other}' is not supported"))),
    }))
}

/// The byte shuffle numcodecs' configuration describes, of elements of `default` bytes when it does not
/// say.
fn shuffle(config: &Value, default: Option<u64>) -> Result<Codec> {
    let size = config.get("elementsize").map_or(default, Value::as_u64).and_then(|n| usize::try_from(n).ok());
    size.filter(|&n| n > 0).map(Codec::Shuffle).ok_or_else(|| bad("shuffle: no valid element size"))
}

/// Reads an array's metadata, from a v2 `.zarray` (with `.zattrs`) or a v3 `zarr.json`.
fn read_array(node: &Node) -> Result<Array> {
    read_array_opt(node)?.ok_or_else(|| bad(format!("{} is not a Zarr array", node.display())))
}

/// Reads an array's metadata: `None` when the node has none (a group, or nothing). Metadata that
/// cannot be read is an error, and so is a document that is not JSON, unless the other Zarr
/// version's document describes the node (some servers answer unknown paths with a page).
fn read_array_opt(node: &Node) -> Result<Option<Array>> {
    let v2 = match node.json(".zarray") {
        Err(e @ Error::InvalidData(_)) => Err(e),
        r => Ok(r?),
    };
    if let Ok(Some(m)) = v2 {
        // GDAL 3.12.1 (`ZarrV2Group::LoadArray`): the value as text must be "2".
        let format = match &m["zarr_format"] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            v => v.to_string(),
        };
        if format != "2" {
            return Err(bad(format!("Invalid value for zarr_format: {format}")));
        }
        let attrs = node.json(".zattrs")?.unwrap_or(json!({}));
        let (data_type, little_endian, stored) = v2_dtype(m["dtype"].as_str().ok_or_else(|| bad("no dtype"))?)?;
        let mut codecs: Vec<Codec> = Vec::new();
        for filter in m["filters"].as_array().into_iter().flatten() {
            codecs.push(match filter["id"].as_str().unwrap_or_default() {
                "shuffle" => shuffle(filter, Some(4))?,
                other => return Err(Error::Unsupported(format!("Zarr filter '{other}' is not supported"))),
            });
        }
        codecs.extend(v2_codec(&m["compressor"])?);
        codecs.reverse();
        let usizes = |v: &Value| {
            v.as_array().map(|a| a.iter().filter_map(|x| x.as_u64().map(|x| x as usize)).collect::<Vec<_>>()).unwrap_or_default()
        };
        let dims = attrs["_ARRAY_DIMENSIONS"]
            .as_array()
            .map(|a| a.iter().filter_map(|d| d.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let shape = usizes(&m["shape"]);
        // Fortran order: the chunk's dimensions are stored last first.
        let fortran = m["order"].as_str() == Some("F");
        let order = fortran.then(|| (0..shape.len()).rev().collect());
        let separator = m["dimension_separator"].as_str().unwrap_or(".");
        if !matches!(separator, "." | "/") {
            return Err(bad(format!("Zarr dimension_separator '{separator}' is not supported")));
        }
        let (fill, integer_fill) = parse_fill_for(&m["fill_value"], data_type);
        return Ok(Some(Array {
            node: node.clone(),
            shape,
            chunks: usizes(&m["chunks"]),
            data_type,
            pipeline: Pipeline { order, fortran, little_endian, codecs, shard: None, stored, steps: Vec::new() },
            fill,
            integer_fill,
            key_prefix: String::new(),
            separator: separator.to_string(),
            dims,
            attrs,
            shard_indexes: ShardIndexes::default(),
            cache: CacheHandle::of(node, &m),
            part_run: std::sync::Mutex::default(),
            id: crate::block_cache::new_handle(),
            kept_remotely: false,
        }));
    }
    let m = match (v2, node.json("zarr.json")?) {
        (_, Some(m)) => m,
        (Err(e), None) => return Err(e),
        (Ok(_), None) => return Ok(None),
    };
    if m["node_type"].as_str() != Some("array") {
        return Ok(None);
    }
    // GDAL 3.12.1 (`ZarrSharedResource::OpenRootGroup`, `ZarrV3Group::ExploreDirectory`): the
    // value read as an integer (json-c's: a number truncated, a string parsed, otherwise 0) must
    // be 3.
    let format = match &m["zarr_format"] {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    };
    if format != Some(3) {
        return Err(bad("Unhandled zarr_format value"));
    }
    let (data_type, stored) = v3_dtype(m["data_type"].as_str().unwrap_or_default())?;
    let usizes =
        |v: &Value| v.as_array().map(|a| a.iter().filter_map(|x| x.as_u64().map(|x| x as usize)).collect::<Vec<_>>()).unwrap_or_default();
    let shape = usizes(&m["shape"]);
    let pipeline = v3_pipeline(&m["codecs"], shape.len(), Some(stored.unwrap_or(Stored::Type(data_type))))?;
    let encoding = &m["chunk_key_encoding"];
    let separator =
        encoding["configuration"]["separator"].as_str().unwrap_or(if encoding["name"].as_str() == Some("v2") { "." } else { "/" });
    if !matches!(separator, "." | "/") {
        return Err(bad(format!("Zarr chunk separator '{separator}' is not supported")));
    }
    let separator = separator.to_string();
    let key_prefix = if encoding["name"].as_str() == Some("v2") { String::new() } else { format!("c{separator}") };
    let dims =
        m["dimension_names"].as_array().map(|a| a.iter().map(|d| d.as_str().unwrap_or_default().to_string()).collect()).unwrap_or_default();
    let (fill, integer_fill) = parse_fill_for(&m["fill_value"], data_type);
    Ok(Some(Array {
        node: node.clone(),
        shape,
        chunks: usizes(&m["chunk_grid"]["configuration"]["chunk_shape"]),
        data_type,
        pipeline,
        fill,
        integer_fill,
        key_prefix,
        separator,
        dims,
        attrs: m["attributes"].clone(),
        shard_indexes: ShardIndexes::default(),
        cache: CacheHandle::of(node, &m),
        part_run: std::sync::Mutex::default(),
        id: crate::block_cache::new_handle(),
        kept_remotely: false,
    }))
}

/// Parses a Zarr v3 codec chain for an array of `nd` dimensions, whose elements are stored as
/// `stored`.
fn v3_pipeline(codecs: &Value, nd: usize, stored: Option<Stored>) -> Result<Pipeline> {
    let mut p = Pipeline { stored, ..Default::default() };
    for c in codecs.as_array().into_iter().flatten() {
        let config = &c["configuration"];
        match c["name"].as_str().unwrap_or_default() {
            "bytes" | "endian" => p.little_endian = config["endian"].as_str() != Some("big"),
            "transpose" => {
                let order: Vec<usize> = match &config["order"] {
                    Value::String(s) if s == "C" => (0..nd).collect(),
                    Value::String(s) if s == "F" => (0..nd).rev().collect(),
                    Value::Array(a) => a.iter().filter_map(|x| x.as_u64().map(|x| x as usize)).collect(),
                    _ => return Err(bad("transpose without an order")),
                };
                let mut sorted = order.clone();
                sorted.sort_unstable();
                if sorted != (0..nd).collect::<Vec<_>>() {
                    return Err(bad(format!("invalid transpose order {order:?}")));
                }
                // Successive transpositions compose.
                p.order = Some(match &p.order {
                    Some(prev) => order.iter().map(|&i| prev[i]).collect(),
                    None => order,
                });
            }
            "scale_offset" => {
                let scale = config["scale"].as_f64().unwrap_or(1.0);
                let offset = config["offset"].as_f64().unwrap_or(0.0);
                if scale == 0.0 {
                    return Err(bad("scale_offset with a zero scale"));
                }
                p.steps.push(Step::ScaleOffset { scale, offset });
            }
            "cast_value" => {
                let (t, s) = v3_dtype(config["data_type"].as_str().unwrap_or_default())?;
                p.stored = Some(s.unwrap_or(Stored::Type(t)));
                let decode = config["scalar_map"]["decode"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|pair| Some((parse_fill(pair.get(0)?)?, parse_fill(pair.get(1)?)?)))
                    .collect();
                p.steps.push(Step::Cast { decode });
            }
            "sharding_indexed" => {
                let chunks: Vec<usize> =
                    config["chunk_shape"].as_array().into_iter().flatten().filter_map(|x| x.as_u64().map(|x| x as usize)).collect();
                if chunks.len() != nd || chunks.contains(&0) {
                    return Err(bad("sharding: invalid inner chunk shape"));
                }
                let inner = v3_pipeline(&config["codecs"], nd, p.stored)?;
                let index = config["index_codecs"].as_array().cloned().unwrap_or_default();
                let mut index_checksum = false;
                for c in &index {
                    match c["name"].as_str().unwrap_or_default() {
                        "bytes" if c["configuration"]["endian"].as_str() == Some("big") => {
                            return Err(Error::Unsupported("big-endian shard indexes are not supported".into()));
                        }
                        "bytes" => {}
                        "crc32c" => index_checksum = true,
                        other => return Err(Error::Unsupported(format!("shard index codec '{other}' is not supported"))),
                    }
                }
                let index_at_start = config["index_location"].as_str() == Some("start");
                p.shard = Some(Box::new(Shard { chunks, inner, index_checksum, index_at_start }));
                // The shard's inner chunks hold the elements.
                p.stored = None;
            }
            "gzip" => p.codecs.push(Codec::Gzip),
            "zstd" => p.codecs.push(Codec::Zstd),
            "blosc" => p.codecs.push(Codec::Blosc),
            "numcodecs.pcodec" => p.codecs.push(Codec::Pcodec(p.stored.ok_or_else(|| bad("pcodec after sharding"))?)),
            "crc32c" => p.codecs.push(Codec::Crc32c),
            // As zarr-python writes the codecs of netCDF and HDF5 files.
            "numcodecs.zlib" => p.codecs.push(Codec::Zlib),
            // zarr-python writes the element size, which is the data type's, not numcodecs' 4, when left out.
            "numcodecs.shuffle" => p.codecs.push(shuffle(config, None)?),
            other => return Err(Error::Unsupported(format!("Zarr codec '{other}' is not supported"))),
        }
    }
    // Decoding applies the bytes-to-bytes codecs in reverse.
    p.codecs.reverse();
    Ok(p)
}

/// An empty buffer with room for `n` bytes, allocated fallibly (its size comes from a store's
/// metadata: an allocation that fails is an error for that store, not the end of the process).
fn buffer(n: usize, what: &str) -> Result<Vec<u8>> {
    if let Some(spare) = spare(n) {
        return Ok(spare);
    }
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, n, what)?;
    Ok(out)
}

/// The most buffers a thread keeps between chunks, and the largest capacity it keeps.
const SPARE_BUFFERS: usize = 3;
const SPARE_KEPT: usize = 8 << 20;

thread_local! {
    /// This thread's buffers of chunks it has read and decoded, empty, for the next chunk: a
    /// chunk's file and its decoded bytes are each allocated and freed in turn, and the allocator
    /// returns such blocks to the kernel at every free, so that each chunk faults its pages in
    /// again (22,700 faults, 30 ms of a 75 ms read of a 64 MB array). A thread's buffers are
    /// those of the chunk it holds and of the cached chunks its reads evict, which may be of other
    /// arrays or drivers: at most [`SPARE_BUFFERS`] of them, a buffer over [`SPARE_KEPT`] not kept
    /// at all, so about 24 MiB a thread stays resident after its reads.
    static SPARE: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// An empty buffer of at least `n` bytes of capacity from this thread's spares, the smallest that
/// holds them, or `None`.
pub(super) fn spare(n: usize) -> Option<Vec<u8>> {
    SPARE
        .try_with(|s| {
            let mut s = s.try_borrow_mut().ok()?;
            let best = s.iter().enumerate().filter(|(_, v)| v.capacity() >= n).min_by_key(|(_, v)| v.capacity())?.0;
            Some(s.swap_remove(best))
        })
        .ok()
        .flatten()
}

/// [`spare`] for a response of `n` bytes: `None` when their number is not known (0), and for a buffer
/// over twice as large, which is kept, as the response may be too.
#[cfg(remote)]
pub(crate) fn spare_near(n: usize) -> Option<Vec<u8>> {
    if n == 0 {
        return None;
    }
    let spare = spare(n)?;
    if spare.capacity() > n.saturating_mul(2) {
        recycle(spare);
        return None;
    }
    Some(spare)
}

/// Keeps `v`'s allocation for this thread's next chunk, unless it is empty or over [`SPARE_KEPT`];
/// past [`SPARE_BUFFERS`] kept, the smallest is dropped.
pub(super) fn recycle(mut v: Vec<u8>) {
    if v.capacity() == 0 || v.capacity() > SPARE_KEPT {
        return;
    }
    v.clear();
    // A thread that is ending, or a buffer being recycled from inside a borrow, drops it.
    let _ = SPARE.try_with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.push(v);
            if s.len() > SPARE_BUFFERS {
                let smallest = s.iter().enumerate().min_by_key(|(_, v)| v.capacity()).map_or(0, |(i, _)| i);
                s.swap_remove(smallest);
            }
        }
    });
}

/// A copy of `b`, allocated fallibly.
fn copied(b: &[u8], what: &str) -> Result<Vec<u8>> {
    let mut out = buffer(b.len(), what)?;
    out.extend_from_slice(b);
    Ok(out)
}

/// An LZ4 block decoded into a buffer of `size` bytes, allocated fallibly: the bytes it decodes to.
fn lz4_into(block: &[u8], size: usize, what: &str) -> Result<Vec<u8>> {
    let mut out = crate::dataset::fallible::filled(size, 0u8, "an LZ4 block")?;
    let n = lz4_flex::block::decompress_into(block, &mut out).map_err(|e| bad(format!("{what}: {e}")))?;
    out.truncate(n);
    Ok(out)
}

/// Inflates a zlib stream, or (`gzip`) the Deflate data of a gzip member, into `out`: the bytes
/// it decoded and the bytes of `stream` it took, decoding to more than `out.len()` bytes being an
/// error. A zlib stream's Adler-32 is checked; a gzip member's CRC-32 is its caller's to check.
fn inflate_into(stream: &[u8], out: &mut [u8], gzip: bool, what: &str) -> Result<(usize, usize)> {
    use crate::deflate_decompress::{Error as E, Inflater};
    let mut z = if gzip { Inflater::raw() } else { Inflater::zlib() };
    let (used, written) = z.read(stream, out, 0).map_err(|e| {
        let why = match e {
            E::Checksum => "an Adler-32 that does not match its data",
            E::Header => "not a zlib stream",
            E::TooFarBack => "a back-reference before the start of the data",
            E::Data => "invalid Deflate data",
        };
        bad(format!("{what}: {why}"))
    })?;
    if !z.is_done() {
        // With room left in the output, the stream was cut short. With the output full, it goes on, or was
        // cut short too if all of it was read.
        let more = format!("{what} decompressing to more than {} bytes", out.len());
        return Err(bad(if written < out.len() {
            format!("{what}: a truncated stream")
        } else if used < stream.len() {
            more
        } else {
            format!("{more}, or a stream cut short")
        }));
    }
    Ok((written, used))
}

/// A zlib stream (or a gzip member) inflated into a buffer of at most `most` bytes, allocated
/// fallibly, and the bytes of `stream` read: [`inflate_into`].
fn inflated(stream: &[u8], most: usize, gzip: bool, what: &str) -> Result<(Vec<u8>, usize)> {
    let mut out = crate::dataset::fallible::filled(most, 0u8, "a Zarr chunk's decoded bytes")?;
    let (n, used) = inflate_into(stream, &mut out, gzip, what)?;
    out.truncate(n);
    Ok((out, used))
}

/// The first gzip member (RFC 1952) of a chunk decoded to at most `most` bytes, its CRC-32 and
/// size checked against its trailer. A chunk is one member as numcodecs and GDAL write it, its
/// trailer the chunk's last 8 bytes; when those do not match, the chunk is decoded again by
/// flate2's reader, which finds the member's own trailer and leaves what follows (padding, or more
/// members) unread. A header with a CRC-16 of its own, which numcodecs and GDAL do not write, is
/// left to flate2's reader, which checks it.
fn gunzip(b: &[u8], most: usize) -> Result<Vec<u8>> {
    let by_flate2 = || {
        let mut out = buffer(most.saturating_add(1), "a Zarr chunk's decoded bytes")?;
        let gz = flate2::read::GzDecoder::new(b);
        std::io::Read::read_to_end(&mut std::io::Read::take(gz, (most as u64).saturating_add(1)), &mut out)
            .map_err(|e| bad(format!("gzip: a chunk: {e}")))?;
        if out.len() > most {
            return Err(bad(format!("gzip: a chunk decompressing to more than {most} bytes")));
        }
        Ok(out)
    };
    let truncated = || bad("gzip: a truncated member");
    let Some(&[0x1f, 0x8b, 8, flags]) = b.get(..4) else {
        return Err(bad("gzip: not a Deflate gzip member"));
    };
    if flags & 0xe0 != 0 {
        // Reserved flags, refused as zlib refuses them.
        return Err(bad("gzip: a member header with reserved flags set"));
    }
    let mut at = 10usize;
    if flags & 0x04 != 0 {
        let x = b.get(at..at + 2).ok_or_else(truncated)?;
        at += 2 + usize::from(u16::from_le_bytes([x[0], x[1]]));
    }
    // A file name, then a comment, each ending in a zero byte.
    for flag in [0x08, 0x10] {
        if flags & flag != 0 {
            at += 1 + b.get(at..).and_then(|r| r.iter().position(|&c| c == 0)).ok_or_else(truncated)?;
        }
    }
    if flags & 0x02 != 0 {
        return by_flate2();
    }
    let tail = b.len().checked_sub(8).filter(|&t| t >= at).ok_or_else(truncated)?;
    let (out, used) = inflated(&b[at..], most, true, "gzip: a chunk")?;
    let crc = zlib_rs::crc32::crc32(0, &out) as usize;
    // The last 8 bytes are the member's own trailer only if its data ends right before them.
    let own = at + used == tail;
    if own && le_u32_at(b, tail) == Some(crc) && le_u32_at(b, tail + 4) == Some(out.len() as u32 as usize) {
        return Ok(out);
    }
    drop(out);
    by_flate2()
}

/// Decodes one chunk's bytes, to at most `most` bytes: more is an error rather than an allocation
/// of whatever a small chunk expands to, and a size the chunk states past `most` is refused
/// before it is allocated.
fn decompress(codec: &Codec, b: Vec<u8>, most: usize) -> Result<Vec<u8>> {
    let out = match codec {
        Codec::Zlib => inflated(&b, most, false, "zlib: a chunk")?.0,
        Codec::Gzip => gunzip(&b, most)?,
        Codec::Zstd => zstd_decode(&b, most)?,
        Codec::Lz4 => {
            // numcodecs' LZ4: the uncompressed size (u32, little-endian), then an LZ4 block,
            // decoded into a buffer of that size.
            let (size, block) = lz4_flex::block::uncompressed_size(&b).map_err(|e| bad(format!("LZ4: {e}")))?;
            if size > most {
                return Err(bad(format!("LZ4: a chunk declaring {size} bytes, more than {most}")));
            }
            lz4_into(block, size, "LZ4")?
        }
        Codec::Blosc => blosc_decompress(&b, most)?,
        Codec::Pcodec(stored) => pcodec_decode(&b, *stored, most)?,
        Codec::Crc32c => {
            let mut out = b;
            out.truncate(out.len().saturating_sub(4));
            return Ok(out);
        }
        Codec::Shuffle(size) => {
            if b.len() > most {
                return Err(bad(format!("shuffle: a chunk of {} bytes, more than {most}", b.len())));
            }
            let n = b.len() / size;
            // One element or none is as it was, whatever size the metadata gives.
            if *size == 1 || n <= 1 {
                return Ok(b);
            }
            let mut out = buffer(b.len(), "a Zarr chunk's decoded bytes")?;
            out.resize(b.len(), 0);
            interleave_avx2(&b, n, 0, &mut out, *size, n);
            // Bytes past the last whole element are left in place.
            out[n * size..].copy_from_slice(&b[n * size..]);
            out
        }
    };
    recycle(b);
    Ok(out)
}

/// Decompresses a pcodec file of `stored` numbers (its type is checked), to at most `most` bytes.
fn pcodec_decode(b: &[u8], stored: Stored, most: usize) -> Result<Vec<u8>> {
    use half::slice::HalfBitsSliceExt;
    let size = stored.size();
    let mut out = buffer(most, "a Zarr chunk's decoded bytes")?;
    out.resize(most / size * size, 0);
    macro_rules! decode {
        ($t:ty $(, $half:ident)?) => {
            // The allocator aligns a buffer for any number.
            bytemuck::try_cast_slice_mut::<u8, $t>(&mut out)
                .map_err(|e| bad(format!("pcodec: {e}")))
                .and_then(|out| pco::standalone::simple_decompress_into(b, out$(.$half::<half::f16>())?).map_err(|e| bad(format!("pcodec: {e}"))))
        };
    }
    let progress = match stored {
        Stored::F16 => decode!(u16, reinterpret_cast_mut),
        Stored::Type(t) => match t {
            DataType::U8 | DataType::I8 => Err(bad("pcodec: 8-bit numbers are not supported, as numcodecs does not write them")),
            DataType::U16 => decode!(u16),
            DataType::I16 => decode!(i16),
            DataType::U32 => decode!(u32),
            DataType::I32 => decode!(i32),
            DataType::U64 => decode!(u64),
            DataType::I64 => decode!(i64),
            DataType::F32 => decode!(f32),
            DataType::F64 => decode!(f64),
        },
    }?;
    if !progress.finished {
        return Err(bad(format!("pcodec: a chunk decompressing to more than {most} bytes")));
    }
    out.truncate(progress.n_processed * size);
    if cfg!(target_endian = "big") {
        // As the chunks of the other codecs.
        out.chunks_exact_mut(size).for_each(<[u8]>::reverse);
    }
    Ok(out)
}

/// The bytes past a block's end that `zrip` keeps room for in its output, which a buffer it
/// decodes into needs besides the output so that it does not grow.
const ZRIP_SLACK: usize = 64;

/// Decompresses every frame of `b`, to at most `most` bytes: more is an error rather than an
/// allocation of whatever a small chunk expands to. The output is reserved at once, fallibly.
fn zstd_decode(b: &[u8], most: usize) -> Result<Vec<u8>> {
    let mut out = buffer(most.saturating_add(ZRIP_SLACK), "a Zarr chunk's decoded bytes")?;
    ZSTD.with_borrow_mut(|z| z.decompress_into_with_limit(b, &mut out, most)).map_err(|e| zstd_error(e, most))?;
    Ok(out)
}

/// Decompresses every frame of `b` into `out`, more than `out.len()` bytes being an error, and
/// returns how many bytes it decoded.
fn zstd_into(b: &[u8], out: &mut [u8]) -> Result<usize> {
    ZSTD.with_borrow_mut(|z| z.decompress_to_slice(b, out)).map_err(|e| zstd_error(e, out.len()))
}

fn zstd_error(e: zrip::DecompressError, most: usize) -> Error {
    match e {
        zrip::DecompressError::OutputTooSmall => bad(format!("zstd: a chunk decompressing to more than {most} bytes")),
        e => bad(format!("zstd: {e}")),
    }
}

thread_local! {
    /// This thread's Zstandard decoder, its tables and buffers reused from stream to stream (a
    /// Blosc chunk holds one per block). Each thread keeps its own for its lifetime: a fixed
    /// workspace, a block's literals and the entropy tables.
    static ZSTD: std::cell::RefCell<zrip::DecompressContext> = std::cell::RefCell::new(zrip::DecompressContext::new());
}

/// Decompresses a Blosc (version 1 format) buffer of at most `most` bytes: a header declaring more
/// is refused before anything is allocated, and each block decompresses to its size or is an
/// error, as in c-blosc. A block is decompressed into the output; a byte-shuffled one is
/// decompressed into a reused scratch block and interleaved into the output, and a bit-shuffled
/// one has its byte planes built in the scratch and interleaved back. LZ4, Zstandard and stored
/// streams are decoded in place, the other compressors through their decoder's buffer.
fn blosc_decompress(src: &[u8], most: usize) -> Result<Vec<u8>> {
    if src.len() < 16 {
        return Err(bad("Blosc: truncated header"));
    }
    let flags = src[2];
    let typesize = src[3].max(1) as usize;
    let nbytes = le_u32_at(src, 4).unwrap_or(0);
    if nbytes > most {
        return Err(bad(format!("Blosc: a chunk declaring {nbytes} bytes, more than {most}")));
    }
    let blocksize = le_u32_at(src, 8).unwrap_or(0).max(1);
    if flags & 0x02 != 0 {
        return copied(src.get(16..16 + nbytes).ok_or_else(|| bad("Blosc: truncated data"))?, "a Blosc chunk");
    }
    let nblocks = nbytes.div_ceil(blocksize);
    let byte_shuffle = flags & 0x01 != 0 && typesize > 1;
    let bit_shuffle = flags & 0x01 == 0 && flags & 0x04 != 0;
    let size = blocksize.min(nbytes);
    // Blocks over the kept size: the chunk and the scratch (one block, allocated once before the
    // block loop) are zeroed by the allocator and become resident only as they are written. Once
    // the first block has gone through the scratch, it stays resident beside the decoder's output:
    // up to one block more than without a scratch. Smaller blocks: both are written up front,
    // which is faster; the extra is again one block.
    let large = size > BLOSC_SCRATCH_KEPT;
    let mut out = if large {
        crate::dataset::fallible::filled(nbytes, 0u8, "a Blosc chunk")?
    } else if let Some(mut spare) = spare(nbytes) {
        spare.resize(nbytes, 0);
        spare
    } else {
        crate::dataset::fallible::filled_now(nbytes, 0u8, "a Blosc chunk")?
    };
    // A byte-shuffled block before its unshuffle, or a bit-shuffled one's byte planes: this
    // thread's, reused from chunk to chunk rather than allocated and zeroed for each.
    let mut block = if large { Vec::new() } else { BLOSC_SCRATCH.take() };
    if (byte_shuffle || bit_shuffle) && block.len() < size {
        if large {
            block = crate::dataset::fallible::filled(size, 0u8, "a Blosc block")?;
        } else {
            let more = size - block.len();
            crate::dataset::fallible::reserve(&mut block, more, "a Blosc block")?;
            block.resize(size, 0);
        }
    }
    let decoded = blosc_blocks(src, flags, typesize, blocksize, nblocks, (byte_shuffle, bit_shuffle), &mut out, &mut block);
    // Kept for the next chunk only when small: a chunk of large blocks does not leave it held, nor
    // replace the scratch kept from an earlier chunk.
    if !large && block.capacity() <= BLOSC_SCRATCH_KEPT {
        BLOSC_SCRATCH.set(block);
    }
    decoded.map(|()| out)
}

/// The most bytes a thread's Blosc scratch block keeps between chunks.
const BLOSC_SCRATCH_KEPT: usize = 1 << 20;

thread_local! {
    /// This thread's Blosc scratch block: see [`blosc_decompress`].
    static BLOSC_SCRATCH: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Decompresses the `nblocks` blocks of a Blosc chunk `src` into `out`, unshuffling them (the
/// flags `byte_shuffle`, `bit_shuffle`) through the scratch `block`, at least a block long when
/// used.
#[allow(clippy::too_many_arguments)]
fn blosc_blocks(
    src: &[u8],
    flags: u8,
    typesize: usize,
    blocksize: usize,
    nblocks: usize,
    (byte_shuffle, bit_shuffle): (bool, bool),
    out: &mut [u8],
    block: &mut [u8],
) -> Result<()> {
    let compressor = flags >> 5;
    for (j, dst) in out.chunks_mut(blocksize).enumerate().take(nblocks) {
        let bsize = dst.len();
        let nsplits = blosc_splits(flags, typesize, blocksize, bsize < blocksize);
        let pos = le_u32_at(src, 16 + 4 * j).ok_or_else(|| bad("Blosc: truncated block offsets"))?;
        if bit_shuffle && bsize >= typesize {
            // Decompressed in place, its byte planes in the scratch block, interleaved back.
            blosc_block(src, pos, nsplits, compressor, dst)?;
            bit_unshuffle(dst, &mut block[..bsize], typesize, src[0], true);
        } else if byte_shuffle {
            blosc_block(src, pos, nsplits, compressor, &mut block[..bsize])?;
            // The block holds byte 0 of every element, then byte 1...
            let n = bsize / typesize;
            // 2-byte elements interleaved faster in the baseline build than in the AVX2 one (measured
            // on x86-64 with AVX2).
            if typesize == 2 {
                interleave(&block[..bsize], dst, typesize, n);
            } else {
                interleave_avx2(&block[..bsize], n, 0, dst, typesize, n);
            }
            dst[n * typesize..].copy_from_slice(&block[n * typesize..bsize]);
        } else {
            blosc_block(src, pos, nsplits, compressor, dst)?;
        }
    }
    Ok(())
}

/// How many streams a Blosc block holds: one per byte of the element for blocks of 128 elements
/// or more (not the last, shorter one), unless the header forbids it.
fn blosc_splits(flags: u8, typesize: usize, blocksize: usize, leftover: bool) -> usize {
    let split = flags & 0x10 == 0 && typesize <= 16 && blocksize / typesize >= 128 && !leftover;
    if split { typesize } else { 1 }
}

/// Where the elements `first..first + count` (of `size` bytes) of a chunk go: calls `write(from,
/// dst)` for each run `dst` of the read's output they are placed in, `from` elements into the
/// range, `dst` being `dst.len() / size` of them. Nothing is called for elements outside the read.
type Place<'a> = dyn FnMut(usize, usize, &mut dyn FnMut(usize, &mut [u8])) + 'a;

/// Whether a Blosc chunk of `n` elements of `size` bytes is one [`blosc_place`] reads: byte or bit
/// shuffled with the element as its type, blocks of whole elements.
fn blosc_places(src: &[u8], n: usize, size: usize) -> bool {
    let (Some(nbytes), Some(blocksize)) = (le_u32_at(src, 4), le_u32_at(src, 8)) else { return false };
    if src.len() < 16 || src[3] as usize != size || size < 2 || n.checked_mul(size) != Some(nbytes) {
        return false;
    }
    // A bit-shuffled block has its planes beside it in the scratch.
    let scratch = match src[2] & 0x07 {
        0x01 | 0x05 => blocksize.min(nbytes),
        0x04 => blocksize.min(nbytes).saturating_mul(2),
        _ => return false,
    };
    blocksize > 0 && blocksize % size == 0 && scratch <= BLOSC_SCRATCH_KEPT
}

/// Decompresses the shuffled Blosc chunk `src` ([`blosc_places`]) block by block into `place`,
/// each block unshuffled into the output rows it belongs to rather than into a buffer of the whole
/// chunk that is copied there afterwards. Errors as [`blosc_decompress`] does. Kept apart from
/// [`blosc_blocks`] so that the copy it replaces is not made; the rules for each block are the
/// same, and `blosc_blocks_are_unshuffled_into_the_regions_rows` pins the two to the same bytes.
fn blosc_place(src: &[u8], size: usize, place: &mut Place) -> Result<()> {
    let flags = src[2];
    let bit = flags & 0x01 == 0;
    let nbytes = le_u32_at(src, 4).unwrap_or(0);
    let blocksize = le_u32_at(src, 8).unwrap_or(0);
    let mut scratch = BLOSC_SCRATCH.take();
    let wanted = blocksize.min(nbytes) * if bit { 2 } else { 1 };
    let mut run = || -> Result<()> {
        if scratch.len() < wanted {
            let more = wanted - scratch.len();
            crate::dataset::fallible::reserve(&mut scratch, more, "a Blosc block")?;
            scratch.resize(wanted, 0);
        }
        for j in 0..nbytes.div_ceil(blocksize) {
            let bsize = blocksize.min(nbytes - j * blocksize);
            let nsplits = blosc_splits(flags, size, blocksize, bsize < blocksize);
            let pos = le_u32_at(src, 16 + 4 * j).ok_or_else(|| bad("Blosc: truncated block offsets"))?;
            let (data, beside) = scratch.split_at_mut(bsize);
            blosc_block(src, pos, nsplits, flags >> 5, data)?;
            let nelems = bsize / size;
            // The elements read from the planes (the first `whole`, byte `k` of element `e` being
            // byte `e` of plane `k`, `stride` bytes apart); a bit-shuffled block's others stay as decoded.
            let (planes, stride, whole): (&[u8], usize, usize) = if bit {
                let whole = if src[0] <= 2 && !nelems.is_multiple_of(8) { 0 } else { nelems - nelems % 8 };
                if whole > 0 {
                    bit_unshuffle(data, &mut beside[..bsize], size, src[0], false);
                }
                (&beside[..bsize], whole, whole)
            } else {
                (&data[..], nelems, nelems)
            };
            let data = &data[..];
            place(j * blocksize / size, nelems, &mut |from, dst| {
                let count = dst.len() / size;
                let planed = count.min(whole.saturating_sub(from));
                // 2-byte elements interleaved faster in the baseline build, as in `blosc_blocks`.
                if size == 2 {
                    interleave_from(planes, stride, from, dst, size, planed);
                } else {
                    interleave_avx2(planes, stride, from, dst, size, planed);
                }
                dst[planed * size..].copy_from_slice(&data[(from + planed) * size..(from + count) * size]);
            });
        }
        Ok(())
    };
    let done = run();
    if scratch.capacity() <= BLOSC_SCRATCH_KEPT {
        BLOSC_SCRATCH.set(scratch);
    }
    done
}

/// The little-endian `u32` at offset `i` of `src`, if it holds one.
fn le_u32_at(src: &[u8], i: usize) -> Option<usize> {
    src.get(i..i.checked_add(4)?).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
}

/// Decompresses the `nsplits` streams of a Blosc block, from offset `pos` of `src`, into `dst`,
/// each into its equal share of it: a stream decompressing to fewer bytes than its share (which
/// would leave the rest of its share as zeros, or as an earlier chunk's bytes in the scratch) or
/// to more is an error.
fn blosc_block(src: &[u8], mut pos: usize, nsplits: usize, compressor: u8, dst: &mut [u8]) -> Result<()> {
    let bsize = dst.len();
    let neblock = bsize / nsplits;
    let short = |n: usize| bad(format!("Blosc: a block decompressing to {n} bytes, {bsize} expected"));
    if neblock == 0 || neblock * nsplits != bsize {
        return Err(bad(format!("Blosc: a block of {bsize} bytes in {nsplits} streams")));
    }
    for (k, part) in dst.chunks_exact_mut(neblock).enumerate() {
        let cbytes = le_u32_at(src, pos).ok_or_else(|| bad("Blosc: truncated block"))?;
        pos += 4;
        let stream = pos.checked_add(cbytes).and_then(|end| src.get(pos..end)).ok_or_else(|| bad("Blosc: truncated stream"))?;
        pos += cbytes;
        // Each into at most the `neblock` bytes it stands for.
        let put = |part: &mut [u8], decoded: Vec<u8>| -> Result<usize> {
            let n = decoded.len();
            let dst =
                part.get_mut(..n).ok_or_else(|| bad(format!("Blosc: a stream decompressing to {n} bytes, more than its {neblock}")))?;
            dst.copy_from_slice(&decoded);
            Ok(n)
        };
        let n = match compressor {
            _ if cbytes == neblock => {
                part.copy_from_slice(stream);
                neblock
            }
            0 => put(part, blosclz_decompress(stream, neblock)?)?,
            1 => lz4_flex::block::decompress_into(stream, part).map_err(|e| bad(format!("Blosc LZ4: {e}")))?,
            3 => inflate_into(stream, part, false, "Blosc zlib: a block")?.0,
            4 => zstd_into(stream, part)?,
            c => return Err(Error::Unsupported(format!("Blosc compressor {c} is not supported"))),
        };
        if n != neblock {
            return Err(short(k * neblock + n));
        }
    }
    Ok(())
}

/// Interleaves `typesize` planes of `n` bytes, at the start of `planes`, into the first
/// `n * typesize` bytes of `out`: byte `k` of element `e` is byte `e` of plane `k`. Common element
/// sizes take a loop of their size, which the compiler turns into vector instructions.
#[inline(always)]
fn interleave(planes: &[u8], out: &mut [u8], typesize: usize, n: usize) {
    interleave_from(planes, n, 0, out, typesize, n)
}

/// [`interleave`] of the `count` elements from element `from` of `typesize` planes `stride` bytes
/// apart, into the first `count * typesize` bytes of `out`.
#[inline(always)]
fn interleave_from(planes: &[u8], stride: usize, from: usize, out: &mut [u8], typesize: usize, count: usize) {
    #[inline(always)]
    fn fixed<const T: usize>(planes: &[u8], stride: usize, from: usize, out: &mut [u8], count: usize) {
        let p: [&[u8]; T] = std::array::from_fn(|k| &planes[k * stride + from..k * stride + from + count]);
        for (e, item) in out[..count * T].as_chunks_mut::<T>().0.iter_mut().enumerate() {
            for k in 0..T {
                item[k] = p[k][e];
            }
        }
    }
    match typesize {
        1 => out[..count].copy_from_slice(&planes[from..from + count]),
        2 => fixed::<2>(planes, stride, from, out, count),
        4 => fixed::<4>(planes, stride, from, out, count),
        8 => fixed::<8>(planes, stride, from, out, count),
        _ => {
            for k in 0..typesize {
                for (e, &b) in planes[k * stride + from..k * stride + from + count].iter().enumerate() {
                    out[e * typesize + k] = b;
                }
            }
        }
    }
}

avx2_rows! {
    /// [`interleave_from`], in AVX2 instructions where the CPU has them.
    fn interleave_avx2[](planes: &[u8], stride: usize, from: usize, out: &mut [u8], typesize: usize, count: usize) {
        interleave_from(planes, stride, from, out, typesize, count)
    }
}

avx2_rows! {
    /// Undoes Blosc's bit shuffle of `block` in place, with `planes` (as large) as scratch: bit `kk`
    /// of byte `j` of element `i` is stored at bit `(j * 8 + kk) * n + i`
    /// (least significant bit first), over a multiple `n` of 8 elements (Blosc format version 2
    /// leaves blocks of other sizes as they are; later versions leave the rest in place). Without
    /// `back`, the planes are left in `planes` rather than interleaved back into `block`.
    ///
    /// Eight elements at a time: bits `kk` of byte `j` of elements `8g..8g + 8` are byte `g` of bit
    /// row `j * 8 + kk`, so the eight rows' bytes `g` are an 8 x 8 bit matrix whose transpose holds
    /// byte `j` of the eight elements, written to byte plane `j`; the planes are then interleaved. A
    /// bit at a time, 4.7 MB of int8 TESSERA embeddings took about 100 ms in WebAssembly.
    ///
    /// The matrices of `BIT_LANES` x 8 consecutive groups are built together, from 8 bytes of each
    /// row in each lane (an 8 x 8 byte transpose), and transposed together: operations on whole
    /// arrays of lanes, which the AVX2 build runs in vector registers.
    fn bit_unshuffle[](block: &mut [u8], planes: &mut [u8], typesize: usize, version: u8, back: bool) {
        const BIT_LANES: usize = 4;
        let bsize = block.len();
        let nelems = bsize / typesize;
        if version <= 2 && !nelems.is_multiple_of(8) {
            return;
        }
        let n = nelems - nelems % 8;
        let row = n / 8;
        for j in 0..typesize {
            let rows: [&[u8]; 8] = std::array::from_fn(|kk| &block[(j * 8 + kk) * row..(j * 8 + kk + 1) * row]);
            let words: [&[[u8; 8]]; 8] = std::array::from_fn(|kk| rows[kk].as_chunks::<8>().0);
            let plane = &mut planes[j * n..(j + 1) * n];
            let (whole, _) = plane.as_chunks_mut::<{ 64 * BIT_LANES }>();
            for (m, dst) in whole.iter_mut().enumerate() {
                // Word `kk` of lane `l`: bytes `8g..8g + 8` of row `kk`, for `g = m * BIT_LANES + l`.
                let mut a: [[u64; BIT_LANES]; 8] =
                    std::array::from_fn(|kk| std::array::from_fn(|l| u64::from_le_bytes(words[kk][m * BIT_LANES + l])));
                // Byte `g` of word `kk` to byte `kk` of word `g`: blocks of 4, 2 then 1 bytes swapped
                // across the diagonal.
                for (s, low) in [(4usize, 0x0000_0000_FFFF_FFFFu64), (2, 0x0000_FFFF_0000_FFFF), (1, 0x00FF_00FF_00FF_00FF)] {
                    for k in (0..8).filter(|k| k & s == 0) {
                        let (x, y) = (a[k], a[k + s]);
                        let t: [u64; BIT_LANES] = std::array::from_fn(|l| ((x[l] >> (8 * s)) ^ y[l]) & low);
                        a[k] = std::array::from_fn(|l| x[l] ^ (t[l] << (8 * s)));
                        a[k + s] = std::array::from_fn(|l| y[l] ^ t[l]);
                    }
                }
                for word in &mut a {
                    for x in word.iter_mut() {
                        *x = transpose_bits_8x8(*x);
                    }
                }
                let out = dst.as_chunks_mut::<8>().0;
                for l in 0..BIT_LANES {
                    for (g, word) in a.iter().enumerate() {
                        out[8 * l + g] = word[l].to_le_bytes();
                    }
                }
            }
            // The groups past the last whole lanes, one at a time.
            let done = whole.len() * 8 * BIT_LANES;
            for (g, dst) in plane[8 * done..].as_chunks_mut::<8>().0.iter_mut().enumerate() {
                let x = u64::from_le_bytes(std::array::from_fn(|kk| rows[kk][done + g]));
                *dst = transpose_bits_8x8(x).to_le_bytes();
            }
        }
        // The bytes past the last 8 elements are left in place.
        if back {
            interleave(planes, block, typesize, n);
        }
    }
}

/// Transposes an 8 x 8 bit matrix held in a `u64`, byte `i` its row `i` and bit `j` of a byte its
/// column `j`: bit `j` of byte `i` goes to bit `i` of byte `j` (Hacker's Delight, 7-3).
#[inline(always)]
fn transpose_bits_8x8(mut x: u64) -> u64 {
    let t = (x ^ (x >> 7)) & 0x00AA_00AA_00AA_00AA;
    x ^= t ^ (t << 7);
    let t = (x ^ (x >> 14)) & 0x0000_CCCC_0000_CCCC;
    x ^= t ^ (t << 14);
    let t = (x ^ (x >> 28)) & 0x0000_0000_F0F0_F0F0;
    x ^ t ^ (t << 28)
}

/// BloscLZ decompression (a FastLZ variant), to at most `maxout` bytes: more is an error, as in
/// c-blosc.
fn blosclz_decompress(src: &[u8], maxout: usize) -> Result<Vec<u8>> {
    const MAX_DISTANCE: usize = 8191;
    let err = || bad("BloscLZ: corrupt stream");
    let past = || bad(format!("BloscLZ: a block decompressing to more than {maxout} bytes"));
    let mut out = buffer(maxout, "a BloscLZ block")?;
    let mut ip = 0usize;
    let mut ctrl = (*src.first().ok_or_else(err)? & 31) as usize;
    ip += 1;
    loop {
        if ctrl >= 32 {
            let mut len = (ctrl >> 5) - 1;
            let mut ofs = (ctrl & 31) << 8;
            if len == 6 {
                loop {
                    let code = *src.get(ip).ok_or_else(err)?;
                    ip += 1;
                    len += code as usize;
                    if code != 255 {
                        break;
                    }
                }
            }
            let code = *src.get(ip).ok_or_else(err)? as usize;
            ip += 1;
            len += 3;
            let mut back = ofs + code + 1;
            if code == 255 && ofs == (31 << 8) {
                ofs = ((*src.get(ip).ok_or_else(err)? as usize) << 8) | *src.get(ip + 1).ok_or_else(err)? as usize;
                ip += 2;
                back = ofs + MAX_DISTANCE + 1;
            }
            let start = out.len().checked_sub(back).ok_or_else(err)?;
            if out.len() + len > maxout {
                return Err(past());
            }
            for k in 0..len {
                let b = out[start + k];
                out.push(b);
            }
        } else {
            let n = ctrl + 1;
            if out.len() + n > maxout {
                return Err(past());
            }
            out.extend_from_slice(src.get(ip..ip + n).ok_or_else(err)?);
            ip += n;
        }
        if ip >= src.len() {
            break;
        }
        ctrl = src[ip] as usize;
        ip += 1;
    }
    Ok(out)
}

/// Converts a chunk's decoded bytes (`n` stored elements) to little-endian elements of the
/// array's type, in the stored order: in place when they are stored as that type, so that a chunk
/// is not held twice; otherwise into a buffer allocated fallibly.
fn to_array_elements(p: &Pipeline, mut data: Vec<u8>, n: usize, t: DataType) -> Result<Vec<u8>> {
    let size = t.size_bytes();
    let stored = p.stored.unwrap_or(Stored::Type(t));
    let ssize = stored.size();
    if data.len() < n * ssize {
        return Err(bad(format!("holds {} bytes, expected {}", data.len(), n * ssize)));
    }
    if !p.converts(t) {
        data.truncate(n * size);
        if !p.little_endian && size > 1 {
            for e in data.chunks_mut(size) {
                e.reverse();
            }
        }
        return Ok(data);
    }
    let f32_math = t == DataType::F32;
    let mut out = buffer(n * size, "a Zarr chunk")?;
    for e in data[..n * ssize].chunks(ssize) {
        let mut v = stored.read(e, p.little_endian);
        for step in p.steps.iter().rev() {
            match step {
                Step::Cast { decode } => {
                    if let Some((_, to)) = decode.iter().find(|(from, _)| *from == v || (from.is_nan() && v.is_nan())) {
                        v = *to;
                    }
                }
                Step::ScaleOffset { scale, offset } => {
                    v = if f32_math { ((v as f32) / (*scale as f32) + (*offset as f32)) as f64 } else { v / scale + offset };
                }
            }
        }
        super::gtiff_write::encode_sample_le(t, v, &mut out);
    }
    Ok(out)
}

/// `n` copies of the element `fill`, allocated fallibly, an error rather than the end of the
/// process: zeros come from the allocator zeroed, their pages untouched until written.
fn repeated(fill: &[u8], n: usize, what: &str) -> Result<Vec<u8>> {
    let len = n.checked_mul(fill.len()).ok_or_else(|| crate::dataset::fallible::out_of_memory(None, what))?;
    if fill.iter().all(|&b| b == 0) {
        return Ok(crate::dataset::fallible::filled(len, 0u8, what)?);
    }
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, len, what)?;
    if n == 0 {
        return Ok(out);
    }
    // Doubling: a few large copies rather than one per element.
    out.extend_from_slice(fill);
    while out.len() < len {
        out.extend_from_within(..out.len().min(len - out.len()));
    }
    Ok(out)
}

/// The region of an array a group of bands is read from: its `start` and `shape`, the strides of
/// a column and a row of the window in it, and the offset of each band's values.
struct GroupRegion {
    start: Vec<usize>,
    shape: Vec<usize>,
    xs: usize,
    ys: usize,
    band_offsets: Vec<usize>,
}

impl GroupRegion {
    /// Whether the region's elements are the `len` values of the window of `w.width` columns in
    /// their order (north up, along rows, the bands one after another as asked, nothing else).
    fn is_window(&self, w: crate::Window, len: usize) -> bool {
        self.xs == 1
            && self.ys == w.width
            && self.band_offsets.iter().enumerate().all(|(k, &o)| o == k * w.width * w.height)
            && self.shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d)) == Some(len)
    }
}

/// A decoded chunk: its little-endian elements in the order they are stored, `strides` elements
/// apart along each of the array's dimensions. A chunk in Fortran order, or transposed, is read in
/// place rather than copied into C order, so that it is held once.
struct Decoded {
    bytes: Vec<u8>,
    strides: Vec<usize>,
}

/// The distance, in elements, between neighbours along each of the array's dimensions in a chunk
/// of shape `cshape` stored in `order` (stored dimension `i` is the array's `order[i]`), or in C
/// order.
fn strides(order: Option<&[usize]>, cshape: &[usize]) -> Vec<usize> {
    let c_order: Vec<usize> = (0..cshape.len()).collect();
    let mut out = vec![0; cshape.len()];
    let mut step = 1usize;
    for &d in order.unwrap_or(&c_order).iter().rev() {
        out[d] = step;
        step = step.saturating_mul(cshape[d]);
    }
    out
}

/// Decodes a chunk of shape `cshape` into little-endian elements of type `t`, in the order they
/// are stored (a shard's, in C order), inner chunks of a shard missing from it set to `fill` (one
/// element). A chunk past [`MAX_CHUNK_BYTES`] is refused unless `allow_big`, and so is a chunk
/// whose decoding allocates more than the memory the process can use; each codec's output is
/// bounded by what the chunk needs ([`Pipeline::output_bounds`]).
fn chunk_buffer(p: &Pipeline, raw: Vec<u8>, cshape: &[usize], t: DataType, fill: &[u8], allow_big: bool) -> Result<Decoded> {
    p.check_chunk_size(cshape, t, allow_big)?;
    let n = element_count(cshape)?;
    if p.shard.is_none() {
        // Refused before it is reserved: where the system overcommits memory, a reservation the
        // process cannot hold succeeds, and the process is killed as the decoder writes it.
        let bytes = p.decoding_bytes(cshape, t)?;
        crate::dataset::fallible::check_usable(Some(bytes), || "cannot allocate a Zarr chunk's decoded bytes".into()).map_err(limited)?;
    }
    let mut data = raw;
    for (c, most) in p.codecs.iter().zip(p.output_bounds(cshape, t)?) {
        data = decompress(c, data, most)?;
    }
    if let Some(shard) = &p.shard {
        let (count, index_len) = shard.index_len(cshape)?;
        if data.len() < index_len {
            return Err(bad("shard smaller than its index"));
        }
        let index_start = if shard.index_at_start { 0 } else { data.len() - index_len };
        let index = parse_index(&data[index_start..index_start + count * 16]);
        let mut out = repeated(fill, n, "a Zarr shard")?;
        let inner_grid: Vec<usize> = cshape.iter().zip(&shard.chunks).map(|(c, i)| c.div_ceil(*i)).collect();
        let zeros = vec![0usize; cshape.len()];
        for (j, entry) in index.iter().enumerate() {
            let Some((o, l)) = *entry else { continue };
            let chunk = copied(
                data.get(
                    usize::try_from(o).map_err(|_| bad("shard offset exceeds address space"))?
                        ..usize::try_from(o.checked_add(l).ok_or_else(|| bad("shard index out of range"))?)
                            .map_err(|_| bad("shard offset exceeds address space"))?,
                )
                .ok_or_else(|| bad("shard index out of range"))?,
                "a Zarr chunk",
            )?;
            let buf = chunk_buffer(&shard.inner, chunk, &shard.chunks, t, fill, allow_big)?;
            let origin: Vec<usize> = unravel(j, &inner_grid).iter().zip(&shard.chunks).map(|(i, c)| i * c).collect();
            scatter_strided(&buf.bytes, &buf.strides, &origin, &shard.chunks, &mut out, &zeros, cshape, t.size_bytes());
        }
        return Ok(Decoded { bytes: out, strides: stored_strides(p, cshape) });
    }
    Ok(Decoded { bytes: to_array_elements(p, data, n, t)?, strides: stored_strides(p, cshape) })
}

/// The [`strides`] of a chunk of shape `cshape` that `p` decodes ([`chunk_buffer`]): a shard
/// decoded whole is in C order, another chunk in the order it is stored.
fn stored_strides(p: &Pipeline, cshape: &[usize]) -> Vec<usize> {
    strides(if p.shard.is_some() { None } else { p.order.as_deref() }, cshape)
}

/// A shard index: `(offset, length)` of each inner chunk, `None` for missing ones.
fn parse_index(b: &[u8]) -> Vec<Option<(u64, u64)>> {
    b.as_chunks::<16>()
        .0
        .iter()
        .map(|e| {
            let o = u64::from_le_bytes(e[..8].try_into().unwrap_or_default());
            let l = u64::from_le_bytes(e[8..].try_into().unwrap_or_default());
            (o != u64::MAX || l != u64::MAX).then_some((o, l))
        })
        .collect()
}

/// The grid position of the `j`-th cell (C order) of a grid.
fn unravel(mut j: usize, grid: &[usize]) -> Vec<usize> {
    let mut idx = vec![0; grid.len()];
    for d in (0..grid.len()).rev() {
        idx[d] = j % grid[d].max(1);
        j /= grid[d].max(1);
    }
    idx
}

/// Copies the part of a chunk (C order, shape `cshape`, at `origin`) inside the region of shape
/// `shape` at `start` into the region's buffer (C order), elements of `size` bytes.
fn scatter(chunk: &[u8], origin: &[usize], cshape: &[usize], out: &mut [u8], start: &[usize], shape: &[usize], size: usize) {
    scatter_strided(chunk, &strides(None, cshape), origin, cshape, out, start, shape, size);
}

/// A chunk (its origin and shape), the region it is copied into (its start and shape) and the
/// strides of the chunk's elements, along each dimension.
struct Extents {
    origin: Vec<usize>,
    cshape: Vec<usize>,
    start: Vec<usize>,
    shape: Vec<usize>,
    strides: Vec<usize>,
}

impl Extents {
    /// The extents with each last dimension that the chunk and the region both hold whole joined to
    /// the one before it, while the chunk's elements follow one another across the two: the bands
    /// of an image stored with its bands last are then copied a row of pixels at a time, not a pixel.
    /// `None`, without allocating, when the last dimension does not join, as in most reads of other
    /// arrays. `strides` is `None` for a chunk in C order.
    ///
    /// The origin and the start are given from the lower of the two, along each dimension: what
    /// counts is where one is in the other, and a product of their places in the array could be past
    /// the address space (4 billion elements in WebAssembly) where these are within the chunk or
    /// the region.
    fn joined(origin: &[usize], cshape: &[usize], start: &[usize], shape: &[usize], strides: Option<&[usize]>) -> Option<Self> {
        let last = cshape.len().checked_sub(1).filter(|&d| d > 0)?;
        let follow = strides.is_none_or(|s| s[last - 1] == s[last] * cshape[last]);
        if cshape[last] != shape[last] || origin[last] != start[last] || !follow {
            return None;
        }
        let from_lower = |a: &[usize], b: &[usize]| a.iter().zip(b).map(|(a, b)| a.saturating_sub(*b)).collect();
        let mut e = Self {
            origin: from_lower(origin, start),
            cshape: cshape.to_vec(),
            start: from_lower(start, origin),
            shape: shape.to_vec(),
            strides: strides.map_or_else(|| self::strides(None, cshape), <[usize]>::to_vec),
        };
        while let Some(d) = e.cshape.len().checked_sub(2) {
            let n = e.cshape[d + 1];
            if n != e.shape[d + 1] || e.origin[d + 1] != e.start[d + 1] || e.strides[d] != e.strides[d + 1] * n {
                break;
            }
            e.origin[d] = e.origin[d] * n + e.origin[d + 1];
            e.start[d] = e.start[d] * n + e.start[d + 1];
            e.cshape[d] *= n;
            e.shape[d] *= n;
            e.strides[d] = e.strides[d + 1];
            for v in [&mut e.origin, &mut e.cshape, &mut e.start, &mut e.shape, &mut e.strides] {
                v.truncate(d + 1);
            }
        }
        Some(e)
    }
}

/// [`scatter`] for a chunk whose elements are `strides` elements apart along each dimension: in
/// runs along the last dimension when it is the chunk's fastest (C order), element by element
/// otherwise.
#[allow(clippy::too_many_arguments)]
fn scatter_strided(
    chunk: &[u8],
    strides: &[usize],
    origin: &[usize],
    cshape: &[usize],
    out: &mut [u8],
    start: &[usize],
    shape: &[usize],
    size: usize,
) {
    let nd = cshape.len();
    if nd == 0 {
        out[..size].copy_from_slice(&chunk[..size]);
        return;
    }
    let joined = Extents::joined(origin, cshape, start, shape, Some(strides));
    let (origin, cshape, start, shape, strides) = match &joined {
        Some(e) => (&e.origin[..], &e.cshape[..], &e.start[..], &e.shape[..], &e.strides[..]),
        None => (origin, cshape, start, shape, strides),
    };
    let nd = cshape.len();
    let lo: Vec<usize> = (0..nd).map(|d| origin[d].max(start[d])).collect();
    let hi: Vec<usize> = (0..nd).map(|d| origin[d].saturating_add(cshape[d]).min(start[d].saturating_add(shape[d]))).collect();
    if (0..nd).any(|d| lo[d] >= hi[d]) {
        return;
    }
    let run = (hi[nd - 1] - lo[nd - 1]) * size;
    // The bytes between neighbours along the last dimension, in the chunk.
    let step = strides[nd - 1] * size;
    let mut idx = lo.clone();
    loop {
        let (mut c, mut o) = (0usize, 0usize);
        for d in 0..nd {
            c += (idx[d] - origin[d]) * strides[d];
            o = o * shape[d] + (idx[d] - start[d]);
        }
        let (c, o) = (c * size, o * size);
        if step == size {
            out[o..o + run].copy_from_slice(&chunk[c..c + run]);
        } else {
            for (k, e) in out[o..o + run].chunks_exact_mut(size).enumerate() {
                e.copy_from_slice(&chunk[c + k * step..c + k * step + size]);
            }
        }
        // The next run: dimensions before the last.
        let mut d = nd - 1;
        loop {
            if d == 0 {
                return;
            }
            d -= 1;
            idx[d] += 1;
            if idx[d] < hi[d] {
                break;
            }
            idx[d] = lo[d];
        }
    }
}

/// The part of a chunk (C order, shape `cshape`, at `origin`) inside the region of shape `shape` at
/// `start` that the `count` elements from element `first` of the chunk make, placed in the
/// region's buffer `out` (C order, elements of `size` bytes) as [`Place`] says: `write` is called
/// with each run of `out` they go to, which it fills.
#[allow(clippy::too_many_arguments)]
fn place_elements(
    origin: &[usize],
    cshape: &[usize],
    (first, count): (usize, usize),
    out: &mut [u8],
    start: &[usize],
    shape: &[usize],
    size: usize,
    write: &mut dyn FnMut(usize, &mut [u8]),
) {
    let joined = Extents::joined(origin, cshape, start, shape, None);
    let (origin, cshape, start, shape) = match &joined {
        Some(e) => (&e.origin[..], &e.cshape[..], &e.start[..], &e.shape[..]),
        None => (origin, cshape, start, shape),
    };
    let nd = cshape.len();
    let row = cshape[nd - 1].max(1);
    let (lo, hi) = (origin[nd - 1].max(start[nd - 1]), origin[nd - 1].saturating_add(row).min(start[nd - 1].saturating_add(shape[nd - 1])));
    let outer = &cshape[..nd - 1];
    // The row of the chunk's elements holding element `first`, and its index along each outer dimension.
    let mut r = first / row;
    let mut idx = unravel(r, outer);
    let end = first + count;
    while r * row < end {
        let inside = (0..nd - 1).all(|d| origin[d].checked_add(idx[d]).is_some_and(|p| p >= start[d] && p - start[d] < shape[d]));
        // The row's elements within the range and the region.
        let (a, b) = ((r * row).max(first).max(r * row + lo - origin[nd - 1]), (r * row + row).min(end).min(r * row + hi - origin[nd - 1]));
        if inside && a < b {
            let mut o = 0usize;
            for d in 0..nd - 1 {
                o = o * shape[d] + (origin[d] + idx[d] - start[d]);
            }
            o = o * shape[nd - 1] + (origin[nd - 1] + a - r * row - start[nd - 1]);
            write(a - first, &mut out[o * size..(o + b - a) * size]);
        }
        r += 1;
        for d in (0..nd - 1).rev() {
            idx[d] += 1;
            if idx[d] < outer[d] {
                break;
            }
            idx[d] = 0;
        }
    }
}

/// Byte ranges of a shard closer than this are fetched in one request. Inner chunks are stored in
/// C order, so a window narrower than its shard leaves whole inner chunks between its rows. A gap of
/// 4 KiB, smaller than an inner chunk of real data, leaves those out of the read, as GDAL 3.13.3
/// reads only the inner chunks a window needs; runs of nearly empty inner chunks are still fetched
/// together. A window then takes a request (locally, a read of the file) per row of its inner
/// chunks in a shard, where a gap of 256 KiB took fewer; they are in flight together
/// ([`read_plan`]). Windows of 512 x 512 Float32 pixels over HTTP with inner chunks of 128 x 128
/// and 256 x 256 (50 and 210 KiB compressed) took 1.1 to 1.75 times the requests and as many
/// rounds, and read only their inner chunks' bytes, where they read 1.15 to 1.35 times as many.
const MERGE_GAP: usize = 4 * 1024;
/// The most bytes fetched in one request of inner chunks of a remote store, so that large reads
/// go in parallel: a connection far from the server delivers a large range slowly while its
/// window grows. Reading 34.5 MB of TESSERA embeddings across the Atlantic took a median 9.95 s in
/// runs of 16 MiB and 6.26 s in runs of 1 MiB (8.16 s in runs of 256 KiB, whose requests then cost
/// more).
const MAX_RUN: usize = 1 << 20;
/// [`MAX_RUN`] for a local store, read without round trips.
const MAX_LOCAL_RUN: usize = 16 << 20;

/// The bytes one chunk decoding holds: a chunk's decoded bytes, or, for a shard read by parts, an
/// inner chunk's. `usize::MAX` when they overflow (such chunks are refused before decoding).
fn decoded_bytes(a: &Array) -> usize {
    let p = &a.pipeline;
    match &p.shard {
        Some(shard) if p.codecs.is_empty() => shard.inner.stage_len(&shard.chunks, a.data_type),
        _ => p.stage_len(&a.chunks, a.data_type),
    }
    .unwrap_or(usize::MAX)
}

/// How many chunks decoding to `bytes` bytes each are decoded at once: as many as the thread pool
/// runs while their buffers take at most half the memory the process can use ([`usable_memory`]),
/// and one at the least, as GDAL decodes them. Chunks of 1 GiB, which GDAL's rule allows, are
/// then decoded one after another in a process that can use 2 GiB.
///
/// [`usable_memory`]: crate::dataset::fallible::usable_memory
fn decoding_at_once(bytes: usize) -> usize {
    at_once(bytes, crate::par::threads(), crate::dataset::fallible::usable_memory())
}

/// [`decoding_at_once`] on `threads` threads in a process that can use `usable` bytes (`None`:
/// unknown, the whole pool). Chunks of 16 MiB or less are decoded on the whole pool.
fn at_once(bytes: usize, threads: usize, usable: Option<u64>) -> usize {
    let threads = threads.max(1);
    if bytes <= 1 << 24 {
        return threads;
    }
    usable.map_or(threads, |m| usize::try_from(m / 2 / bytes as u64).unwrap_or(usize::MAX).clamp(1, threads))
}

/// The most requests a read of a remote store keeps in flight (native builds); reads running at
/// once each have their own. They wait on the server, not on the cores: on terrio's pool, a
/// machine of 12 cores fetched the 18 inner chunks of a 512 x 512 window of 128 bands of the
/// OlmoEarth embeddings store on source.coop (66 MB, a server answering in about 0.8 s) 12 at a
/// time, in 6.6 to 7.2 s; 32 at a time, in 5.3 to 5.7 s.
const REMOTE_AT_ONCE: usize = 32;

/// The memory a read of a remote store may hold in requests in flight when the memory the
/// process can use is unknown: as much as half of 2 GiB, so that unsharded chunks of 16 MiB are
/// still fetched [`REMOTE_AT_ONCE`] at a time, and those of 256 MiB two at a time.
const UNKNOWN_MEMORY_BUDGET: u64 = 1 << 30;

/// Whether a read of an array waits on a server: its chunks are then fetched on threads of their
/// own ([`crate::par::map_waiting`]) rather than on the pool. Stores read over the network,
/// natively; not objects the caller fetches (terrio-js), which are in memory and whose missing
/// ones a read lists all at once.
fn waits(a: &Array) -> bool {
    cfg!(not(target_family = "wasm")) && a.node.is_served()
}

/// The bytes one request in flight of a remote read holds, and those the read keeps aside for
/// shard indexes. An unsharded chunk's request holds its fetched bytes (about as many as it
/// decodes to) and its decoded chunk; an inner run of a shard, its fetched bytes (up to
/// [`MAX_RUN`], or one inner chunk past it), a copy of an inner chunk and its decoded bytes, and
/// the shard's index, raw and parsed. The parsed indexes an array caches take up to
/// [`SHARD_INDEX_CACHE_BYTES`] besides.
fn request_cost(a: &Array) -> (u64, u64) {
    let decoded = decoded_bytes(a) as u64;
    let p = &a.pipeline;
    match &p.shard {
        Some(shard) if p.codecs.is_empty() => {
            let index = shard.index_len(&a.chunks).map_or(u64::MAX, |(count, len)| {
                (count as u64).saturating_mul(std::mem::size_of::<Option<(u64, u64)>>() as u64).saturating_add(len as u64)
            });
            let run = decoded.max(MAX_RUN as u64);
            (decoded.saturating_mul(2).saturating_add(run).saturating_add(index), SHARD_INDEX_CACHE_BYTES as u64)
        }
        _ => (decoded.saturating_mul(2), 0),
    }
}

/// The most requests a whole read of an array keeps in flight: [`REMOTE_AT_ONCE`], fewer when
/// their buffers would take more than half the memory the process can use (see
/// [`requests_within`]). Shared by all the chunks and band groups of a read ([`split`]).
fn request_budget(a: &Array) -> usize {
    let (cost, reserved) = request_cost(a);
    requests_within(cost, reserved, crate::dataset::fallible::usable_memory())
}

/// How many requests holding `cost` bytes each fit in half of `usable` bytes (`None`: unknown,
/// [`UNKNOWN_MEMORY_BUDGET`]) less `reserved`: between 1, as GDAL reads chunks one after another,
/// and [`REMOTE_AT_ONCE`].
fn requests_within(cost: u64, reserved: u64, usable: Option<u64>) -> usize {
    let budget = usable.map_or(UNKNOWN_MEMORY_BUDGET, |m| m / 2).saturating_sub(reserved);
    usize::try_from(budget / cost.max(1)).unwrap_or(usize::MAX).clamp(1, REMOTE_AT_ONCE)
}

/// Shares `requests` in flight among `parts` (chunks, or band groups) read together: how many
/// parts at once, and how many requests each of them may keep in flight. Their product is at
/// most `requests` (at least 1).
fn split(requests: usize, parts: usize) -> (usize, usize) {
    let requests = requests.max(1);
    let at_once = requests.min(parts).max(1);
    (at_once, requests / at_once)
}

/// How a read of `total` chunks of an array goes, given the most `requests` in flight it may have
/// (remote stores, [`request_budget`] for a whole read): how many chunks at once, how many inner
/// chunks of a shard (runs of them) each fetches at once, and whether on threads that wait on the
/// server ([`waits`]) rather than the pool. A local store's chunks are decoded as many at once as
/// the pool runs and the memory holds ([`decoding_at_once`]).
fn read_plan(a: &Array, total: usize, requests: usize) -> (usize, usize, bool) {
    if waits(a) {
        let (chunks, inner) = split(requests, total);
        return (chunks, inner, true);
    }
    let at_once = decoding_at_once(decoded_bytes(a));
    (at_once, if at_once < crate::par::threads() { 1 } else { at_once }, false)
}

/// [`at_most`], or on threads waiting on a server ([`read_plan`]), `at_once` at a time; no chunk
/// is requested once one has failed. The first observed error is returned; when independent
/// chunks fail concurrently, completion timing determines which error reaches the caller.
fn each(waiting: bool, n: usize, at_once: usize, f: impl Fn(usize) -> Result<()> + Sync + Send) -> Result<()> {
    if waiting {
        return crate::par::map_waiting(n, at_once, f).map(drop);
    }
    at_most(n, at_once, f)
}

/// Calls `f` on each of `0..n`, in parallel, at most `at_once` at a time; the first error. As many
/// as the thread pool runs: all of them on the pool, as it schedules them.
fn at_most(n: usize, at_once: usize, f: impl Fn(usize) -> Result<()> + Sync + Send) -> Result<()> {
    if at_once >= crate::par::threads() {
        // Helped by the pool while another thread works on it: while the writer of a conversion did,
        // its reader would decode the chunks of a whole block alone.
        return crate::par::map_range_helped(n, f).into_iter().collect();
    }
    let step = at_once.max(1);
    let mut first = 0;
    while first < n {
        let k = step.min(n - first);
        crate::par::map_range_coarse(k, |i| f(first + i)).into_iter().collect::<Result<()>>()?;
        first += k;
    }
    Ok(())
}

/// Refuses an array whose chunks GDAL's rule refuses, before any is read (see
/// [`Pipeline::check_chunk_size`]): the inner chunks of a shard read by parts, or the chunk (a
/// shard included) that is decoded whole. Whether chunks past the rule are allowed.
fn check_chunks(a: &Array, allow_big: bool) -> Result<()> {
    let nd = a.shape.len();
    if a.chunks.len() != nd || a.chunks.contains(&0) {
        return Err(bad("chunk shape and array shape differ in rank"));
    }
    let p = &a.pipeline;
    match &p.shard {
        Some(shard) if p.codecs.is_empty() => {
            shard.index_len(&a.chunks)?;
            shard.inner.check_chunk_size(&shard.chunks, a.data_type, allow_big)?;
        }
        _ => p.check_chunk_size(&a.chunks, a.data_type, allow_big)?,
    }
    Ok(())
}

/// A decoded chunk handed on: its elements and their strides (see [`Decoded`]), its origin and
/// shape.
type Put<'a> = dyn Fn(&[u8], &[usize], &[usize], &[usize]) + Sync + 'a;

/// [`Place`] for the chunk of shape `cshape` at origin `origin` (given after the elements'
/// range), where a read puts its chunks' elements without a buffer of the chunk to copy from.
type PlaceChunk<'a> = dyn Fn(&[usize], &[usize], usize, usize, &mut dyn FnMut(usize, &mut [u8])) + Sync + 'a;

/// The position of the chunk at grid position `idx` in the array's grid, in C order: its key in
/// [`crate::block_cache`]. `None` past the address space.
fn chunk_slot(a: &Array, idx: &[usize]) -> Option<usize> {
    idx.iter().zip(a.shape.iter().zip(&a.chunks)).try_fold(0usize, |n, (&i, (&len, &c))| n.checked_mul(len.div_ceil(c))?.checked_add(i))
}

/// Whether the region of shape `shape` at `start` covers only part of the chunk (or inner chunk)
/// of shape `cshape` at `origin`, within the array.
fn partly_covered(a: &Array, (start, shape): (&[usize], &[usize]), origin: &[usize], cshape: &[usize]) -> bool {
    (0..origin.len())
        .any(|d| origin[d] < start[d] || origin[d].saturating_add(cshape[d]).min(a.shape[d]) > start[d].saturating_add(shape[d]))
}

/// The most bytes of decoded chunks an open array keeps in [`crate::block_cache`] under the default
/// 64 MiB cache, or any smaller one: its least recently used are dropped first. Enough for the
/// chunks a row of windows of 512 x 512 off the chunk grid keeps over an array 4096 elements wide
/// in chunks of 256 x 256 Float32 (at most three rows of 16, about 12 MiB).
const KEPT_PER_ARRAY: u64 = 16 << 20;

/// The most bytes of decoded chunks an open array keeps: [`KEPT_PER_ARRAY`], or a quarter of the
/// cache ([`crate::block_cache::max_bytes`]) when larger, so that a cache raised with
/// `TERRIO_CACHEMAX` or `GDAL_CACHEMAX` keeps the chunks of larger reads: with a 512 MiB cache, an
/// array keeps up to 128 MiB, enough for all 96 MiB of decoded chunks of a 12-band 2048 x 2048
/// UInt16 cube that 16 windows of 512 x 512 cover in part. Each open array has its own share; the
/// cache's size still bounds them all.
fn kept_per_array() -> u64 {
    (crate::block_cache::max_bytes() / 4).max(KEPT_PER_ARRAY)
}

/// The region of shape `shape` at `start` of an array, when a read of it keeps the chunks it
/// covers in part ([`decode_chunk`]): when the region's elements take at most a quarter of what the
/// array may keep ([`kept_per_array`], or the cache's size, [`crate::block_cache::max_bytes`], when
/// smaller). A larger read keeps none, so that it adds nothing to the cache.
fn kept_region<'a>(a: &Array, start: &'a [usize], shape: &'a [usize]) -> Option<(&'a [usize], &'a [usize])> {
    let bytes = shape.iter().try_fold(a.data_type.size_bytes() as u64, |n, &d| n.checked_mul(d as u64))?;
    (bytes <= crate::block_cache::max_bytes().min(kept_per_array()) / 4).then_some((start, shape))
}

/// A region of an array, as its start and its shape.
type Region<'a> = (&'a [usize], &'a [usize]);

/// The smallest uncompressed chunk of which a part is read. One under it is read whole, and kept for
/// the next read when the region is small ([`kept_region`]): its bytes cost little beside opening its
/// file again for each read.
const PART_READ_MIN: usize = 1 << 20;

/// The fewest bytes a read of a part counts as ([`Array::reads_whole_chunk`]), so that many small reads of
/// one chunk, such as pixels, keep it too: the 65th of a chunk of 4 MiB does.
const PART_READ_COST: usize = 64 << 10;

/// The part of a chunk file that a read needs: `bytes` bytes from byte `from`, of the `chunk` bytes of
/// the chunk, the elements of the box of shape `shape` at `origin` of the array.
struct PartRead {
    chunk: usize,
    from: u64,
    bytes: usize,
    origin: Vec<usize>,
    shape: Vec<usize>,
}

/// The part to read of the chunk at `origin` for the region of shape `.1` at `.0`: from the first row
/// the region needs to the last, when the chunk is a local file of at least [`PART_READ_MIN`] bytes
/// that holds its elements as they are placed (uncompressed, in C order, of the array's type), and
/// the part is at most half of it. 256 x 256 tiles of a Float32 array in chunks of 1024 x 1024 read
/// 16 times the bytes they need otherwise, 4 times with it.
fn part_read(a: &Array, origin: &[usize], (start, shape): Region) -> Option<PartRead> {
    let (p, size) = (&a.pipeline, a.data_type.size_bytes());
    let as_placed = p.codecs.is_empty() && p.shard.is_none() && p.order.is_none() && !p.converts(a.data_type);
    if a.node.is_remote() || !as_placed || !(p.little_endian || size == 1) {
        return None;
    }
    let whole = element_count(&a.chunks).ok()?.checked_mul(size).filter(|&n| n >= PART_READ_MIN)?;
    let mut part = PartRead { chunk: whole, from: 0, bytes: 0, origin: origin.to_vec(), shape: a.chunks.clone() };
    let mut inner = whole;
    for d in 0..a.chunks.len() {
        inner /= a.chunks[d];
        let lo = start[d].saturating_sub(origin[d]);
        let hi = start[d].saturating_add(shape[d]).saturating_sub(origin[d]).min(a.chunks[d]);
        let n = hi.checked_sub(lo).filter(|&n| n > 0)?;
        part.from += (lo * inner) as u64;
        part.origin[d] += lo;
        part.shape[d] = n;
        // The elements of several indices are contiguous with the next dimensions whole only.
        if n > 1 {
            break;
        }
    }
    part.bytes = part.shape.iter().product::<usize>() * size;
    (part.bytes <= whole / 2).then_some(part)
}

/// Decodes the chunk at grid position `idx` of an array and hands it to `put`; for a shard read by
/// parts, its index, then the inner chunks `wanted` keeps (given an inner chunk's origin and
/// shape), nearby ones fetched in one request, decoded `inner_at_once` at a time (on threads
/// waiting on the server when `waiting`, see [`read_plan`]). Missing chunks are not handed.
///
/// A (inner) chunk the array keeps decoded in [`crate::block_cache`] is handed from there, neither
/// fetched nor decoded. The array keeps those that `region`, the region read, covers only in part,
/// along its edges or a band dimension (none when `region` is `None`, see [`kept_region`]): a later
/// read sharing one, such as an adjacent tile of a grid, reads it from memory, as GDAL 3.13.3's
/// block cache serves its Zarr blocks. GDAL keeps every block it decodes; a read here keeps none of
/// the chunks it covers whole, and a read larger than a quarter of what the array may keep none at
/// all, so the reads that take the most memory add nothing to the cache. An array keeps at most
/// [`kept_per_array`] bytes, its least recently used chunks dropped first.
///
/// `within` is the region read, whatever its size, or `None` when its elements are not a box: of a
/// large uncompressed chunk, only the rows it needs are read ([`part_read`]), and nothing is kept,
/// until reads in a row of that chunk have read as much as it holds.
#[allow(clippy::too_many_arguments)]
fn decode_chunk(
    a: &Array,
    idx: &[usize],
    allow_big: bool,
    (inner_at_once, waiting): (usize, bool),
    (region, within): (Option<Region>, Option<Region>),
    cancel: Option<&crate::cancel::Cancellation>,
    wanted: &(dyn Fn(&[usize], &[usize]) -> bool + Sync),
    (put, place): (&Put, Option<&PlaceChunk>),
) -> Result<()> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let p = &a.pipeline;
    let fill = a.fill_bytes();
    let origin: Vec<usize> = idx.iter().zip(&a.chunks).map(|(i, c)| i * c).collect();
    let key = a.chunk_key(idx);
    let err = |e: Error| {
        if e.is_resource_refusal() || matches!(e, Error::Cancelled) { e } else { bad(format!("chunk {}/{key}: {e}", a.node.display())) }
    };
    // Keyed by the chunk's place in the grid and an inner chunk's in its shard's index (0 unsharded).
    let slot = chunk_slot(a, idx);
    let cache_key = |inner: usize| Some((slot?, u32::try_from(inner).ok()?));
    // The chunk's file as it is now ([`Node::stamp`]), taken once and before the file is read, and
    // only when a chunk may be placed from the cache or kept (an unsharded chunk of a read that
    // does neither, such as a whole array's, asks the file system nothing; a shard is asked once,
    // for its index): a kept chunk is placed only if its file is still
    // as it was, which another reader of the array's chunks ([`CacheHandle::of`]) may have kept long
    // ago. `None`: the chunk is neither kept nor placed.
    let stamped = std::sync::OnceLock::new();
    let stamp_now = || *stamped.get_or_init(|| a.node.stamp(&key));
    // Places the chunk from the cache into the output through `put`, if it is there: whether it was.
    let place_cached = |pipeline: &Pipeline, inner: usize, origin: &[usize], cshape: &[usize]| {
        let Some(chunk) = cache_key(inner).and_then(|(s, i)| crate::block_cache::get(a.cache.0, s, i)) else { return false };
        let tiff::decoder::DecodingResult::U8(bytes) = &chunk.samples else { return false };
        if !a.node.gives_kept_chunks() {
            return false;
        }
        // Its own, as it kept it; another array's only from a file as it was and settled.
        if chunk.owner != a.id && stamp_now().is_none_or(|s| chunk.stamp != s) {
            return false;
        }
        put(bytes, &stored_strides(pipeline, cshape), origin, cshape);
        true
    };
    let keeps = |origin: &[usize], cshape: &[usize]| region.is_some_and(|r| partly_covered(a, r, origin, cshape));
    let keep = |inner: usize, origin: &[usize], cshape: &[usize], buf: Decoded| {
        // Kept with the stamp taken before the read; none taken, or `None` (a file changed less than
        // the store's settle time ago), leaves 0, which no other array places.
        if let Some((s, i)) = cache_key(inner)
            && keeps(origin, cshape)
        {
            let stamp = stamped.get().copied().flatten().unwrap_or(0);
            // The chunk's bytes are counted by the cache: Zarr reads never use an image size.
            crate::block_cache::insert_stamped(
                a.cache.0,
                s,
                i,
                tiff::decoder::DecodingResult::U8(buf.bytes),
                (a.id, stamp),
                kept_per_array(),
                // The chunks it evicts offer their allocations to this thread's spares (up to
                // `SPARE_BUFFERS`), for its next chunks, whose pages are then mapped already: a
                // chunk kept is not recycled, so each chunk read whole would otherwise fault a new
                // buffer's pages in.
                recycle,
            );
        } else {
            // Placed and not kept: its allocation serves this thread's next chunk.
            recycle(buf.bytes);
        }
    };
    let Some(shard) = p.shard.as_ref().filter(|_| p.codecs.is_empty()) else {
        if place_cached(p, 0, &origin, &a.chunks) {
            return Ok(());
        }
        // Reads that come back to the same chunk, one after another, read it whole once they have
        // read as much as it holds, where it can be kept for the next ones: all the tiles of a chunk,
        // read in turn, would read it many times over. A row of tiles across the chunk, each read as
        // the rows it is in, reads exactly that much: it goes on to the next chunk by parts.
        let keep_whole = |part: &PartRead| {
            let most = kept_per_array().min(crate::block_cache::max_bytes());
            keeps(&origin, &a.chunks)
                && (part.chunk as u64) < most
                && slot.is_some_and(|slot| a.reads_whole_chunk(slot, part.bytes, part.chunk))
        };
        // Of a file that holds the whole chunk: one cut short is read whole below, which says so.
        if let Some(part) = within.and_then(|region| part_read(a, &origin, region))
            && !keep_whole(&part)
            && a.node.file_len(&key).is_some_and(|n| n >= part.chunk as u64)
            && let Some(bytes) = a.node.get(&key, Range::At(part.from, part.bytes as u64)).map_err(err)?
            && bytes.len() == part.bytes
        {
            put(&bytes, &strides(None, &part.shape), &part.origin, &part.shape);
            recycle(bytes);
            return Ok(());
        }
        if keeps(&origin, &a.chunks) {
            stamp_now();
        }
        let raw = if a.kept_remotely { a.node.get_document(&key) } else { a.node.get(&key, Range::Whole) };
        let Some(raw) = raw.map_err(err)? else { return Ok(()) };
        let forget = |e: Error| {
            // Not kept for the next open: the server may answer well once it recovers.
            if a.kept_remotely {
                a.node.forget_document(&key);
            }
            err(e)
        };
        // A byte-shuffled Blosc chunk read whole is unshuffled into the output's rows, not into a
        // buffer of the chunk that is copied there.
        let size = a.data_type.size_bytes();
        if let Some(place) = place
            && let [Codec::Blosc] = p.codecs[..]
            && !a.chunks.is_empty()
            && p.order.is_none()
            && p.little_endian
            && !p.converts(a.data_type)
            && !keeps(&origin, &a.chunks)
            && element_count(&a.chunks).is_ok_and(|n| blosc_places(&raw, n, size))
        {
            p.check_chunk_size(&a.chunks, a.data_type, allow_big).map_err(forget)?;
            blosc_place(&raw, size, &mut |first, count, write| place(&origin, &a.chunks, first, count, write)).map_err(forget)?;
            recycle(raw);
            return Ok(());
        }
        let buf = chunk_buffer(p, raw, &a.chunks, a.data_type, &fill, allow_big).map_err(forget)?;
        put(&buf.bytes, &buf.strides, &origin, &a.chunks);
        keep(0, &origin, &a.chunks, buf);
        return Ok(());
    };
    let (count, index_len) = shard.index_len(&a.chunks).map_err(err)?;
    let range = if shard.index_at_start { Range::At(0, index_len as u64) } else { Range::Suffix(index_len as u64) };
    // The shard as it is now, before its index is read: that index, and the inner chunks kept
    // from it, are of the shard that has this stamp.
    let stamp = stamp_now();
    let inner_grid: Vec<usize> = a.chunks.iter().zip(&shard.chunks).map(|(c, i)| c.div_ceil(*i)).collect();
    let inner_origin =
        |j: usize| -> Vec<usize> { unravel(j, &inner_grid).iter().zip(&shard.chunks).zip(&origin).map(|((i, c), o)| o + i * c).collect() };
    // A shard from a server, read in all its inner chunks, whose index this array has not read:
    // the first bytes of the shard (all of it when it is smaller) are fetched at the same time as
    // its index, rather than after it, so that a small shard takes one round. Its first runs are
    // served from them. A window leaving inner chunks out fetches the index, then only its runs.
    let head = std::sync::Mutex::new(None);
    let whole = waiting
        && inner_at_once >= 2
        && a.cached_shard_index(&key, stamp).is_none()
        && (0..count).all(|j| {
            let o = inner_origin(j);
            o.iter().zip(&a.shape).any(|(o, n)| o >= n) || wanted(&o, &shard.chunks)
        });
    let index = if whole {
        let first = crate::par::map_waiting(2, 2, |i| {
            if i == 0 {
                return a.shard_index(&key, count, range, stamp);
            }
            // Not needed: a failed request leaves the read as it is without it.
            if let Ok(Some(start)) = a.node.get(&key, Range::At(0, MAX_RUN as u64))
                && let Ok(mut h) = head.lock()
            {
                *h = Some(start);
            }
            Ok(None)
        })
        .map_err(err)?;
        first.into_iter().next().flatten()
    } else {
        a.shard_index(&key, count, range, stamp).map_err(err)?
    };
    let Some(index) = index else { return Ok(()) };
    let head = head.into_inner().map_err(|_| bad("a shard fetch panicked"))?;
    // The inner chunks wanted and not cached, by offset in the shard: (offset, end, origin, index).
    let mut chosen: Vec<(u64, u64, Vec<usize>, usize)> = Vec::new();
    for (j, entry) in index.iter().enumerate() {
        let Some((o, l)) = *entry else { continue };
        let iorigin = inner_origin(j);
        if wanted(&iorigin, &shard.chunks) && !place_cached(&shard.inner, j, &iorigin, &shard.chunks) {
            if !allow_big && l > MAX_CHUNK_BYTES as u64 {
                return Err(limited(format!("Zarr shard inner chunk of {l} bytes exceeds {MAX_CHUNK_BYTES} byte limit")));
            }
            crate::dataset::fallible::check_usable(usize::try_from(l).ok(), || format!("cannot fetch Zarr shard inner chunk of {l} bytes"))
                .map_err(limited)?;
            let end = o.checked_add(l).ok_or_else(|| err(bad("shard index out of range")))?;
            chosen.push((o, end, iorigin, j));
        }
    }
    chosen.sort_by_key(|w| w.0);
    // Runs of nearby inner chunks, each fetched in one request: `(start_idx, end_idx, max_byte_end)`.
    let mut runs: Vec<(usize, usize, u64)> = Vec::new();
    let max_run = if a.node.is_remote() { MAX_RUN } else { MAX_LOCAL_RUN };
    for (k, w) in chosen.iter().enumerate() {
        match runs.last_mut() {
            Some((s, e, run_end))
                if w.0 <= run_end.saturating_add(MERGE_GAP as u64) && (*run_end).max(w.1) - chosen[*s].0 <= max_run as u64 =>
            {
                *e = k + 1;
                *run_end = (*run_end).max(w.1);
            }
            _ => runs.push((k, k + 1, w.1)),
        }
    }
    for &(s, _, to) in &runs {
        let span = to - chosen[s].0;
        crate::dataset::fallible::check_usable(usize::try_from(span).ok(), || format!("cannot fetch Zarr shard range of {span} bytes"))
            .map_err(limited)?;
    }
    // When runs are read on the whole pool, a run's inner chunks are decoded on it too: a window
    // inside one shard is one chunk of the grid, and its runs (a row of inner chunks each) would
    // otherwise decode one inner chunk after another, fewer at once than the pool runs.
    let on_pool = !waiting && inner_at_once >= crate::par::threads();
    let fetch = |r: usize| -> Result<()> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let (s, e, to) = runs[r];
        let from = chosen[s].0;
        // The part of the run inside the head fetched with the index is not fetched again.
        let held = head.as_deref().and_then(|h| h.get(usize::try_from(from).ok()?..usize::try_from(to).ok()?.min(h.len())));
        let fetched;
        let bytes: &[u8] = match held {
            Some(h) if h.len() as u64 == to - from => h,
            _ => {
                let have = held.map_or(0, <[u8]>::len);
                // A server that ignores ranges cannot finish a run: it is asked for whole.
                let rest =
                    (have > 0).then(|| a.node.get(&key, Range::At(from + have as u64, to - from - have as u64))).and_then(Result::ok);
                fetched = match (rest, held) {
                    (Some(Some(b)), Some(h)) => [h, &b].concat(),
                    (Some(None), _) => return Ok(()),
                    _ => {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        let Some(b) = a.node.get(&key, Range::At(from, to - from))? else { return Ok(()) };
                        b
                    }
                };
                &fetched
            }
        };
        let one = |(o, end, iorigin, j): &(u64, u64, Vec<usize>, usize)| -> Result<()> {
            if let Some(c) = cancel {
                c.check()?;
            }
            let part = copied(
                bytes
                    .get(
                        usize::try_from(o - from).map_err(|_| bad("shard range exceeds address space"))?
                            ..usize::try_from(end - from).map_err(|_| bad("shard range exceeds address space"))?,
                    )
                    .ok_or_else(|| bad("shard index out of range"))?,
                "a Zarr chunk",
            )?;
            let buf = chunk_buffer(&shard.inner, part, &shard.chunks, a.data_type, &fill, allow_big)?;
            put(&buf.bytes, &buf.strides, iorigin, &shard.chunks);
            keep(*j, iorigin, &shard.chunks, buf);
            Ok(())
        };
        let run = &chosen[s..e];
        if on_pool && run.len() > 1 {
            return crate::par::map_range(run.len(), |k| one(&run[k])).into_iter().collect();
        }
        run.iter().try_for_each(one)
    };
    if waiting {
        crate::par::map_waiting(runs.len(), inner_at_once, fetch).map(drop).map_err(err)
    } else if inner_at_once >= crate::par::threads() {
        crate::par::map_range(runs.len(), fetch).into_iter().collect::<Result<()>>().map_err(err)
    } else {
        at_most(runs.len(), inner_at_once, fetch).map_err(err)
    }
}

/// Reads the region of shape `shape` at `start` of an array: little-endian elements in C order,
/// missing chunks set to the fill value. Only the chunks (or, in shards, the inner chunks)
/// intersecting the region are read, in parallel, as many at once as the memory allows
/// ([`decoding_at_once`]); from a remote store, with at most [`request_budget`] requests in flight.
fn read_region(a: &Array, start: &[usize], shape: &[usize]) -> Result<Vec<u8>> {
    read_region_with(a, start, shape, request_budget(a), big_chunks_allowed(), None)
}

/// [`read_region`], from a remote store with at most `requests` in flight ([`read_plan`]), and
/// chunks past GDAL's size rule allowed or not as `allow_big` says.
fn read_region_with(
    a: &Array,
    start: &[usize],
    shape: &[usize],
    requests: usize,
    allow_big: bool,
    cancel: Option<&crate::cancel::Cancellation>,
) -> Result<Vec<u8>> {
    let n = region_len(a, shape, allow_big, cancel)?;
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut out = repeated(&a.fill_bytes(), n, "a Zarr region")?;
    fill_region(a, start, shape, requests, allow_big, cancel, &mut out)?;
    Ok(out)
}

/// The elements of a region of shape `shape` of an array, once its chunks are known readable: a
/// region the process cannot hold is refused before a chunk is listed or a byte allocated (its
/// size comes from the metadata).
fn region_len(a: &Array, shape: &[usize], allow_big: bool, cancel: Option<&crate::cancel::Cancellation>) -> Result<usize> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let nd = a.shape.len();
    if a.chunks.len() != nd || a.chunks.contains(&0) {
        return Err(bad("chunk shape and array shape differ in rank"));
    }
    let size = a.data_type.size_bytes();
    let bytes = shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d)).and_then(|n| n.checked_mul(size));
    let n = crate::dataset::fallible::check_usable(bytes, || format!("a region of shape {shape:?} is too large")).map_err(limited)? / size;
    check_chunks(a, allow_big)?;
    Ok(n)
}

/// Decodes the chunks of the region of shape `shape` at `start` into `out`, its
/// [`region_len`] little-endian elements in C order, set beforehand to the fill value where a
/// chunk is missing: as [`read_region_with`].
fn fill_region(
    a: &Array,
    start: &[usize],
    shape: &[usize],
    requests: usize,
    allow_big: bool,
    cancel: Option<&crate::cancel::Cancellation>,
    out: &mut [u8],
) -> Result<()> {
    let nd = a.shape.len();
    let size = a.data_type.size_bytes();
    let first: Vec<usize> = (0..nd).map(|d| start[d] / a.chunks[d]).collect();
    let counts: Vec<usize> = (0..nd).map(|d| (start[d] + (shape[d] - 1)) / a.chunks[d] - first[d] + 1).collect();
    // Fewer chunks than elements: the product of the counts does not overflow.
    let total: usize = counts.iter().product();
    let (at_once, inner_at_once, waiting) = read_plan(a, total, requests);
    // The chunks copied one by one, inner ones for a shard read by parts, and the most at once.
    let (copied, copying) = match &a.pipeline.shard {
        Some(shard) if a.pipeline.codecs.is_empty() => (&shard.chunks, at_once.min(total).saturating_mul(inner_at_once)),
        _ => (&a.chunks, at_once.min(total)),
    };
    let slabs = Slabs::new(out, start, shape, copied, copying);
    let put = |bytes: &[u8], strides: &[usize], origin: &[usize], cshape: &[usize]| {
        slabs
            .copy_into(origin, cshape, None, &mut |o, start, shape| scatter_strided(bytes, strides, origin, cshape, o, start, shape, size));
    };
    let place = |origin: &[usize], cshape: &[usize], first: usize, count: usize, write: &mut dyn FnMut(usize, &mut [u8])| {
        slabs.copy_into(origin, cshape, Some((first, count)), &mut |o, start, shape| {
            place_elements(origin, cshape, (first, count), o, start, shape, size, write);
        });
    };
    let wanted = |iorigin: &[usize], ishape: &[usize]| {
        (0..nd).all(|d| iorigin[d].saturating_sub(start[d]) < shape[d] && start[d].saturating_sub(iorigin[d]) < ishape[d])
    };
    let region = kept_region(a, start, shape);
    each(waiting, total, at_once, |i| {
        if let Some(c) = cancel {
            c.check()?;
        }
        let idx: Vec<usize> = unravel(i, &counts).iter().zip(&first).map(|(k, f)| k + f).collect();
        decode_chunk(a, &idx, allow_big, (inner_at_once, waiting), (region, Some((start, shape))), cancel, &wanted, (&put, Some(&place)))
    })?;
    if let Some(c) = cancel {
        c.check()?;
    }
    slabs.finish()
}

/// What copies a chunk into a slab: called with the slab's bytes, and the start and the shape of the
/// region they hold.
type CopySlab<'a> = dyn FnMut(&mut [u8], &[usize], &[usize]) + 'a;

/// A region's output cut along one dimension into slabs, each behind a lock of its own: chunks
/// decoded at once are copied into it at once, where one lock on the whole output made the threads
/// copy (and, for Blosc, unshuffle) one after another. A thread holds one slab at a time, and
/// waits for nothing while it does.
struct Slabs<'a> {
    parts: Vec<std::sync::Mutex<&'a mut [u8]>>,
    start: &'a [usize],
    shape: &'a [usize],
    /// The dimension cut: the first along which the region holds more than one element, so that a
    /// slab is contiguous.
    dim: usize,
    /// How many indices along `dim` a slab holds (the last one may hold fewer).
    step: usize,
}

impl<'a> Slabs<'a> {
    /// About how many slabs a chunk reaches: the threads copying chunks side by side follow one
    /// another from slab to slab. Whole reads of 16384 x 16384 arrays in chunks of 512 and 1024 took
    /// half the time on 4 threads (uncompressed, 0.62 to 0.31 s; Blosc LZ4, 0.55 to 0.27 s).
    const PER_CHUNK: usize = 16;
    /// The fewest bytes a slab holds (but for the last): a long array of small chunks, such as a
    /// coordinate's, takes no lock per element.
    const MIN_BYTES: usize = 16 << 10;

    /// Cuts `out`, the region of shape `shape` at `start`, for chunks of shape `chunks` copied into it
    /// by at most `copying` threads at once: not at all for one.
    fn new(out: &'a mut [u8], start: &'a [usize], shape: &'a [usize], chunks: &[usize], copying: usize) -> Self {
        if copying <= 1 {
            return Self::cut(out, start, shape, |_, _| usize::MAX);
        }
        Self::cut(out, start, shape, |dim, index_bytes| {
            let side = chunks.get(dim).copied().unwrap_or(1);
            side.div_ceil(Self::PER_CHUNK).max(Self::MIN_BYTES.div_ceil(index_bytes))
        })
    }

    /// Cuts `out` into slabs of as many indices as `step` gives for the dimension cut and the bytes
    /// of one index along it.
    fn cut(out: &'a mut [u8], start: &'a [usize], shape: &'a [usize], step: impl Fn(usize, usize) -> usize) -> Self {
        let dim = shape.iter().position(|&n| n > 1).unwrap_or(0);
        let whole = shape.get(dim).copied().unwrap_or(1).max(1);
        let index_bytes = (out.len() / whole).max(1);
        let step = step(dim, index_bytes).clamp(1, whole);
        Self { parts: out.chunks_mut(index_bytes * step).map(std::sync::Mutex::new).collect(), start, shape, dim, step }
    }

    /// Calls `copy` on each slab that the chunk of shape `cshape` at `origin` reaches, or its
    /// elements `(first, count)` only, one slab at a time.
    fn copy_into(&self, origin: &[usize], cshape: &[usize], elements: Option<(usize, usize)>, copy: &mut CopySlab) {
        let (mut start, mut shape) = (self.start.to_vec(), self.shape.to_vec());
        let dim = self.dim;
        let Some(&at) = self.start.get(dim) else {
            // A scalar: one element, one slab.
            if let Ok(mut o) = self.parts[0].lock() {
                copy(&mut o, &start, &shape);
            }
            return;
        };
        let (from, to) = elements.map_or((0, cshape[dim]), |e| Self::indices(cshape, dim, e));
        let lo = origin[dim].saturating_add(from).max(at) - at;
        let hi = origin[dim].saturating_add(to).min(at.saturating_add(self.shape[dim])).saturating_sub(at);
        if lo >= hi {
            return;
        }
        for k in lo / self.step..hi.div_ceil(self.step) {
            start[dim] = at + k * self.step;
            shape[dim] = self.step.min(self.shape[dim] - k * self.step);
            // A slab whose copy panicked is left: [`Slabs::finish`] reports it.
            if let Ok(mut o) = self.parts[k].lock() {
                copy(&mut o, &start, &shape);
            }
        }
    }

    /// The indices along `dim` that the elements `first..first + count` of a chunk of shape `cshape`
    /// (C order) span, as `(from, to)`.
    fn indices(cshape: &[usize], dim: usize, (first, count): (usize, usize)) -> (usize, usize) {
        let inner = cshape[dim + 1..].iter().product::<usize>().max(1);
        let (a, b) = (first / inner, (first + count.max(1) - 1) / inner);
        let side = cshape[dim].max(1);
        // Elements on both sides of an index of an outer dimension: any index.
        if a / side == b / side { (a % side, b % side + 1) } else { (0, side) }
    }

    /// An error if a thread panicked while it copied into a slab.
    fn finish(self) -> Result<()> {
        if self.parts.iter().any(std::sync::Mutex::is_poisoned) { Err(bad("a chunk decoder panicked")) } else { Ok(()) }
    }
}

/// Selected positions grouped by chunk: `(chunk, [(position, index)])`, chunks in increasing order.
type ByChunk = Vec<(usize, Vec<(usize, usize)>)>;

/// The positions of `indices` (in any order, repeated or not) grouped by the chunk of `chunk`
/// elements holding them.
fn by_chunk(indices: &[usize], chunk: usize) -> ByChunk {
    let mut order: Vec<(usize, usize)> = indices.iter().copied().enumerate().collect();
    order.sort_unstable_by_key(|&(_, i)| i);
    let mut out: ByChunk = Vec::new();
    for (pos, i) in order {
        match out.last_mut() {
            Some((c, members)) if *c == i / chunk => members.push((pos, i)),
            _ => out.push((i / chunk, vec![(pos, i)])),
        }
    }
    out
}

/// Reads the elements of a selection of an array: along each dimension `d`, the indices `sel[d]`
/// (in any order, repeated or not), every combination of them; little-endian elements in C order
/// over the selection's shape (`sel[d].len()` along `d`), missing chunks the fill value. Only the
/// chunks (or, in shards read by parts, the inner chunks) holding a selected element are read,
/// each once, and the elements are picked from them: no buffer beside the output is larger than a
/// chunk, as GDAL's nearest-neighbour decimation reads the blocks holding the pixels it samples.
fn read_points(a: &Array, sel: &[Vec<usize>], cancel: Option<&crate::cancel::Cancellation>) -> Result<Vec<u8>> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let nd = a.shape.len();
    if sel.len() != nd || sel.iter().zip(&a.shape).any(|(s, &len)| s.iter().any(|&i| i >= len)) {
        return Err(bad("a selection outside the array"));
    }
    let size = a.data_type.size_bytes();
    let shape: Vec<usize> = sel.iter().map(Vec::len).collect();
    let bytes = shape.iter().try_fold(1usize, |n, &d| n.checked_mul(d)).and_then(|n| n.checked_mul(size));
    let n =
        crate::dataset::fallible::check_usable(bytes, || format!("a selection of shape {shape:?} is too large")).map_err(limited)? / size;
    let allow_big = big_chunks_allowed();
    check_chunks(a, allow_big)?;
    if n == 0 {
        return Ok(Vec::new());
    }
    let out = std::sync::Mutex::new(repeated(&a.fill_bytes(), n, "a Zarr selection")?);
    let ostrides: Vec<usize> = (0..nd).map(|d| shape[d + 1..].iter().product()).collect();
    let groups: Vec<ByChunk> = (0..nd).map(|d| by_chunk(&sel[d], a.chunks[d])).collect();
    // The box the selection spans: the chunks it covers only in part are kept ([`decode_chunk`]).
    let first: Vec<usize> = sel.iter().map(|s| s.iter().copied().min().unwrap_or(0)).collect();
    let span: Vec<usize> = sel.iter().zip(&first).map(|(s, f)| s.iter().copied().max().unwrap_or(0) - f + 1).collect();
    let region = kept_region(a, &first, &span);
    let counts: Vec<usize> = groups.iter().map(Vec::len).collect();
    // At most one chunk per selected element: the product does not overflow.
    let total: usize = counts.iter().product();
    let (at_once, inner_at_once, waiting) = read_plan(a, total, request_budget(a));
    each(waiting, total, at_once, |i| {
        if let Some(c) = cancel {
            c.check()?;
        }
        let k = unravel(i, &counts);
        let members: Vec<&[(usize, usize)]> = (0..nd).map(|d| groups[d][k[d]].1.as_slice()).collect();
        let idx: Vec<usize> = (0..nd).map(|d| groups[d][k[d]].0).collect();
        // The selected elements inside a (sub)chunk of shape `cshape` at `origin`.
        let inside = |origin: &[usize], cshape: &[usize]| -> Vec<Vec<(usize, usize)>> {
            (0..nd).map(|d| members[d].iter().copied().filter(|&(_, x)| x >= origin[d] && x - origin[d] < cshape[d]).collect()).collect()
        };
        let wanted = |origin: &[usize], cshape: &[usize]| inside(origin, cshape).iter().all(|m| !m.is_empty());
        let put = |bytes: &[u8], strides: &[usize], origin: &[usize], cshape: &[usize]| {
            let local = inside(origin, cshape);
            if local.iter().any(Vec::is_empty) {
                return;
            }
            let Ok(mut o) = out.lock() else { return };
            // Every combination of the selected elements, the last dimension fastest.
            let mut at = vec![0usize; nd];
            loop {
                let (mut to, mut from) = (0usize, 0usize);
                for d in 0..nd {
                    let (pos, x) = local[d][at[d]];
                    to += pos * ostrides[d];
                    from += (x - origin[d]) * strides[d];
                }
                o[to * size..(to + 1) * size].copy_from_slice(&bytes[from * size..(from + 1) * size]);
                let mut d = nd;
                loop {
                    if d == 0 {
                        return;
                    }
                    d -= 1;
                    at[d] += 1;
                    if at[d] < local[d].len() {
                        break;
                    }
                    at[d] = 0;
                }
            }
        };
        decode_chunk(a, &idx, allow_big, (inner_at_once, waiting), (region, None), cancel, &wanted, (&put, None))
    })?;
    if let Some(c) = cancel {
        c.check()?;
    }
    out.into_inner().map_err(|_| bad("a chunk decoder panicked"))
}

/// An array's values, all of them, as `f64` (for coordinate arrays).
fn read_all_f64(a: &Array) -> Option<Vec<f64>> {
    read_all_f64_with_chunk_policy(a, big_chunks_allowed())
}

/// [`read_all_f64`], with chunks past GDAL's size rule allowed or not as `allow_big` says.
fn read_all_f64_with_chunk_policy(a: &Array, allow_big: bool) -> Option<Vec<f64>> {
    try_read_all_f64(a, allow_big).ok()
}

fn try_read_all_f64(a: &Array, allow_big: bool) -> Result<Vec<f64>> {
    let bytes = read_region_with(a, &vec![0; a.shape.len()], &a.shape, request_budget(a), allow_big, None)?;
    let size = a.data_type.size_bytes();
    let n = bytes.len() / size;
    // As the region was: refused past the memory the process can use, allocated fallibly.
    crate::dataset::fallible::check_usable(n.checked_mul(8), || "a coordinate array".into()).map_err(limited)?;
    let mut out = Vec::new();
    crate::dataset::fallible::reserve(&mut out, n, "a coordinate array")?;
    let stored = Stored::Type(a.data_type);
    out.extend(bytes.chunks_exact(size).map(|e| stored.read(e, true)));
    Ok(out)
}

/// The most arrays listed as subdatasets, and the deepest group looked into.
const MAX_SUBDATASETS: usize = 10_000;
const MAX_GROUP_DEPTH: usize = 16;

/// The arrays of two or more dimensions of a group and the groups below it, depth first in name
/// order, as GDAL's Zarr driver lists them as subdatasets: `SUBDATASET_<n>_NAME`
/// (`ZARR:"store":/path`) and `SUBDATASET_<n>_DESC` (`[2x3x4x5] /path (Float32)`) items. None
/// when the group holds one array (of any dimensions), which is the raster.
fn subdatasets(group: &Node) -> Vec<(String, String)> {
    fn walk(node: &Node, depth: usize, out: &mut Vec<Array>) {
        // The children's metadata read in parallel (a request or two each for a remote store),
        // then visited in name order.
        let mut names = node.children();
        // No more children looked at than subdatasets can still be listed.
        names.truncate(MAX_SUBDATASETS.saturating_sub(out.len()));
        let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
        let kinds = crate::par::map_range(names.len(), |i| {
            let Ok(_scope) = context.enter() else { return (None, false) };
            let child = node.join(&names[i]);
            match read_array_opt(&child) {
                Ok(Some(a)) => (Some(a), false),
                _ => (None, depth < MAX_GROUP_DEPTH && is_group(&child)),
            }
        });
        for (name, (array, group)) in names.iter().zip(kinds) {
            if out.len() >= MAX_SUBDATASETS {
                return;
            }
            match array {
                Some(a) if a.shape.len() >= 2 => out.push(a),
                Some(_) => {}
                None if group => walk(&node.join(name), depth + 1, out),
                None => {}
            }
        }
    }
    let mut arrays = Vec::new();
    walk(group, 0, &mut arrays);
    if arrays.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, a) in arrays.iter().enumerate() {
        let (store, key) = a.node.store_and_key();
        let shape: Vec<String> = a.shape.iter().map(usize::to_string).collect();
        out.push((format!("SUBDATASET_{}_NAME", i + 1), format!("ZARR:\"{store}\":/{key}")));
        out.push((
            format!("SUBDATASET_{}_DESC", i + 1),
            format!("[{}] /{key} ({})", shape.join("x"), crate::info::gdal_type_name(a.data_type)),
        ));
    }
    out
}

/// Whether an array of the group other than `own` has `dim` among its dimension names (v2 `_ARRAY_DIMENSIONS`,
/// v3 `dimension_names`). Only the names are read: an array whose data type or codecs terrio cannot decode counts.
fn other_array_has_dimension(group: &Node, own: &str, dim: &str) -> bool {
    if !is_group(group) {
        return false;
    }
    group.children().into_iter().filter(|name| name != own).any(|name| {
        let node = group.join(&name);
        let names = match node.json(".zattrs") {
            Ok(Some(attrs)) if attrs["_ARRAY_DIMENSIONS"].is_array() => attrs["_ARRAY_DIMENSIONS"].clone(),
            _ => node
                .json("zarr.json")
                .ok()
                .flatten()
                .filter(|m| m["node_type"] == "array")
                .map_or(Value::Null, |m| m["dimension_names"].clone()),
        };
        names.as_array().is_some_and(|names| names.iter().any(|n| n == dim))
    })
}

/// The arrays of a group: `(name, metadata)`, sorted by name.
fn group_arrays(node: &Node) -> Vec<(String, Array)> {
    node.children().into_iter().filter_map(|name| Some((name.clone(), read_array(&node.join(&name)).ok()?))).collect()
}

const X_NAMES: &[&str] = &["x", "lon", "longitude", "easting"];
const Y_NAMES: &[&str] = &["y", "lat", "latitude", "northing"];

const SPATIAL_UUID: &str = "689b58e2-cf7b-45e0-9fff-9cfc0883d6b4";
const PROJ_UUID: &str = "f17cb550-5864-4468-aeb7-f3180cfb622f";
const MULTISCALES_UUID: &str = "d35379db-88df-4056-af3a-620245f8e347";

/// A group's attributes (v2 `.zattrs`, v3 `zarr.json`). Best effort: none when they cannot be
/// read.
fn group_attrs(node: &Node) -> Value {
    if let Ok(Some(v)) = node.json(".zattrs") {
        return v;
    }
    node.json("zarr.json").ok().flatten().map(|m| m["attributes"].clone()).filter(Value::is_object).unwrap_or(json!({}))
}

fn is_group(node: &Node) -> bool {
    node.json(".zgroup").is_ok_and(|g| g.is_some()) || node.json("zarr.json").ok().flatten().is_some_and(|m| m["node_type"] == "group")
}

/// A `multiscales` layout: the group holding it and its levels.
struct Multiscales {
    group: Node,
    layout: Vec<Value>,
}

fn multiscales(node: &Node) -> Option<Multiscales> {
    let attrs = group_attrs(node);
    let layout = attrs["multiscales"]["layout"].as_array().filter(|l| !l.is_empty())?.clone();
    Some(Multiscales { group: node.clone(), layout })
}

/// The array a layout level's `asset` names: an array, or the array named `name` (by default the
/// first of two or more dimensions) in a group.
fn layout_array(ms: &Multiscales, level: &Value, name: Option<&str>) -> Option<Node> {
    let p = ms.group.join(level["asset"].as_str()?);
    if is_group(&p) {
        return match name {
            Some(n) => Some(p.join(n)).filter(|a| read_array(a).is_ok()),
            None => group_arrays(&p).into_iter().find(|(_, a)| a.shape.len() >= 2).map(|(n, _)| p.join(&n)),
        };
    }
    read_array(&p).is_ok().then_some(p)
}

/// The raster array of a store or array node, its group, and the multiscales layout it is the
/// base of.
fn locate(node: &Node) -> Result<(Array, Option<Node>, Option<Multiscales>)> {
    // The node's own metadata, when it cannot be read, is reported (not looked past).
    if let Some(a) = read_array_opt(node)? {
        let group = node.parent();
        // The multiscales layout of the array's group, or of the group above (GDAL's lookup).
        let ms = group.as_ref().and_then(|g| multiscales(g).or_else(|| g.parent().as_ref().and_then(multiscales)));
        return Ok((a, group, ms));
    }
    if let Some(ms) = multiscales(node)
        && let Some(base) = ms.layout.first().and_then(|l| layout_array(&ms, l, None))
        && let Ok(a) = read_array(&base)
    {
        return Ok((a, base.parent(), Some(ms)));
    }
    let mut arrays = group_arrays(node);
    if arrays.is_empty() && node.is_remote() {
        // A remote group without consolidated metadata cannot be listed: the array GDAL and
        // terrio name after the store (`dem.zarr/dem`).
        let name = node.name();
        let stem = name.strip_suffix(".zarr").unwrap_or(&name).to_string();
        arrays.extend(read_array(&node.join(&stem)).ok().map(|a| (stem, a)));
    }
    // The raster: the first array of two or more dimensions.
    let (_, a) = arrays.into_iter().find(|(_, a)| a.shape.len() >= 2).ok_or_else(|| {
        let hint = if node.is_remote() { REMOTE_NO_ARRAY_HINT } else { "" };
        bad(format!("{}{NO_ARRAY}{hint}", node.display()))
    })?;
    let ms = multiscales(node);
    Ok((a, Some(node.clone()), ms))
}

/// GeoZarr georeferencing: the spatial dimensions `(y, x)`, geotransform and CRS, from the first
/// attribute set (most specific first) that has each.
#[derive(Debug, Default, PartialEq)]
struct GeoZarr {
    dims: Option<(String, String)>,
    gt: Option<[f64; 6]>,
    crs: Option<CrsInfo>,
}

fn geozarr<const ENGINE: bool>(attrs: &[&Value], shape: impl Fn(&str, &str) -> Option<(usize, usize)>) -> GeoZarr {
    let mut g = GeoZarr::default();
    let first = |key: &str| attrs.iter().map(|a| &a[key]).find(|v| !v.is_null());
    if let Some(d) = first("spatial:dimensions").and_then(Value::as_array).filter(|d| d.len() >= 2) {
        let n = d.len();
        if let (Some(y), Some(x)) = (d[n - 2].as_str(), d[n - 1].as_str()) {
            g.dims = Some((y.to_string(), x.to_string()));
        }
    }
    let node = first("spatial:registration").and_then(Value::as_str) == Some("node");
    let affine = first("spatial:transform_type").and_then(Value::as_str).is_none_or(|t| t == "affine");
    let t: Option<Vec<f64>> = first("spatial:transform").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect());
    if let Some(t) = t.filter(|t| t.len() == 6 && affine && t[1] == 0.0 && t[3] == 0.0) {
        let mut gt = [t[2], t[0], 0.0, t[5], 0.0, t[4]];
        if node {
            // From pixel centres to GDAL's corner convention.
            gt[0] -= 0.5 * t[0];
            gt[3] -= 0.5 * t[4];
        }
        g.gt = Some(gt);
    } else if let Some(b) = first("spatial:bbox").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_f64).collect::<Vec<_>>())
        && b.len() == 4
        && let Some((y, x)) = &g.dims
        && let Some((h, w)) = shape(y, x)
    {
        let (w, h) = if node { (w.saturating_sub(1).max(1), h.saturating_sub(1).max(1)) } else { (w, h) };
        let (rx, ry) = ((b[2] - b[0]) / w as f64, (b[3] - b[1]) / h as f64);
        let (x0, y0) = if node { (b[0] - rx / 2.0, b[3] + ry / 2.0) } else { (b[0], b[3]) };
        g.gt = Some([x0, rx, 0.0, y0, 0.0, -ry]);
    }
    g.crs = proj_crs_of::<ENGINE>(attrs);
    g
}

/// The CRS of `proj:` attribute sets (an array's, then its group's...): the first CRS a set gives
/// ([`proj_crs_read`]), or else an unreadable `proj:wkt2` with the form of a CRS definition, kept
/// as an unknown CRS. That form is a CRS keyword opening a root whose brackets and quotes balance
/// (`stored_crs::is_crs_definition`, the vector drivers' policy for a `.prj`): GDAL may read what
/// terrio cannot, such as a root the CRS engine does not list (`TIMECRS`, `PARAMETRICCRS`,
/// `DERIVEDPROJCRS`, `IMAGECRS`, `FITTED_CS`; #1292), and the definition is kept for it. Each
/// unreadable `proj:wkt2` read on the way is reported: kept, or not used, also when a later key
/// or set gives the CRS (the store's keys disagree). Without the CRS engine (`ENGINE` false),
/// only the EPSG code they name.
fn proj_crs_of<const ENGINE: bool>(sets: &[&Value]) -> Option<CrsInfo> {
    let mut unread = Vec::new();
    let mut crs = None;
    for a in sets {
        let (c, u) = proj_crs_read::<ENGINE>(a);
        unread.extend(u);
        if c.is_some() {
            crs = c;
            break;
        }
    }
    let kept = if crs.is_none() { unread.iter().position(|(w, _)| wkt_shaped(w) && is_crs_definition(w)) } else { None };
    for (i, (_, e)) in unread.iter().enumerate() {
        let what = if Some(i) == kept { "kept as an unknown CRS" } else { "not used" };
        // The error may quote the attribute, which is not bounded: its first characters, with its
        // line breaks, control codes and format controls (terminal escapes, bidi overrides) shown
        // as spaces, as the vector drivers quote a stored definition.
        let quoted = quote_text(&e.to_string());
        crate::warnings::warn(format!("Zarr: proj:wkt2 {what} ({})", truncated(&quoted, 200)));
    }
    // Nothing is unread without the engine, but the compiler has to see it: this call alone would link
    // the engine and its EPSG database, 5 MB, into terrio-js/zarr.
    if !ENGINE {
        return crs;
    }
    crs.or_else(|| kept.map(|i| crate::crs::SpatialRef::from_wkt(unread[i].0.trim()).to_crs_info()))
}

/// [`proj_crs_of`] of one attribute set.
#[cfg(test)]
fn proj_crs<const ENGINE: bool>(a: &Value) -> Option<CrsInfo> {
    proj_crs_of::<ENGINE>(&[a])
}

/// The CRS of one set of `proj:` attributes, and an unreadable `proj:wkt2` passed over (its text
/// and why). Terrio tries `proj:code`, the EOPF samples' `proj:epsg`, `proj:wkt2` and
/// `proj:projjson` in that order, and takes the first that gives a CRS. The keys encode the same
/// CRS (the STAC projection extension's keys), so a key that does not resolve falls through to the
/// next, and a key that does is not checked against the later ones: a readable `proj:wkt2` gives
/// its CRS, identified or not, and a `proj:projjson` beside it is not read. A `proj:wkt2` is read
/// only when it is WKT that the CRS engine reads ([`SpatialRef::parse_literal`], whose WKT reader
/// is meant to refuse what GDAL 3.13.3's `importFromWkt` refuses; unverified against GDAL itself):
/// an empty one is skipped, and any other is passed over. Its leading byte-order marks are skipped
/// with its leading whitespace, as in the stored definition of a vector driver
/// (`stored_crs::definition`). Without the CRS engine (`ENGINE` false), only the EPSG code they
/// name.
///
/// [`SpatialRef::parse_literal`]: crate::crs::SpatialRef::parse_literal
fn proj_crs_read<const ENGINE: bool>(a: &Value) -> (Option<CrsInfo>, Option<(&str, crate::Error)>) {
    use crate::crs::SpatialRef;
    if !ENGINE {
        let code = a["proj:code"]
            .as_str()
            .and_then(epsg_code)
            .or_else(|| a["proj:epsg"].as_u64().and_then(|c| u32::try_from(c).ok()))
            .or_else(|| crate::drivers::vector::projjson::epsg(&a["proj:projjson"]));
        return (code.map(epsg_only), None);
    }
    let projjson_crs = || {
        let v = &a["proj:projjson"];
        if !v.is_object() {
            return None;
        }
        match crate::drivers::vector::projjson::epsg(v) {
            Some(code) => SpatialRef::from_epsg(code).ok(),
            // WKT built from PROJJSON, whose names keep a NUL JSON gives (`\u0000`): its names
            // cut there (`wkt_for_files`), so the WKT reads whole.
            None => Some(SpatialRef::from_wkt(&terrio_crs::wkt_for_files(&crate::drivers::vector::projjson::to_wkt1(v)?))),
        }
    };
    let coded = a["proj:code"]
        .as_str()
        .and_then(|code| SpatialRef::parse_literal(code).ok())
        .or_else(|| a["proj:epsg"].as_u64().and_then(|c| u32::try_from(c).ok()).and_then(|c| SpatialRef::from_epsg(c).ok()));
    if let Some(s) = coded {
        return (Some(s.to_crs_info()), None);
    }
    let wkt = a["proj:wkt2"]
        .as_str()
        .map(|wkt| wkt.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}'))
        .filter(|wkt| !wkt.trim().is_empty());
    let mut unread = None;
    if let Some(wkt) = wkt {
        let read =
            if wkt_shaped(wkt) { SpatialRef::parse_literal(wkt) } else { Err(crate::Error::InvalidData("not a WKT definition".into())) };
        match read {
            Ok(s) => return (Some(s.to_crs_info()), None),
            Err(e) => unread = Some((wkt, e)),
        }
    }
    (projjson_crs().map(|s| s.to_crs_info()), unread)
}

/// Text shaped as a WKT definition, a keyword and then its bracket (`PROJCRS[`): not an authority
/// code, a PROJ string or PROJJSON, which [`SpatialRef::parse_literal`] reads too but GDAL's
/// `importFromWkt` refuses. The shape only: which keywords name a CRS, and whether the definition
/// reads, the CRS engine decides. A `proj:wkt2` the engine cannot read must also pass
/// [`is_crs_definition`] to be kept. That check is stricter about the definition (its root must
/// be a CRS keyword, and its brackets and quotes must balance), but also accepts a CRS reference
/// (`is_crs_reference`), which this shape check refuses.
///
/// [`SpatialRef::parse_literal`]: crate::crs::SpatialRef::parse_literal
/// [`is_crs_definition`]: crate::drivers::vector::stored_crs::is_crs_definition
fn wkt_shaped(s: &str) -> bool {
    let s = s.trim_start();
    let key = s.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
    key > 0 && s[key..].trim_start().starts_with(['[', '('])
}

/// `s` cut to its first `max` characters, marked with an ellipsis when cut.
fn truncated(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    match s.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &s[..end]).into(),
        None => s.into(),
    }
}

/// An array read as a raster: its spatial and band dimensions.
struct Level {
    array: Array,
    xd: usize,
    yd: usize,
    /// The other dimensions, in the array's order: their every combination is a band, the last
    /// dimension varying fastest (as GDAL numbers the bands of arrays of three or more
    /// dimensions).
    bds: Vec<usize>,
    /// The dimensions read at one position, each with this position: see [`named_node`].
    fixed: Vec<(usize, usize)>,
    /// Rows stored south first (latitudes increasing), read north-up.
    south_up: bool,
    /// An overview level's own north-up geotransform, from its array, its layout entry or the
    /// group holding it (`multiscales_level_geo_transform`), when one places it; `None`
    /// otherwise, and the full resolution's transform scaled to its size is used.
    gt: Option<[f64; 6]>,
}

impl Level {
    fn size(&self) -> (usize, usize) {
        (self.array.shape[self.xd], self.array.shape[self.yd])
    }

    /// The index along each band dimension of a band (numbered from 1).
    fn band_index(&self, band: usize) -> Vec<usize> {
        band_index(&self.bds.iter().map(|&d| self.array.shape[d]).collect::<Vec<_>>(), band)
    }

    /// Reads a window (in north-up rows) of some bands (numbered from 1), band after band. Bands
    /// whose chunks lie apart are read apart, so that the chunks between them are not read. A
    /// window the process cannot hold is refused before anything is read.
    fn read_with_cancel(&self, w: crate::Window, bands: &[usize], cancel: Option<&crate::cancel::Cancellation>) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let size = self.array.data_type.size_bytes();
        let bytes = bands.len().checked_mul(w.width).and_then(|n| n.checked_mul(w.height)).and_then(|n| n.checked_mul(size));
        crate::dataset::fallible::check_usable(bytes, || {
            format!("a window of {}x{} pixels in {} band(s) is too large", w.width, w.height, bands.len())
        })
        .map_err(limited)?;
        // Decided on the calling thread, whose scoped options the groups' threads may not see.
        let allow_big = big_chunks_allowed();
        // One budget for the whole read, shared by the groups read at once ([`split`]).
        let requests = request_budget(&self.array);
        let Some(&last) = self.bds.last() else { return self.read_group(w, bands, requests, allow_big, cancel) };
        // A chunk shape short of the array's rank is refused by the read of each group.
        let step = self.array.chunks.get(last).map_or(1, |&c| c.max(1));
        let mut unique: Vec<usize> = bands.to_vec();
        unique.sort_unstable();
        unique.dedup();
        // Bands read together: the same index along the outer band dimensions, and near along
        // the last.
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for b in unique {
            let i = self.band_index(b);
            match groups.last_mut() {
                Some(g) => {
                    let j = self.band_index(g[g.len() - 1]);
                    if i[..i.len() - 1] == j[..j.len() - 1] && i[i.len() - 1] - j[j.len() - 1] < step {
                        g.push(b);
                    } else {
                        groups.push(vec![b]);
                    }
                }
                None => groups.push(vec![b]),
            }
        }
        if groups.len() == 1 && groups[0] == bands {
            return self.read_group(w, bands, requests, allow_big, cancel);
        }
        // Bands in ascending order whose groups all lie in the window's layout are decoded into
        // one buffer of the window's size, each group into its own part, as a single group is:
        // not read apart and copied into the window, which would hold it twice.
        #[cfg(target_endian = "little")]
        if !self.south_up && groups.iter().flatten().eq(bands.iter()) {
            let layouts: Vec<GroupRegion> = groups.iter().map(|g| self.group_region(w, g)).collect();
            let wh = w.width * w.height;
            if layouts.iter().zip(&groups).all(|(l, g)| l.is_window(w, g.len() * wh)) {
                let size = self.array.data_type.size_bytes();
                return self.window_in_place(bands.len() * wh, |bytes| {
                    let mut rest = bytes;
                    let mut parts = Vec::with_capacity(groups.len());
                    for g in &groups {
                        let (part, tail) = rest.split_at_mut(g.len() * wh * size);
                        parts.push(std::sync::Mutex::new(part));
                        rest = tail;
                    }
                    self.per_group(groups.len(), requests, |i, requests| {
                        if let Some(c) = cancel {
                            c.check()?;
                        }
                        region_len(&self.array, &layouts[i].shape, allow_big, cancel)?;
                        let mut part = parts[i].lock().map_err(|_| bad("a chunk decoder panicked"))?;
                        fill_region(&self.array, &layouts[i].start, &layouts[i].shape, requests, allow_big, cancel, &mut part)
                    })
                    .map(|_| ())
                });
            }
        }
        let parts = self.per_group(groups.len(), requests, |i, requests| {
            if let Some(c) = cancel {
                c.check()?;
            }
            Ok((groups[i].clone(), self.read_group(w, &groups[i], requests, allow_big, cancel)?))
        })?;
        let n = w.width * w.height;
        let find =
            |b: usize| parts.iter().enumerate().find_map(|(p, (g, _))| g.iter().position(|x| *x == b).map(|i| (p, i))).unwrap_or((0, 0));
        macro_rules! pick {
            ($($v:ident),*) => {
                match &parts[0].1 {
                    $(RasterData::$v(_) => {
                        let mut out = Vec::new();
                        crate::dataset::fallible::reserve(&mut out, bands.len() * n, "a Zarr window")?;
                        for &b in bands {
                            let (p, i) = find(b);
                            if let RasterData::$v(v) = &parts[p].1 {
                                out.extend_from_slice(&v[i * n..(i + 1) * n]);
                            }
                        }
                        RasterData::$v(out)
                    })*
                }
            };
        }
        Ok(pick!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64))
    }

    /// The region of the array a group of bands is read from, and where the window's values lie
    /// in it.
    fn group_region(&self, w: crate::Window, bands: &[usize]) -> GroupRegion {
        let nd = self.array.shape.len();
        let (_, rows) = self.size();
        let mut start = vec![0usize; nd];
        let mut shape = vec![1usize; nd];
        start[self.xd] = w.x;
        shape[self.xd] = w.width;
        start[self.yd] = if self.south_up { rows - w.y - w.height } else { w.y };
        shape[self.yd] = w.height;
        // The box of band indices the bands span.
        let indices: Vec<Vec<usize>> = bands.iter().map(|&b| self.band_index(b.max(1))).collect();
        for (k, &d) in self.bds.iter().enumerate() {
            let lo = indices.iter().map(|i| i[k]).min().unwrap_or(0);
            let hi = indices.iter().map(|i| i[k]).max().unwrap_or(0);
            start[d] = lo;
            shape[d] = hi - lo + 1;
        }
        for &(d, at) in &self.fixed {
            start[d] = at;
        }
        // Saturating: a region the process cannot hold is refused by [`region_len`], whatever these hold.
        let strides: Vec<usize> = (0..nd).map(|d| shape[d + 1..].iter().fold(1usize, |n, &x| n.saturating_mul(x))).collect();
        // The offset of each band's values in the region read.
        let band_offsets = indices
            .iter()
            .map(|i| self.bds.iter().enumerate().fold(0usize, |o, (k, &d)| o.saturating_add((i[k] - start[d]).saturating_mul(strides[d]))))
            .collect();
        GroupRegion { start, xs: strides[self.xd], ys: strides[self.yd], shape, band_offsets }
    }

    /// Calls `f(group, requests)` for each of `groups` groups of bands and collects the results:
    /// from a remote store, the groups share the read's requests in flight ([`split`]); else in
    /// parallel unless their chunks are decoded a few at a time ([`decoding_at_once`]).
    fn per_group<R: Send>(&self, groups: usize, requests: usize, f: impl Fn(usize, usize) -> Result<R> + Sync + Send) -> Result<Vec<R>> {
        if waits(&self.array) {
            let (at_once, each) = split(requests, groups);
            crate::par::map_waiting(groups, at_once, |i| f(i, each))
        } else if decoding_at_once(decoded_bytes(&self.array)) < crate::par::threads() {
            (0..groups).map(|i| f(i, requests)).collect()
        } else {
            crate::par::map_range(groups, |i| f(i, requests)).into_iter().collect()
        }
    }

    /// A window of `len` values, set to the array's fill value, which `fill` decodes into as
    /// little-endian bytes.
    #[cfg(target_endian = "little")]
    fn window_in_place(&self, len: usize, fill: impl FnOnce(&mut [u8]) -> Result<()>) -> Result<RasterData> {
        let a = &self.array;
        let size = a.data_type.size_bytes();
        let fill_bytes = a.fill_bytes();
        macro_rules! in_place {
            ($t:ty, $variant:ident) => {{
                let value = <$t>::from_le_bytes(
                    fill_bytes[..]
                        .try_into()
                        .map_err(|_| bad(format!("a fill value of {} bytes for elements of {size}", fill_bytes.len())))?,
                );
                let mut out: Vec<$t> = crate::dataset::fallible::filled(len, value, "a Zarr window")?;
                // The elements' bytes, little-endian on this target as the region's are.
                fill(bytemuck::cast_slice_mut(&mut out[..]))?;
                RasterData::$variant(out)
            }};
        }
        Ok(match a.data_type {
            DataType::U8 => in_place!(u8, U8),
            DataType::I8 => in_place!(i8, I8),
            DataType::U16 => in_place!(u16, U16),
            DataType::I16 => in_place!(i16, I16),
            DataType::U32 => in_place!(u32, U32),
            DataType::I32 => in_place!(i32, I32),
            DataType::U64 => in_place!(u64, U64),
            DataType::I64 => in_place!(i64, I64),
            DataType::F32 => in_place!(f32, F32),
            DataType::F64 => in_place!(f64, F64),
        })
    }

    /// Reads a window of some bands, those between the first and the last (in band order) read
    /// together, with at most `requests` in flight from a remote store and chunks past GDAL's size
    /// rule allowed or not as `allow_big` says.
    fn read_group(
        &self,
        w: crate::Window,
        bands: &[usize],
        requests: usize,
        allow_big: bool,
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        let a = &self.array;
        let region = self.group_region(w, bands);
        // The region's elements: refused before any product of its shape is taken when the
        // process cannot hold it (two bands far apart span a large region), as the reads below
        // would refuse it.
        let n = region_len(a, &region.shape, allow_big, cancel)?;
        let size = a.data_type.size_bytes();
        // At most `n` elements a band (the window is in the region), checked by `Level::read`.
        let len = bands.len().checked_mul(w.width * w.height).ok_or_else(|| bad("a window too large"))?;
        // A region whose elements are the window's values in their order (north up, along rows,
        // the bands one after another as asked, nothing else) is decoded into the values in place
        // rather than into bytes copied into them: one buffer of the window's size, not two.
        #[cfg(target_endian = "little")]
        if len > 0 && !self.south_up && n == len && region.is_window(w, len) {
            return self.window_in_place(n, |bytes| fill_region(a, &region.start, &region.shape, requests, allow_big, cancel, bytes));
        }
        let GroupRegion { start, shape, xs, ys, band_offsets } = region;
        let mut bytes = Vec::new();
        if n > 0 {
            bytes = repeated(&a.fill_bytes(), n, "a Zarr region")?;
            fill_region(a, &start, &shape, requests, allow_big, cancel, &mut bytes)?;
        }
        // Rearranged band-major, north-up, from the region's little-endian elements.
        let index = |offset: usize, r: usize| {
            let rr = if self.south_up { w.height - 1 - r } else { r };
            (rr * ys + offset) * size
        };
        macro_rules! reorder {
            ($t:ty, $variant:ident) => {{
                let mut out: Vec<$t> = crate::dataset::fallible::filled(len, <$t>::default(), "a Zarr window")?;
                // One row of one band at a time, its values `xs` elements apart in the region.
                crate::par::chunks_mut(&mut out, w.width.max(1), |k, line| {
                    let from = index(band_offsets[k / w.height], k % w.height);
                    // Indexed whole: a region too short for the row is a panic, not zeros.
                    let row = &bytes[from..from + ((line.len() - 1) * xs + 1) * size];
                    for (v, e) in line.iter_mut().zip(row.chunks(xs * size)) {
                        *v = <$t>::from_le_bytes(e[..size].try_into().unwrap_or_default());
                    }
                });
                RasterData::$variant(out)
            }};
        }
        Ok(match a.data_type {
            DataType::U8 => reorder!(u8, U8),
            DataType::I8 => reorder!(i8, I8),
            DataType::U16 => reorder!(u16, U16),
            DataType::I16 => reorder!(i16, I16),
            DataType::U32 => reorder!(u32, U32),
            DataType::I32 => reorder!(i32, I32),
            DataType::U64 => reorder!(u64, U64),
            DataType::I64 => reorder!(i64, I64),
            DataType::F32 => reorder!(f32, F32),
            DataType::F64 => reorder!(f64, F64),
        })
    }

    /// Reads the pixels at columns `cols` of rows `rows` (north-up; each in any order, repeated or
    /// not) of some bands, `(bands, rows, cols)` band-major, as GDAL's nearest-neighbour
    /// decimation reads them: picked from the chunks that hold them, each decoded once
    /// ([`read_points`]), no buffer beside the output larger than a chunk. A decimated read of an
    /// array of billions of columns reads the few chunks it samples, and one of a 1 GiB chunk holds
    /// that chunk once, not the window spanning the pixels.
    fn read_sampled_with_cancel(
        &self,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let a = &self.array;
        let nd = a.shape.len();
        let (width, height) = self.size();
        if cols.iter().any(|&c| c >= width) || rows.iter().any(|&r| r >= height) {
            return Err(bad(format!("a pixel outside the {width}x{height} array")));
        }
        let size = a.data_type.size_bytes();
        let (nr, nc) = (rows.len(), cols.len());
        let len = bands.len().checked_mul(nr).and_then(|n| n.checked_mul(nc));
        let bytes = crate::dataset::fallible::check_usable(len.and_then(|n| n.checked_mul(size)), || {
            format!("a window of {nc}x{nr} pixels in {} band(s) is too large", bands.len())
        })
        .map_err(limited)?;
        // The bands' indices along the band dimensions, all read at once, so that a chunk holding
        // several bands is decoded once; rows stored south first are their stored rows.
        let indices: Vec<Vec<usize>> = bands.iter().map(|&b| self.band_index(b.max(1))).collect();
        let sel: Vec<Vec<usize>> = (0..nd)
            .map(|d| match self.bds.iter().position(|&bd| bd == d) {
                Some(k) => {
                    let mut along: Vec<usize> = indices.iter().map(|i| i[k]).collect();
                    along.sort_unstable();
                    along.dedup();
                    along
                }
                None if d == self.xd => cols.to_vec(),
                None if d != self.yd => self.fixed.iter().filter(|f| f.0 == d).map(|f| f.1).collect(),
                None => rows.iter().map(|&r| if self.south_up { height - 1 - r } else { r }).collect(),
            })
            .collect();
        let values = read_points(a, &sel, cancel)?;
        // In C order over the selection.
        let strides: Vec<usize> = (0..nd).map(|d| sel[d + 1..].iter().map(Vec::len).product()).collect();
        let (xs, ys) = (strides[self.xd], strides[self.yd]);
        let mut picked = buffer(bytes, "a Zarr window")?;
        for index in &indices {
            let band: usize = self.bds.iter().enumerate().map(|(k, &d)| sel[d].binary_search(&index[k]).unwrap_or(0) * strides[d]).sum();
            for r in 0..nr {
                for c in 0..nc {
                    let i = (band + r * ys + c * xs) * size;
                    picked.extend_from_slice(&values[i..i + size]);
                }
            }
        }
        macro_rules! typed {
            ($t:ty, $variant:ident) => {{
                let mut out: Vec<$t> = Vec::new();
                crate::dataset::fallible::reserve(&mut out, picked.len() / size, "a Zarr window")?;
                out.extend(picked.chunks_exact(size).map(|e| <$t>::from_le_bytes(e.try_into().unwrap_or_default())));
                RasterData::$variant(out)
            }};
        }
        Ok(match a.data_type {
            DataType::U8 => RasterData::U8(picked),
            DataType::I8 => typed!(i8, I8),
            DataType::U16 => typed!(u16, U16),
            DataType::I16 => typed!(i16, I16),
            DataType::U32 => typed!(u32, U32),
            DataType::I32 => typed!(i32, I32),
            DataType::U64 => typed!(u64, U64),
            DataType::I64 => typed!(i64, I64),
            DataType::F32 => typed!(f32, F32),
            DataType::F64 => typed!(f64, F64),
        })
    }
}

/// A Zarr raster read by window: its full-resolution array and the lower-resolution levels of
/// its multiscales layout.
struct ZarrSource {
    levels: std::sync::Arc<Vec<Level>>,
    /// Whether its header lists the arrays of the group it was opened by (`SUBDATASET_*` items),
    /// which the whole read ([`read_node`]) does not give.
    lists_subdatasets: bool,
    /// Redacts location-written local store paths in chunk-read errors after lazy open.
    redaction: Option<std::sync::Arc<LocalRedaction>>,
}

impl ZarrSource {
    fn redact(&self, err: Error) -> Error {
        match &self.redaction {
            Some(r) => r.apply(err),
            None => err,
        }
    }
}

impl crate::cog::WindowSource for ZarrSource {
    /// A local store's reader is opened again by its name. The clones of a store on a server share
    /// the shard indexes and the decoded chunks it has fetched, and those of an Icechunk repository,
    /// whose branch may have moved to another commit, read the commit it was opened at.
    fn shared_clone(&self) -> Option<Box<dyn crate::cog::WindowSource>> {
        self.clones_pin_open_file().then(|| {
            Box::new(Self { levels: self.levels.clone(), lists_subdatasets: self.lists_subdatasets, redaction: self.redaction.clone() })
                as _
        })
    }

    fn clones_pin_open_file(&self) -> bool {
        let node = &self.levels[0].array.node;
        node.in_repository() || node.is_served()
    }

    fn overviews(&self) -> Vec<(usize, usize)> {
        self.levels[1..].iter().map(Level::size).collect()
    }

    /// The level's own transform, if it has one: `levels[0]` is the full resolution, so overview
    /// `i` is `levels[i + 1]`.
    fn overview_geo_transform(&self, overview: usize) -> Option<[f64; 6]> {
        self.levels.get(overview.checked_add(1)?)?.gt
    }

    fn band_integer_nodata(&self, _band: usize, overview: Option<usize>) -> Option<i128> {
        let level = overview.map_or(0, |i| i + 1);
        let array = &self.levels.get(level)?.array;
        matches!(array.data_type, DataType::I64 | DataType::U64)
            .then(|| crate::dataset::exact_nodata(array.integer_fill, array.fill))
            .flatten()
    }

    /// A window reads the chunks it covers alone. A group that lists arrays (it holds more than
    /// one), opened by its name, is still written from the whole read (as it was), which lists none
    /// of them, so it reports `false`; its windows read only the chunks they cover all the same,
    /// which `translate_lazy` relies on to read the part of it a window past its edge covers.
    fn reads_by_window(&self) -> bool {
        !self.lists_subdatasets
    }

    /// The whole read ([`read_node`]) gives the header's metadata items, but for a group's list
    /// of its arrays.
    fn whole_read_keeps_metadata(&self) -> bool {
        !self.lists_subdatasets
    }

    /// The height of the chunks read alone (a shard's inner chunks, when it is read by parts).
    /// A south-up array aligns its strips to them only when its height is a whole number of them.
    fn row_alignment(&mut self) -> Option<usize> {
        let l = &self.levels[0];
        let p = &l.array.pipeline;
        // A chunk shape short of the array's rank has none, and is refused when read.
        let h = match &p.shard {
            Some(shard) if p.codecs.is_empty() => shard.chunks.get(l.yd),
            _ => l.array.chunks.get(l.yd),
        }
        .copied()?;
        let rows = l.array.shape[l.yd];
        (h > 0 && (!l.south_up || rows.is_multiple_of(h))).then_some(h)
    }

    fn block_alignment(&mut self) -> Option<(usize, usize)> {
        let h = self.row_alignment()?;
        let l = &self.levels[0];
        let p = &l.array.pipeline;
        let w = match &p.shard {
            Some(shard) if p.codecs.is_empty() => shard.chunks.get(l.xd),
            _ => l.array.chunks.get(l.xd),
        }
        .copied()?;
        (w > 0).then_some((w, h))
    }

    /// The directory of a local store, which an output inside it would replace; remote stores
    /// have none.
    fn input_paths(&self) -> Result<Vec<String>> {
        Ok(self.levels[0].array.node.source_directory().map(|p| p.to_string_lossy().into_owned()).into_iter().collect())
    }

    fn read(&mut self, level: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, None)
    }

    fn read_with_cancel(
        &mut self,
        level: usize,
        window: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        let l = self.levels.get(level).ok_or_else(|| bad(format!("no overview {}", level.saturating_sub(1))))?;
        let (w, h) = l.size();
        if !window.fits(w, h) {
            return Err(bad(format!("window outside the {w}x{h} level")));
        }
        l.read_with_cancel(window, bands, cancel).map_err(|e| self.redact(e))
    }

    fn read_for_resampling_with_cancel(
        &mut self,
        level: usize,
        window: crate::Window,
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<RasterData> {
        self.read_with_cancel(level, window, bands, cancel)
    }

    fn read_sampled(&mut self, level: usize, cols: &[usize], rows: &[usize], bands: &[usize]) -> Result<Option<RasterData>> {
        self.read_sampled_with_cancel(level, cols, rows, bands, None)
    }

    fn read_sampled_with_cancel(
        &mut self,
        level: usize,
        cols: &[usize],
        rows: &[usize],
        bands: &[usize],
        cancel: Option<&crate::cancel::Cancellation>,
    ) -> Result<Option<RasterData>> {
        let l = self.levels.get(level).ok_or_else(|| bad(format!("no overview {}", level.saturating_sub(1))))?;
        l.read_sampled_with_cancel(cols, rows, bands, cancel).map(Some).map_err(|e| self.redact(e))
    }
}

/// Opens the raster of a store, group or array node, at the positions `at` ([`named_node`]): its
/// header (without pixels) and reader.
fn open_node(node: &Node, at: &[usize], list_subdatasets: bool) -> Result<(RasterDataset, ZarrSource)> {
    open_node_with::<true>(node, at, list_subdatasets)
}

/// [`open_node`], the CRS resolved by terrio's CRS engine or (`ENGINE` false) reduced to the EPSG
/// code the store names: neither CF grid mapping parameters nor a GDAL sidecar are then read.
fn open_node_with<const ENGINE: bool>(node: &Node, at: &[usize], list_subdatasets: bool) -> Result<(RasterDataset, ZarrSource)> {
    let (array, group, ms) = locate(node)?;
    let nd = array.shape.len();
    if nd < 2 {
        return Err(Error::Unsupported(format!("Zarr arrays of {nd} dimensions are not supported as rasters")));
    }
    // GeoZarr attributes: the array's, its group's, its multiscales level's and the multiscales
    // group's.
    let group_attrs_v = group.as_ref().map(group_attrs).unwrap_or(json!({}));
    let name = array.node.name();
    let level_item = ms.as_ref().and_then(|m| m.layout.iter().find(|l| layout_array(m, l, Some(&name)).as_ref() == Some(&array.node)));
    let ms_attrs = ms.as_ref().map(|m| group_attrs(&m.group)).unwrap_or(json!({}));
    let null = Value::Null;
    let attr_sets: Vec<&Value> = vec![&array.attrs, &group_attrs_v, level_item.unwrap_or(&null), &ms_attrs];
    let dim_size = |name: &str| array.dims.iter().position(|d| d == name).map(|i| array.shape[i]);
    let geo = geozarr::<ENGINE>(&attr_sets, |y, x| Some((dim_size(y)?, dim_size(x)?)));
    let (xd, yd) = axes(&array, &attr_sets);
    let mut fixed: Vec<usize> = (0..nd).filter(|d| *d != xd && *d != yd).collect();
    let dim_name = |d: usize| array.dims.get(d).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("dim{d}"));
    let others = |dims: &[usize]| match dims {
        [] => "none".to_string(),
        _ => dims.iter().map(|&d| format!("{} ({})", dim_name(d), array.shape[d])).collect::<Vec<_>>().join(", "),
    };
    if at.len() > fixed.len() {
        return Err(bad(format!("{TOO_MANY_POSITIONS}{}) for the dimensions other than x and y: {}", at.len(), others(&fixed))));
    }
    let bds = fixed.split_off(at.len());
    if let Some((&d, i)) = fixed.iter().zip(at).find(|&(&d, &i)| i >= array.shape[d]) {
        return Err(bad(format!("{POSITION_PAST_PREFIX}{i}{POSITION_PAST_INFIX}{} of dimension {}", array.shape[d], dim_name(d))));
    }
    let fixed: Vec<(usize, usize)> = fixed.into_iter().zip(at.iter().copied()).collect();
    let (cols, rows) = (array.shape[xd], array.shape[yd]);
    // At most 65536 bands, as GDAL 3.12.1 exposes an array as a raster
    // (`GDALMDArray::AsClassicDataset`): a store declaring billions would have terrio describe
    // each.
    let mut bands = 1usize;
    for &d in &bds {
        if array.shape[d] > MAX_BANDS / bands.max(1) {
            let key = array.node.store_and_key().1;
            let prefix = if key.is_empty() { "/" } else { key };
            return Err(bad(format!(
                "Too many bands. Operate on a sliced view: name positions after the array, such as {prefix}{}{}, of its dimensions {}",
                at.iter().map(|i| format!(":{i}")).collect::<String>(),
                ":0".repeat(bds.len()),
                others(&fixed.iter().map(|f| f.0).chain(bds.iter().copied()).collect::<Vec<_>>())
            )));
        }
        bands *= array.shape[d];
    }
    if bands == 0 {
        return Err(bad(format!("{}: an empty dimension", array.node.display())));
    }

    // Check the raster before coordinate or band arrays can allocate their metadata buffers.
    crate::declared::check(cols, rows, bands, array.data_type, false)?;

    // Georeferencing: a grid mapping variable (xarray), or X/Y coordinate arrays (GDAL).
    let mut gt = geo.gt;
    let mut crs = geo.crs;
    // A coordinate or grid mapping array: in the array's group or, as GDAL looks for them, in a
    // group above.
    let sibling = |name: &str| {
        let mut g = group.clone();
        while let Some(n) = g {
            if let Ok(a) = read_array(&n.join(name)) {
                return Some(a);
            }
            g = n.parent();
        }
        None
    };
    // Without the CRS engine, the grid mapping is read for its geotransform alone.
    if let Some(gm) = array.attrs["grid_mapping"].as_str().filter(|_| ENGINE || gt.is_none()).and_then(sibling) {
        if ENGINE && crs.is_none() {
            // Its WKT, or its CF parameters (as GDAL reads them).
            let numbers = |k: &str| match &gm.attrs[k] {
                Value::Number(n) => n.as_f64().map(|v| vec![v]),
                Value::Array(a) => Some(a.iter().filter_map(Value::as_f64).collect()),
                _ => None,
            };
            crs = super::cf::cf_crs(|k| gm.attrs[k].as_str().map(str::to_string), numbers).map(|c| match &c.proj4 {
                // CF parameters: a PROJ string, parsed by terrio (not matched to an EPSG code).
                Some(p) => crate::crs::SpatialRef::parse_literal(p).map(|s| s.to_crs_info()).unwrap_or(c),
                None => c,
            });
        }
        if gt.is_none() {
            gt = gm.attrs["GeoTransform"].as_str().and_then(|s| {
                let v: Vec<f64> = s.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                <[f64; 6]>::try_from(v).ok()
            });
        }
    }
    if gt.is_none() {
        // The two arrays fetched together on a remote store (one round trip, not two).
        let coord = |d: usize| -> Option<Vec<f64>> {
            let a = sibling(array.dims.get(d)?)?;
            // A shard is read as before: only an unsharded chunk is kept.
            let a = Array { kept_remotely: a.pipeline.shard.is_none(), ..a };
            (a.shape == [array.shape[d]]).then(|| read_all_f64(&a)).flatten()
        };
        // A read the batch did not run (a fork, a revoked STAC consent) is an error of the open; a
        // coordinate array that cannot be read, as on a read of it alone, leaves no geotransform.
        let both = crate::par::map_waiting(2, if waits(&array) { 2 } else { 1 }, |i| Ok(coord(if i == 0 { xd } else { yd })))?;
        if let [Some(x), Some(y)] = &both[..]
            && cols > 1
            && rows > 1
        {
            let dx = (x[cols - 1] - x[0]) / (cols - 1) as f64;
            let dy = (y[rows - 1] - y[0]) / (rows - 1) as f64;
            gt = Some([x[0] - dx / 2.0, dx, 0.0, y[0] - dy / 2.0, 0.0, dy]);
        }
    }
    if crs.is_none() {
        crs = crs_attribute::<ENGINE>(&array.attrs["_CRS"]);
    }
    if ENGINE
        && crs.is_none()
        && array.key_prefix.starts_with('c')
        && let Some(g) = &group
    {
        // GDAL's Zarr v3 writer keeps the CRS in a sidecar inside the store.
        crs = g.get("pam.aux.xml", Range::Whole).ok().flatten().and_then(|b| common::parse_pam(&String::from_utf8_lossy(&b)).crs);
    }
    let dim = |d: usize| array.dims.get(d).map(String::as_str);
    if crs.is_none() && array.node.knows_root() && (dim(yd), dim(xd)) == (Some("y"), Some("x")) {
        // A Sentinel-2 product of the EOPF names the CRS of its projected grids on its root group (with
        // capitals in its version 2.6). GDAL 3.13.3 gives it to the product's grids of latitudes and
        // longitudes too.
        let root = group_attrs(&array.node.join("/"));
        let code = ["horizontal_crs_code", "horizontal_CRS_code"].map(|name| &root["other_metadata"][name]);
        crs = proj_crs_of::<ENGINE>(&code.map(|code| json!({ "proj:code": code })).each_ref());
    }
    let has_gt = gt.is_some();
    let south_up = gt.is_some_and(|g| g[5] > 0.0);
    let gt = gt.unwrap_or(common::NO_GEOTRANSFORM);
    if gt[2] != 0.0 || gt[4] != 0.0 {
        return Err(Error::Unsupported("rotated geotransforms are not supported".into()));
    }
    let raster = Raster {
        cols,
        rows,
        bands,
        x_min: gt[0],
        // A north-up grid's origin is its top; a south-up grid's, and that of a raster without
        // a geotransform (which spans (0, 0) to (cols, rows), as `common::make_raster` builds
        // them), is its bottom.
        y_min: if has_gt && gt[5] < 0.0 { gt[3] + gt[5] * rows as f64 } else { gt[3] },
        cell_size_x: gt[1],
        cell_size_y: gt[5].abs(),
        nodata: array.fill.unwrap_or(-9999.0),
        data_type: array.data_type,
        crs: crs.unwrap_or_default(),
        metadata: band_dim_metadata(&array, &bds, |d| sibling(array.dims.get(d)?)),
        data: RasterData::new_filled(array.data_type, 0, 0.0),
    };
    let mut header = RasterDataset::with_driver(raster, RasterDriver::Zarr, array.fill.is_some());
    if matches!(array.data_type, DataType::I64 | DataType::U64)
        && let Some(exact) = crate::dataset::exact_nodata(array.integer_fill, array.fill)
    {
        header.set_integer_nodata(Some(exact));
    }
    header.geotransform_present = Some(has_gt);
    // The first band read among those of the whole array, whose colors are listed.
    let first = fixed.iter().fold(0usize, |n, &(d, at)| n.saturating_mul(array.shape[d]).saturating_add(at)).saturating_mul(bands);
    header.band_metadata = (0..bands)
        .map(|i| {
            let colors = &array.attrs["COLOR_INTERPRETATION"];
            let color = if colors.is_string() { colors.as_str() } else { colors.get(first.saturating_add(i)).and_then(Value::as_str) };
            crate::BandMetadata { color_interp: Some(color.unwrap_or("Undefined").into()), ..Default::default() }
        })
        .collect();
    // A group opened: its arrays, as GDAL lists them (for its header: not to read its pixels).
    let mut lists_subdatasets = false;
    if list_subdatasets && array.node != *node {
        let items = subdatasets(node);
        lists_subdatasets = !items.is_empty();
        header.raster.metadata.extend(items);
    }

    // The lower-resolution levels of the multiscales layout, largest first.
    let mut levels: Vec<Level> = Vec::new();
    if let Some(ms) = &ms {
        for item in &ms.layout {
            let Some(n) = layout_array(ms, item, Some(&name)).or_else(|| layout_array(ms, item, None)) else { continue };
            if n == array.node || levels.iter().any(|l| l.array.node == n) {
                continue;
            }
            let Ok(a) = read_array(&n) else { continue };
            if a.shape.len() != nd || a.data_type != array.data_type {
                continue;
            }
            let (w, h) = (a.shape[xd], a.shape[yd]);
            if w <= cols
                && h <= rows
                && (w, h) != (cols, rows)
                && w > 0
                && h > 0
                && (0..nd).filter(|&d| d != xd && d != yd).all(|d| a.shape[d] == array.shape[d])
            {
                let own = if has_gt {
                    multiscales_level_geo_transform(&a, &n, item, ms, &attr_sets, (xd, yd), (gt, cols, rows))
                } else {
                    Ok(None)
                };
                // A level whose position cannot be read is not an overview, as one whose array
                // cannot be read is not: read at a guessed position, it would be misplaced. On a
                // store whose objects the caller fetches, a read waiting for them is no failure:
                // the open runs again once they are fetched, so no warning is left from it. The
                // warning names the store as the caller did, less the credentials of its URL.
                let own = match own {
                    Ok(own) => own,
                    Err(e) => {
                        if !n.awaits_objects() {
                            let message = format!("Zarr: overview level {} not used: {e}", n.display());
                            crate::warnings::warn(crate::vsi::redact_diagnostic_location(&message).into_owned());
                        }
                        continue;
                    }
                };
                levels.push(Level { array: a, xd, yd, bds: bds.clone(), fixed: fixed.clone(), south_up, gt: own });
            }
        }
    }
    levels.sort_by_key(|l| std::cmp::Reverse(l.size().0 * l.size().1));
    levels.insert(0, Level { array, xd, yd, bds, fixed, south_up, gt: None });
    Ok((header, ZarrSource { levels: levels.into(), lists_subdatasets, redaction: None }))
}

/// The north-up geotransform a multiscales level gives itself: the `spatial:transform` (or
/// `spatial:bbox`) of its array, of its layout entry or else of a group holding it (read only
/// then), which the multiscales convention (v0.1, "Absolute Positioning") makes the level's own.
/// Each is tried in turn (its transform, then its bbox, whose rows are taken in the full
/// resolution's order) and the first that fits the level is taken: one with a pixel size that is
/// not positive, whose rows run the other way from the full resolution's, or that does not cover
/// the size of the full resolution's extent (`base_gt` over `cols` x `rows`; its position is not
/// compared) does not, such as the full resolution's transform kept on a level's array. The
/// registration and spatial dimensions may come from any of them, then from the full resolution's
/// attributes (`base`); its transform may not. None when none fits; an error when the group's
/// metadata cannot be read (not when it is missing, nor when a served store answers with a body
/// that is not JSON), since the level's position is then unknown.
fn multiscales_level_geo_transform(
    a: &Array,
    node: &Node,
    item: &Value,
    ms: &Multiscales,
    base: &[&Value],
    (xd, yd): (usize, usize),
    (base_gt, cols, rows): ([f64; 6], usize, usize),
) -> Result<Option<[f64; 6]>> {
    let south_up = base_gt[5] > 0.0;
    // The registration and spatial dimensions, from the first of `sets`, then of `base`, that has
    // them: a position is taken from its own set alone.
    let context = |sets: &[&Value]| {
        let first = |key: &str| sets.iter().chain(base).map(|v| &v[key]).find(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
        json!({"spatial:registration": first("spatial:registration"), "spatial:dimensions": first("spatial:dimensions")})
    };
    let dim_size = |name: &str| a.dims.iter().position(|d| d == name).map(|i| a.shape[i]);
    let shape = |y: &str, x: &str| Some((dim_size(y)?, dim_size(x)?));
    // A level covers the full resolution's extent, to within one of its pixels (its size rounded):
    // a transform that does not (the full resolution's, a group's of another resolution) is not
    // the level's. Only the extent's size is compared, not its position: a level may be placed
    // apart from the full resolution.
    let covers = |res: f64, n: usize, base_res: f64, base_n: usize| (res * n as f64 - base_res * base_n as f64).abs() <= res * (1.0 + 1e-9);
    let fits = |gt: &[f64; 6]| {
        (gt[5] > 0.0) == south_up
            && gt[1] > 0.0
            && gt[5] != 0.0
            && covers(gt[1], a.shape[xd], base_gt[1], cols)
            && covers(gt[5].abs(), a.shape[yd], base_gt[5].abs(), rows)
    };
    // Only the geotransform is taken, so the CRS engine is not used (`geozarr::<false>`): the CRS
    // stays the full resolution's.
    // A set's `spatial:transform` is tried first, then, when it does not fit (the full
    // resolution's kept on a level's array), the set's own `spatial:bbox`. A bbox has no row
    // order (`geozarr` places it north-up): in a south-up store its rows are stored south first,
    // as the full resolution's, so its origin is at its bottom (turned north-up again below).
    let without = |set: &Value, key: &str| {
        let mut v = set.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove(key);
        }
        v
    };
    // In a south-up store, a north-up transform as the rows are stored, and back again.
    let flip_rows = |gt: [f64; 6]| if south_up { [gt[0], gt[1], 0.0, gt[3] + gt[5] * a.shape[yd] as f64, 0.0, -gt[5]] } else { gt };
    let placed = |set: &Value, ctx: &Value| {
        geozarr::<false>(&[ctx, &without(set, "spatial:bbox")], shape)
            .gt
            .filter(fits)
            .or_else(|| geozarr::<false>(&[ctx, &without(set, "spatial:transform")], shape).gt.map(flip_rows).filter(fits))
    };
    // The level's own attributes, then its layout entry, then a group holding it (which may hold
    // other levels' arrays too), whose metadata is read only when neither places the level.
    let ctx = context(&[&a.attrs, item]);
    let mut gt = placed(&a.attrs, &ctx).or_else(|| placed(item, &ctx));
    if gt.is_none()
        && let Some(g) = node.parent().filter(|g| *g != ms.group)
    {
        // Read strictly: a group whose metadata cannot be read may place the level. On a served
        // store, a document that is not JSON counts as missing, as some servers answer unknown
        // paths with a page (as `zarr_store::Store::probe` does).
        let served = g.is_served();
        let doc = |f: &str| match g.json(f) {
            Err(crate::Error::InvalidData(_)) if served => Ok(None),
            r => r,
        };
        let group = match doc(".zattrs")? {
            Some(v) => v,
            None => doc("zarr.json")?.map(|m| m["attributes"].clone()).filter(Value::is_object).unwrap_or(json!({})),
        };
        gt = placed(&group, &context(&[&a.attrs, item, &group]));
    }
    // Stored south first, read north-up: the origin at the level's top.
    Ok(gt.map(flip_rows))
}

/// The index along each of dimensions of sizes `sizes` of a band (numbered from 1), the last
/// dimension varying fastest.
fn band_index(sizes: &[usize], band: usize) -> Vec<usize> {
    let mut rest = band.saturating_sub(1);
    let mut out = vec![0; sizes.len()];
    for (k, &n) in sizes.iter().enumerate().rev() {
        out[k] = rest % n.max(1);
        rest /= n.max(1);
    }
    out
}

/// The most bands whose dimension indices and values are listed.
const MAX_BAND_DIM_METADATA: usize = 65536;

/// The most bands of an array read as a raster, GDAL's.
const MAX_BANDS: usize = 65536;

/// The position of each band in the dimensions of an array of more than three dimensions, as
/// GDAL's band metadata `DIM_<name>_INDEX`, `DIM_<name>_VALUE` and `DIM_<name>_UNIT` (the
/// coordinate and its unit, when the dimension has a coordinate array, found by `coord`), as
/// `BAND_<n>_DIM_<name>_...` items, and the dimensions as `DIM_EXTRA`.
fn band_dim_metadata(array: &Array, bds: &[usize], coord: impl Fn(usize) -> Option<Array> + Sync) -> Vec<(String, String)> {
    let sizes: Vec<usize> = bds.iter().map(|&d| array.shape[d]).collect();
    let bands: usize = sizes.iter().product();
    if bds.len() < 2 || bands > MAX_BAND_DIM_METADATA {
        return Vec::new();
    }
    let names: Vec<String> =
        bds.iter().map(|&d| array.dims.get(d).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| format!("dim{d}"))).collect();
    // Each dimension's coordinates at once, retaining its own shape check even when names
    // repeat. Scope only the blocking metadata lookup; decoding can yield to unrelated pool
    // work, so its chunk policy is passed explicitly instead of holding thread-local options.
    let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
    let allow_big = big_chunks_allowed();
    let (values, units): (Vec<Option<Vec<f64>>>, Vec<Option<String>>) = crate::par::map_range(bds.len(), |k| {
        let a = context.enter().ok().and_then(|_scope| coord(bds[k]).filter(|a| a.shape == [array.shape[bds[k]]]));
        (
            a.as_ref().and_then(|a| read_all_f64_with_chunk_policy(a, allow_big)),
            a.and_then(|a| a.attrs["units"].as_str().map(str::to_string)),
        )
    })
    .into_iter()
    .unzip();
    let mut out = vec![("DIM_EXTRA".to_string(), format!("{{{}}}", names.join(",")))];
    for b in 1..=bands {
        for (k, i) in band_index(&sizes, b).into_iter().enumerate() {
            out.push((format!("BAND_{b}_DIM_{}_INDEX", names[k]), i.to_string()));
            if let Some(v) = values[k].as_ref().and_then(|v| v.get(i)) {
                out.push((format!("BAND_{b}_DIM_{}_VALUE", names[k]), v.to_string()));
                if let Some(u) = &units[k] {
                    out.push((format!("BAND_{b}_DIM_{}_UNIT", names[k]), u.clone()));
                }
            }
        }
    }
    out
}

/// The spatial axes `(x, y)` of an array: from `spatial:dimensions` in `attrs`, or from the
/// dimension names.
fn axes(a: &Array, attrs: &[&Value]) -> (usize, usize) {
    let nd = a.shape.len();
    // Its dimensions alone: without the CRS engine, which builds without it leave out.
    let geo = geozarr::<false>(attrs, |_, _| None);
    let by_name = |n: &str| a.dims.iter().position(|d| d == n);
    if let Some(d) = geo.dims.as_ref().and_then(|(y, x)| Some((by_name(x)?, by_name(y)?))) {
        return d;
    }
    let lower: Vec<String> = a.dims.iter().map(|d| d.to_ascii_lowercase()).collect();
    let find = |names: &[&str], default: usize| lower.iter().position(|d| names.contains(&d.as_str())).unwrap_or(default);
    (find(X_NAMES, nd - 1), find(Y_NAMES, nd - 2))
}

/// Redacts local Zarr store paths written as locations (such as `ftp://user:pw@h/a.zarr`) from
/// error messages while keeping any `ZARR:"store":/array` child suffix intact.
struct LocalRedaction {
    patterns: Vec<(String, String)>,
}

/// Applies a relative Zarr selector (such as `/../missing`) to an already-redacted base location
/// (such as `ftp://h/root.zarr`), returning the normalized redacted target (`ftp://h/missing`).
fn join_redacted_selector(shown: &str, selector: &str) -> String {
    let (origin, path_part) = if let Some(pos) = shown.find("://") {
        let host_end = shown[pos + 3..].find('/').map_or(shown.len(), |i| pos + 3 + i);
        (&shown[..host_end], &shown[host_end..])
    } else {
        ("", shown)
    };
    let mut segments: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
    for part in selector.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            p => segments.push(p),
        }
    }
    let rebuilt = if origin.is_empty() {
        if shown.starts_with('/') { format!("/{}", segments.join("/")) } else { segments.join("/") }
    } else if segments.is_empty() {
        origin.to_string()
    } else {
        format!("{origin}/{}", segments.join("/"))
    };
    crate::vfs::shown_local_path(&rebuilt).into_owned()
}

impl LocalRedaction {
    /// Builds a redactor for `base_node`, which corresponds to the user-supplied local `path`
    /// before any `ZARR:"store":/array` child `.join(array)` suffix. Returns `None` when `path`
    /// is shown verbatim.
    fn new(base_node: &Node, selected: Option<(&Node, &str)>, path: &Path) -> Option<Self> {
        let given = path.to_string_lossy();
        let shown = crate::vfs::shown_local_path(&given);
        if shown == given {
            return None;
        }
        let full = base_node.display();
        let (store, key) = base_node.store_and_key();
        // `full` matches `base_node.display()` and leaves any joined `/array` suffix intact.
        // Only include `store` or `key` when it can carry credentials or signed queries from `path`
        // so short non-secret names are not replaced across unrelated message text.
        let mut patterns: Vec<(String, String)> = Vec::new();
        let mut push_unique = |cand: &str, repl: &str, override_existing: bool| {
            if cand.is_empty() {
                return;
            }
            if let Some((_, existing)) = patterns.iter_mut().find(|(p, _)| p == cand) {
                if override_existing {
                    *existing = repl.to_string();
                }
            } else {
                patterns.push((cand.to_string(), repl.to_string()));
            }
        };
        let may_carry_credentials = |cand: &str| {
            crate::vfs::shown_local_path(cand) != cand
                || cand.contains("://")
                || cand.contains('@')
                || cand.contains('?')
                || cand.contains('#')
        };
        for cand in [full.as_str(), store, key, given.as_ref()] {
            if cand == full.as_str() || cand == given.as_ref() || (key.is_empty() && cand == store) || may_carry_credentials(cand) {
                push_unique(cand, &shown, false);
            }
        }
        // When a parent-relative selector (such as `../missing` or `..`) normalizes above
        // `base_node`, normalize against the original path before redacting query/userinfo so
        // diagnostics name the actual redacted target and override any base store mapping on
        // equal patterns, while keeping descendant `/array` suffixes intact for child selectors.
        if let Some((sel, selector)) = selected {
            let sel_full = sel.display();
            let is_descendant = sel_full == full || sel_full.strip_prefix(full.as_str()).is_some_and(|rest| rest.starts_with('/'));
            if !is_descendant {
                let sel_shown = join_redacted_selector(&given, selector);
                push_unique(&sel_full, &sel_shown, true);
                let (sel_store, sel_key) = sel.store_and_key();
                if may_carry_credentials(sel_key) {
                    push_unique(sel_key, &sel_shown, true);
                }
                if may_carry_credentials(sel_store) {
                    push_unique(sel_store, &shown, false);
                }
            }
        }
        patterns.sort_unstable_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Some(Self { patterns })
    }

    /// Replaces any matched pattern in a single left-to-right pass (longest match first) so text
    /// inserted by an earlier replacement is never re-matched.
    fn text(&self, m: &str) -> String {
        let mut out = String::with_capacity(m.len());
        let mut rest = m;
        while !rest.is_empty() {
            if let Some((pat, repl)) = self.patterns.iter().find(|(p, _)| rest.starts_with(p.as_str())) {
                out.push_str(repl);
                rest = &rest[pat.len()..];
            } else if let Some(ch) = rest.chars().next() {
                out.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
        out
    }

    /// [`LocalRedaction::text`] of an error's message.
    fn apply(&self, err: Error) -> Error {
        match err {
            Error::InvalidData(m) => Error::InvalidData(self.text(&m)),
            e => e,
        }
    }
}

fn redact_local_error(redaction: &Option<std::sync::Arc<LocalRedaction>>, err: Error) -> Error {
    match redaction {
        Some(r) => r.apply(err),
        None => err,
    }
}

/// Runs `f` (an open of a node of a local store), redacting the warnings it raises as its errors
/// are (see [`LocalRedaction`]), such as an overview level not used.
fn redacting_warnings<T>(redaction: &Option<std::sync::Arc<LocalRedaction>>, f: impl FnOnce() -> T) -> T {
    let Some(r) = redaction else { return f() };
    let (out, raised) = crate::warnings::capture(f);
    for w in raised {
        crate::warnings::warn(r.text(&w));
    }
    out
}

/// Reads a local Zarr store or array as a raster.
pub(crate) fn read(path: &Path) -> Result<RasterDataset> {
    let node = Node::directory(path)?;
    let redaction = LocalRedaction::new(&node, None, path).map(std::sync::Arc::new);
    redacting_warnings(&redaction, || read_node(&node, &[])).map_err(|e| redact_local_error(&redaction, e))
}

fn read_node(node: &Node, at: &[usize]) -> Result<RasterDataset> {
    let (mut header, mut source) = open_node(node, at, false)?;
    // What the array declares, before any chunk is read (see `crate::declared`).
    crate::declared::check_dataset(&header)?;
    let r = &header.raster;
    let bands: Vec<usize> = (1..=r.bands).collect();
    header.raster.data = crate::cog::WindowSource::read(&mut source, 0, crate::Window::full(r.cols, r.rows), &bands)?;
    Ok(header)
}

/// The store and node a dataset name designates: GDAL's `ZARR:"store"` and
/// `ZARR:"store":/path/to/array` names, a local directory, or a remote location (HTTP(S),
/// `s3://`, `gs://`, `az://` or GDAL's `/vsi` names) with a path component ending in `.zarr`
/// or `.icechunk`; or a branch, a tag or a commit of an Icechunk repository, as GDAL 3.14 names them:
/// `ICECHUNK:repository?tag=name`, whose arrays are `ZARR:"/vsiicechunk/{repository?tag=name}":/path`.
/// `None` when the name is none of these.
pub(crate) fn parse_name(name: &str) -> Option<(String, Option<String>)> {
    let t = name.trim();
    if super::has_prefix(t, "ICECHUNK:") {
        return Some((format!("{ICECHUNK_FILES}{}}}", &t[9..]), None));
    }
    if t.len() > 5 && t.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("ZARR:")) {
        let rest = &t[5..];
        if let Some(q) = rest.strip_prefix('"') {
            let (store, after) = q.split_once('"')?;
            let array = after.strip_prefix(':').map(str::to_string).filter(|a| !a.is_empty());
            return Some((store.to_string(), array));
        }
        if matches!(crate::vfs::Location::parse(rest), crate::vfs::Location::Local(p) if is_zarr(&p)) {
            return Some((rest.to_string(), None));
        }
        let (store, array) = crate::vfs::split_unquoted_zarr(rest);
        return Some((store.to_string(), array.filter(|a| !a.is_empty()).map(str::to_string)));
    }
    let loc = crate::vfs::Location::parse(t);
    match &loc {
        crate::vfs::Location::Local(p) => is_zarr(p).then(|| (t.to_string(), None)),
        crate::vfs::Location::Url(u) => {
            let path = u.split(['?', '#']).next().unwrap_or(u);
            crate::formats::names_zarr_store(path).then(|| (t.to_string(), None))
        }
        crate::vfs::Location::S3 { key, .. } => crate::formats::names_zarr_store(key).then(|| (t.to_string(), None)),
        crate::vfs::Location::Zip { .. } | crate::vfs::Location::Subfile { .. } => None,
    }
}

/// `name:3:0` as `name` and the positions `[3, 0]`.
fn split_positions(name: &str) -> (&str, Vec<usize>) {
    let (mut array, mut at) = (name, Vec::new());
    while let Some((rest, i)) = array.rsplit_once(':')
        && i.bytes().all(|b| b.is_ascii_digit())
        && let Ok(i) = i.parse()
    {
        array = rest;
        at.push(i);
    }
    at.reverse();
    (array, at)
}

/// The node `name` designates below `base`, its name, and the positions it is read at along the first of
/// the dimensions other than x and y: `/temperature:3:0`, as GDAL 3.13.3 names them (which needs one for
/// each of these dimensions; here the others are bands). An array whose own name ends so is found when
/// there is none by the name before it.
fn named_node<'a>(base: &Node, name: &'a str) -> (Node, &'a str, Vec<usize>) {
    let (array, at) = split_positions(name);
    let node = base.join(array);
    // Metadata that cannot be read, or is not fetched yet, is an error of the opening.
    if at.is_empty() || [".zarray", ".zgroup", "zarr.json"].iter().any(|file| !matches!(node.json(file), Ok(None))) {
        return (node, array, at);
    }
    (base.join(name), name, Vec::new())
}

/// [`named_node`] in a store whose objects the caller fetches: a Zarr store, or else an Icechunk
/// repository, looked for first when its name says so (as in [`Node::remote_named`]).
fn sparse_node(objects: &std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<(Node, Vec<usize>)> {
    let repository = || -> Result<Option<(Node, Vec<usize>)>> {
        Ok(Node::sparse_repository(objects.clone(), name)?.map(|root| {
            let (node, _, at) = named_node(&root, key.trim_matches('/'));
            (node, at)
        }))
    };
    let named = name.trim_end_matches('/').to_ascii_lowercase().ends_with(".icechunk");
    if named && let Some(found) = repository()? {
        return Ok(found);
    }
    match sparse_zarr_node(objects, name, key) {
        Err(e) if !named && !objects.has_missing() => repository()?.ok_or(e),
        found => found,
    }
}

fn sparse_zarr_node(objects: &std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<(Node, Vec<usize>)> {
    let key = key.trim_matches('/');
    let array = split_positions(key).0;
    let node = if array == key {
        Node::sparse(objects.clone(), name, key)?
    } else if let Some(node) = Node::sparse_opt(objects.clone(), name, array)? {
        node
    } else {
        Node::sparse(objects.clone(), name, key)?
    };
    let (node, _, at) = named_node(&node.join("/"), key);
    Ok((node, at))
}

/// Opens the node a dataset name designates (see [`parse_name`]) and the positions it is read at, returning
/// a redactor for local stores written as locations so open and lazy chunk-read errors do not leak
/// credentials.
fn open_name(store: &str, array: Option<&str>) -> Result<(Node, Vec<usize>, Option<std::sync::Arc<LocalRedaction>>)> {
    let loc = crate::vfs::Location::parse(store);
    let (base, local_path) = match &loc {
        _ if store.starts_with(ICECHUNK_FILES) => {
            let repository = store[ICECHUNK_FILES.len()..].strip_suffix('}');
            (Node::repository(repository.ok_or_else(|| bad("no '}' ends the name of the Icechunk repository"))?)?, None)
        }
        crate::vfs::Location::Local(p) => {
            if !is_zarr(p) {
                return Err(bad(format!("{} is not a Zarr store", crate::vfs::shown_path(p))));
            }
            (Node::directory(p)?, Some(p.as_path()))
        }
        // Named as given (`az://`, `s3://`...), so that its subdatasets' names open the same way.
        #[cfg(remote)]
        crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. } => (Node::remote_named(&loc, store)?, None),
        _ => return Err(Error::Unsupported(format!("Zarr stores at '{}' are not supported", crate::vfs::shown_local_path(store)))),
    };
    Ok(match array {
        Some(a) => {
            let (selected, a, at) = named_node(&base, a.trim_start_matches('/'));
            let redaction = local_path.and_then(|p| LocalRedaction::new(&base, Some((&selected, a)), p)).map(std::sync::Arc::new);
            (selected, at, redaction)
        }
        None => {
            let redaction = local_path.and_then(|p| LocalRedaction::new(&base, None, p)).map(std::sync::Arc::new);
            (base, Vec::new(), redaction)
        }
    })
}

/// Opens a Zarr store, group or array read by window, chunks read when a window needs them:
/// local, remote (read in place), or named as GDAL names them. `None` when `name` is not a Zarr
/// dataset name.
pub(crate) fn open_lazy(name: &str) -> Option<Result<crate::LazyRaster>> {
    let (store, array) = parse_name(name)?;
    // A local store is found by its layout whatever its name: read only if Zarr is allowed.
    Some(super::check_recognised(RasterDriver::Zarr, name).and_then(|()| open_name(&store, array.as_deref())).and_then(
        |(node, at, redaction)| {
            let (header, mut source) =
                redacting_warnings(&redaction, || open_node(&node, &at, true)).map_err(|e| redact_local_error(&redaction, e))?;
            source.redaction = redaction;
            Ok(crate::LazyRaster::from_source(header, Box::new(source)))
        },
    ))
}

/// Opens an array (or the single array of a group) of a store whose objects the caller fetches,
/// read by window: see [`crate::LazyRaster::from_zarr_objects`].
pub(crate) fn open_objects(objects: std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<crate::LazyRaster> {
    let (node, at) = sparse_node(&objects, name, key)?;
    let (header, source) = open_node(&node, &at, true)?;
    if objects.has_missing() {
        return Err(bad("Zarr opening requires objects not fetched yet"));
    }
    Ok(crate::LazyRaster::from_source(header, Box::new(source)))
}

/// Reads a Zarr dataset whole, local or remote (see [`open_lazy`]). `None` when `name` is not a
/// Zarr dataset name.
pub(crate) fn open_named(name: &str) -> Option<Result<RasterDataset>> {
    let (store, array) = parse_name(name)?;
    Some(super::check_recognised(RasterDriver::Zarr, name).and_then(|()| open_name(&store, array.as_deref())).and_then(
        |(node, at, redaction)| redacting_warnings(&redaction, || read_node(&node, &at)).map_err(|e| redact_local_error(&redaction, e)),
    ))
}

/// The CRS of a GDAL `_CRS` attribute: its stored WKT, then its URL or PROJJSON identifier.
/// Without the CRS engine (`ENGINE` false), only the EPSG code of its URL or identifier.
fn crs_attribute<const ENGINE: bool>(v: &Value) -> Option<CrsInfo> {
    if ENGINE && let Some(crs) = v["wkt"].as_str().and_then(common::crs_from_text) {
        return Some(crs);
    }
    let info = |code: u32| if ENGINE { crate::raster::CrsInfo::from_epsg(code) } else { epsg_only(code) };
    if let Some(code) = v["url"].as_str().and_then(epsg_code) {
        return Some(info(code));
    }
    if v["projjson"]["id"]["authority"].as_str() == Some("EPSG")
        && let Some(code) = v["projjson"]["id"]["code"].as_u64()
    {
        return Some(info(u32::try_from(code).ok()?));
    }
    None
}

/// A CRS known by its EPSG code alone, without its WKT.
fn epsg_only(code: u32) -> CrsInfo {
    CrsInfo { epsg: Some(code), wkt: None, proj4: None }
}

/// The EPSG code of an authority code such as `EPSG:32631`.
fn epsg_code(s: &str) -> Option<u32> {
    if let Some((scheme, path)) = s.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let mut parts = path.split('/');
        if !parts.next()?.eq_ignore_ascii_case("www.opengis.net")
            || parts.next()? != "def"
            || parts.next()? != "crs"
            || !parts.next()?.eq_ignore_ascii_case("EPSG")
        {
            return None;
        }
        let _version = parts.next()?;
        let code = parts.next()?.parse().ok()?;
        return parts.next().is_none().then_some(code);
    }
    let (authority, code) = s.rsplit_once(':')?;
    let authority = match authority.rsplit_once(':') {
        Some((prefix, _version)) => {
            let (namespace, authority) = prefix.rsplit_once(':')?;
            if !namespace.eq_ignore_ascii_case("urn:ogc:def:crs") {
                return None;
            }
            authority
        }
        None => authority,
    };
    authority.eq_ignore_ascii_case("EPSG").then(|| code.parse().ok()).flatten()
}

/// A Zarr array of a store whose objects the caller fetches ([`crate::sparse::SparseObjects`]),
/// read by window straight from its chunks: [`crate::LazyRaster::from_zarr_objects`] without the
/// `LazyRaster` around it, for builds that keep nothing but Zarr reading (terrio-js/zarr). Opening
/// and reads fail until the objects they need are fetched, and are then run again.
pub struct ZarrArray {
    header: RasterDataset,
    source: ZarrSource,
}

impl ZarrArray {
    /// Opens the array `key` (or the single array of a group, with consolidated metadata) of a
    /// store named `name` in messages, its CRS resolved as [`crate::LazyRaster::from_zarr_objects`]
    /// resolves it.
    ///
    /// # Examples
    ///
    /// Fetch whole objects from an unsharded local store; an HTTP caller can fetch the
    /// same requested keys through its own transport.
    ///
    /// ```no_run
    /// use std::{path::Path, sync::Arc};
    /// use terrio::{ZarrArray, Window};
    /// use terrio::sparse::{ObjectRange, SparseObjects};
    ///
    /// let objects = Arc::new(SparseObjects::new());
    /// let _pixels = loop {
    ///     let result = (|| {
    ///         let mut array = ZarrArray::open_objects(objects.clone(), "store.zarr", "a")?;
    ///         array.read(Window::new(0, 0, 1, 1), &[1])
    ///     })();
    ///     if !objects.has_missing() {
    ///         break result?;
    ///     }
    ///     for (key, range) in objects.missing() {
    ///         if range != ObjectRange::Whole {
    ///             return Err(std::io::Error::other("example expects an unsharded array").into());
    ///         }
    ///         let data = match std::fs::read(Path::new("store.zarr").join(&key)) {
    ///             Ok(bytes) => Some(bytes),
    ///             Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
    ///             Err(error) => return Err(error.into()),
    ///         };
    ///         objects.insert(&key, range, data);
    ///     }
    /// };
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn open_objects(objects: std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Self> {
        Self::open::<true>(objects, name, key)
    }

    /// [`ZarrArray::open_objects`], the CRS reduced to the EPSG code the store names (`proj:code`,
    /// `proj:epsg`, a PROJJSON identifier, the URL or identifier of GDAL's `_CRS`): no WKT is read
    /// or made, so builds that call only this leave terrio's CRS engine out. A CF grid mapping is
    /// read only for its `GeoTransform`, when the array has none; GDAL's `pam.aux.xml` sidecar is
    /// not read. [`ZarrArray::attributes`] has the array's own.
    ///
    /// # Examples
    ///
    /// Fetch whole objects from an unsharded local store; an HTTP caller can fetch the
    /// same requested keys through its own transport.
    ///
    /// ```no_run
    /// use std::{path::Path, sync::Arc};
    /// use terrio::{ZarrArray, Window};
    /// use terrio::sparse::{ObjectRange, SparseObjects};
    ///
    /// let objects = Arc::new(SparseObjects::new());
    /// let _pixels = loop {
    ///     let result = (|| {
    ///         let mut array = ZarrArray::open_objects_epsg_only(objects.clone(), "store.zarr", "a")?;
    ///         array.read(Window::new(0, 0, 1, 1), &[1])
    ///     })();
    ///     if !objects.has_missing() {
    ///         break result?;
    ///     }
    ///     for (key, range) in objects.missing() {
    ///         if range != ObjectRange::Whole {
    ///             return Err(std::io::Error::other("example expects an unsharded array").into());
    ///         }
    ///         let data = match std::fs::read(Path::new("store.zarr").join(&key)) {
    ///             Ok(bytes) => Some(bytes),
    ///             Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
    ///             Err(error) => return Err(error.into()),
    ///         };
    ///         objects.insert(&key, range, data);
    ///     }
    /// };
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn open_objects_epsg_only(objects: std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Self> {
        Self::open::<false>(objects, name, key)
    }

    fn open<const ENGINE: bool>(objects: std::sync::Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Self> {
        crate::formats::check_driver_allowed("Zarr", "a Zarr store", crate::formats::Kind::Raster)?;
        let (node, at) = sparse_node(&objects, name, key)?;
        let (header, source) = open_node_with::<ENGINE>(&node, &at, false)?;
        if objects.has_missing() {
            return Err(bad("Zarr opening requires objects not fetched yet"));
        }
        Ok(Self { header, source })
    }

    /// The array as a raster, without pixels: its size, bands, type, nodata, georeferencing, CRS
    /// and metadata.
    pub fn header(&self) -> &RasterDataset {
        &self.header
    }

    /// The array's attributes, as JSON.
    pub fn attributes(&self) -> String {
        let attrs = &self.source.levels[0].array.attrs;
        if attrs.is_object() { attrs.to_string() } else { "{}".into() }
    }

    /// The name and size of each dimension of the array, in the array's own order, those read at one
    /// position included. The name is empty when the store gives none.
    pub fn dimensions(&self) -> Vec<(&str, usize)> {
        let a = &self.source.levels[0].array;
        a.shape.iter().enumerate().map(|(d, &size)| (a.dims.get(d).map_or("", String::as_str), size)).collect()
    }

    /// The coordinates of the dimension `name`: the values of the array of this name and this one
    /// dimension, in the group of the array or else the nearest above, and its attributes as JSON. They
    /// are as stored: dates are numbers, whose `units` and `calendar` are attributes, and integers past
    /// 2^53 are rounded. `None` when the store has no such array, or the nearest has another size; an error
    /// when it cannot be read (text).
    pub fn coordinates(&self, name: &str) -> Result<Option<(Vec<f64>, String)>> {
        let Some((_, size)) = self.dimensions().into_iter().find(|(n, _)| *n == name && !n.is_empty()) else {
            return Err(Error::InvalidArgument(format!("Zarr: the array has no dimension '{name}'")));
        };
        let mut group = self.source.levels[0].array.node.parent();
        while let Some(g) = group {
            if let Some(a) = read_array_opt(&g.join(name))? {
                if a.shape != [size] {
                    return Ok(None);
                }
                let attrs = if a.attrs.is_object() { a.attrs.to_string() } else { "{}".into() };
                return Ok(Some((try_read_all_f64(&a, big_chunks_allowed())?, attrs)));
            }
            group = g.parent();
        }
        Ok(None)
    }

    /// Reads a window of some bands (numbered from 1, all for none), band after band. A window
    /// outside the array, a band it does not have, or an output larger than the process can hold
    /// is an error, as for [`crate::LazyRaster::read_window`].
    pub fn read(&mut self, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(None, window, bands)
    }

    /// The size (width, height) of the lower-resolution levels of the array's multiscales layout,
    /// largest first, as [`crate::LazyRaster::overviews`] gives them.
    pub fn overviews(&self) -> Vec<(usize, usize)> {
        crate::cog::WindowSource::overviews(&self.source)
    }

    /// [`ZarrArray::read`] of the overview `overview` (from 0, in the order of
    /// [`ZarrArray::overviews`]), the window in its pixels.
    pub fn read_overview(&mut self, overview: usize, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        self.read_level(Some(overview), window, bands)
    }

    fn read_level(&mut self, overview: Option<usize>, window: crate::Window, bands: &[usize]) -> Result<RasterData> {
        let level = match overview {
            None => 0,
            Some(i) => i
                .checked_add(1)
                .filter(|&l| l < self.source.levels.len())
                .ok_or_else(|| Error::InvalidArgument(format!("Zarr: the array has no overview {i}")))?,
        };
        let (cols, rows) = self.source.levels[level].size();
        let r = &self.header.raster;
        window.check(cols, rows)?;
        let bands = crate::cog::read_bands(bands, r.bands)?;
        crate::dataset::fallible::check_raster_buffer("a window", window.width, window.height, bands.len(), r.data_type)?;
        crate::cog::WindowSource::read(&mut self.source, level, window, &bands)
    }
}

/// The Zarr versions terrio writes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Version {
    V2,
    V3,
}

/// A compressor terrio writes: the codec and its level, its metadata, and its Blosc parameters.
type Compressor = (Option<(Codec, u32)>, Value, Option<encode::Blosc>);

/// The compressor `name` (GDAL's `COMPRESS`) at the level of the creation options `co`'s
/// `ZLIB_LEVEL` (1 to 9, default 6), `GZIP_LEVEL` (1 to 9, default 6) or `ZSTD_LEVEL` (1 to 22,
/// default 1). Every level given is checked (GDAL 3.13.3 fails only for the codec it compresses
/// with), and the levels of other codecs are not used.
fn compressor(name: Option<&str>, co: &[(String, String)], version: Version) -> Result<Compressor> {
    let level = |key: &str, max: u32, default: u32| match co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
        None => Ok(default),
        Some((_, v)) => v
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|l| (1..=max).contains(l))
            .ok_or_else(|| Error::InvalidArgument(format!("invalid {key} '{v}' (1 to {max})"))),
    };
    let (zlib, gzip, zstd) = (level("ZLIB_LEVEL", 9, 6)?, level("GZIP_LEVEL", 9, 6)?, level("ZSTD_LEVEL", 22, 1)?);
    // Blosc and LZ4 and their options, after the levels above are checked: they are, whatever the codec.
    if let Some(c) = encode::compressor(name, co, version)? {
        return Ok(c);
    }
    let v3 = version == Version::V3;
    let (codec, meta) = match name.map(str::to_ascii_uppercase).as_deref() {
        None | Some("NONE") => (None, Value::Null),
        Some("ZLIB") | Some("DEFLATE") if !v3 => (Some((Codec::Zlib, zlib)), json!({"id": "zlib", "level": zlib})),
        Some("GZIP") if v3 => (Some((Codec::Gzip, gzip)), json!({"name": "gzip", "configuration": {"level": gzip}})),
        Some("GZIP") => (Some((Codec::Gzip, gzip)), json!({"id": "gzip", "level": gzip})),
        Some("ZSTD") if v3 => (Some((Codec::Zstd, zstd)), json!({"name": "zstd", "configuration": {"level": zstd, "checksum": false}})),
        Some("ZSTD") => (Some((Codec::Zstd, zstd)), json!({"id": "zstd", "level": zstd})),
        Some(other) => {
            let names = if v3 { "NONE, GZIP, ZSTD, BLOSC" } else { "NONE, ZLIB, GZIP, ZSTD, LZ4, BLOSC" };
            return Err(Error::InvalidArgument(format!("Zarr compression '{other}' is not supported ({names})")));
        }
    };
    Ok((codec, meta, None))
}

/// `data`, elements of `typesize` bytes, compressed by `codec` at its level (Zstandard above level 4
/// needs the `libzstd` feature; without it, `zrip` writes level 4) or, for Blosc, by `blosc`.
fn compress(codec: &Option<(Codec, u32)>, blosc: &Option<encode::Blosc>, data: Vec<u8>, typesize: usize) -> Result<Vec<u8>> {
    if let Some(b) = blosc {
        return b.compress(&data, typesize);
    }
    use crate::deflate_compress::{Level, zlib_compress};
    // ZLIB and GZIP levels are checked to be 1 to 9 ([`compressor`]).
    let deflate = |level: u32| Level::new(level).map(|l| zlib_compress(&data, l)).ok_or_else(|| bad(format!("Deflate level {level}")));
    Ok(match *codec {
        Some((Codec::Zlib, level)) => deflate(level)?,
        Some((Codec::Gzip, level)) => {
            // The zlib stream's Deflate data, in a gzip member (RFC 1952): a header without a
            // name or time, then the CRC-32 and the size of the data.
            let z = deflate(level)?;
            let mut crc = flate2::Crc::new();
            crc.update(&data);
            let mut out = Vec::with_capacity(z.len() + 12);
            out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
            out.extend_from_slice(&z[2..z.len() - 4]);
            out.extend_from_slice(&crc.sum().to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out
        }
        Some((Codec::Zstd, level)) => crate::zstandard::compress(&data, level as i32).map_err(|e| bad(format!("zstd: {e}")))?,
        // numcodecs' LZ4: the size of the data (u32, little-endian), then an LZ4 block. The acceleration
        // is recorded; the encoder has one speed.
        Some((Codec::Lz4, _)) => lz4_flex::block::compress_prepend_size(&data),
        _ => data,
    })
}

fn dtype_v2(t: DataType) -> &'static str {
    match t {
        DataType::U8 => "|u1",
        DataType::I8 => "|i1",
        DataType::U16 => "<u2",
        DataType::I16 => "<i2",
        DataType::U32 => "<u4",
        DataType::I32 => "<i4",
        DataType::U64 => "<u8",
        DataType::I64 => "<i8",
        DataType::F32 => "<f4",
        DataType::F64 => "<f8",
    }
}

fn fill_json(v: Option<f64>) -> Value {
    match v {
        None => Value::Null,
        Some(x) if x.is_nan() => json!("NaN"),
        Some(x) if x == f64::INFINITY => json!("Infinity"),
        Some(x) if x == f64::NEG_INFINITY => json!("-Infinity"),
        Some(x) if x.fract() == 0.0 && x.abs() < 9.0e15 => json!(x as i64),
        // An int64 null marker: exact as a float, but a JSON integer for an integer array.
        Some(x) if x == i64::MIN as f64 => json!(i64::MIN),
        Some(x) => json!(x),
    }
}

fn fill_json_exact(v: Option<f64>, integer: Option<i128>, data_type: DataType) -> Value {
    if let Some(exact) = crate::dataset::exact_nodata(integer, v) {
        match data_type {
            DataType::I64 => {
                if let Ok(i) = i64::try_from(exact) {
                    return json!(i);
                }
            }
            DataType::U64 => {
                if let Ok(u) = u64::try_from(exact) {
                    return json!(u);
                }
            }
            _ => {}
        }
    }
    fill_json(v)
}

/// An array to write.
struct NewArray<'a> {
    shape: &'a [usize],
    chunks: &'a [usize],
    data_type: DataType,
    /// The samples, row-major.
    data: Samples<'a>,
    fill: Option<f64>,
    dims: Value,
    attrs: Value,
    /// Zarr v3 only: the shape of the shards holding the `chunks`, each a multiple of them (`None`:
    /// one object per chunk).
    shard: Option<&'a [usize]>,
}

/// Copies into a chunk (of the chunk grid index `idx`) the rows, runs along the last dimension,
/// of an array of at least one dimension that lie inside the array.
fn copy_rows(a: &NewArray, idx: &[usize], chunk: &mut [u8]) {
    let (size, nd) = (a.data_type.size_bytes(), a.shape.len());
    let chunk_len: usize = a.chunks.iter().product();
    let last = nd - 1;
    let row_len = a.chunks[last];
    let x0 = idx[last] * a.chunks[last];
    let n = row_len.min(a.shape[last].saturating_sub(x0));
    if n == 0 {
        return;
    }
    let mut cidx = vec![0usize; nd];
    for row in 0..chunk_len / row_len.max(1) {
        let mut flat = 0usize;
        let mut inside = true;
        for d in 0..last {
            let g = idx[d] * a.chunks[d] + cidx[d];
            if g >= a.shape[d] {
                inside = false;
                break;
            }
            flat = flat * a.shape[d] + g;
        }
        if inside {
            put_le(a.data, size, flat * a.shape[last] + x0, &mut chunk[row * row_len * size..][..n * size]);
        }
        for d in (0..last).rev() {
            cidx[d] += 1;
            if cidx[d] < a.chunks[d] {
                break;
            }
            cidx[d] = 0;
        }
    }
}

/// The samples of an array to write.
#[derive(Clone, Copy)]
enum Samples<'a> {
    /// Little-endian bytes.
    Le(&'a [u8]),
    /// A raster's samples, written without an encoded copy of the whole raster.
    Typed(&'a RasterData),
    /// No samples: the array's chunks are written later, by a [`ZarrWriter`].
    Absent,
}

/// Writes the samples of `data` from sample `start` into `dst`, little-endian, `size` bytes each:
/// as many as `dst` holds.
fn put_le(data: Samples, size: usize, start: usize, dst: &mut [u8]) {
    let data = match data {
        Samples::Le(b) => return dst.copy_from_slice(&b[start * size..][..dst.len()]),
        Samples::Typed(t) => t,
        Samples::Absent => unreachable!("an array without samples has no chunk to fill"),
    };
    macro_rules! put {
        ($($v:ident),*) => {
            match data {
                $(RasterData::$v(v) => {
                    dst.chunks_exact_mut(size).zip(&v[start..]).for_each(|(d, x)| d.copy_from_slice(&x.to_le_bytes()));
                })*
            }
        };
    }
    put!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64)
}

/// The most bytes that the chunks written in parallel at once hold, with their compressed copies.
const CHUNK_BATCH_BYTES: usize = 1 << 30;

/// How many chunks that each hold `peak_bytes` while they are written (the chunk and what its
/// compression holds) are written in parallel at once: all that [`CHUNK_BATCH_BYTES`] holds, or
/// when the process can use less (`usable`, [`usable_memory`]; `None`: unknown), half of what it
/// can use beyond the `block_bytes` of samples being written, which are held besides the chunks,
/// and at least one.
///
/// [`usable_memory`]: crate::dataset::fallible::usable_memory
fn chunks_in_flight(peak_bytes: usize, block_bytes: usize, usable: Option<u64>) -> usize {
    let held = usable.map_or(CHUNK_BATCH_BYTES, |m| {
        usize::try_from(m.saturating_sub(block_bytes as u64) / 2).unwrap_or(usize::MAX).min(CHUNK_BATCH_BYTES)
    });
    (held / peak_bytes.max(1)).max(1)
}

/// Writes the chunks of `a` (the whole array, or a block of it that starts at the chunk `origin` of
/// the grid of the array it belongs to, and ends on a chunk boundary or at the array's edge).
#[allow(dead_code)]
fn write_chunks(dir: &Destination, a: &NewArray, compressor: &Compressor, version: Version, origin: &[usize]) -> Result<()> {
    write_chunks_with_fill(dir, a, None, compressor, version, origin)
}

fn write_chunks_with_fill(
    dir: &Destination,
    a: &NewArray,
    integer_fill: Option<i128>,
    compressor: &Compressor,
    version: Version,
    origin: &[usize],
) -> Result<()> {
    let (codec, _, blosc) = compressor;
    let (size, nd) = (a.data_type.size_bytes(), a.shape.len());
    let grid: Vec<usize> = a.shape.iter().zip(a.chunks).map(|(s, c)| s.div_ceil(*c)).collect();
    let chunk_len: usize = a.chunks.iter().product();
    // The fill value readers give a chunk that is not written: the nodata value, or in v3 (where
    // one is always given) NaN for floats and 0 for integers; v2 without nodata has none.
    let (fill_value, fill_integer) = match (a.fill, version) {
        (Some(f), _) => (Some(f), integer_fill),
        (None, Version::V3) => (Some(v3_fill(a)), None),
        (None, Version::V2) => (None, None),
    };
    let fill = if fill_value.is_some() { encode_fill_le(a.data_type, fill_value, fill_integer) } else { vec![0u8; size] };
    // A raster's chunk that holds only the fill value is not written (as terrazarr leaves it out);
    // a scalar's one chunk is always written.
    let skips_fill = fill_value.is_some() && nd > 0 && matches!(a.data, Samples::Typed(_));
    // Chunks are built, compressed and written in parallel, in batches that hold at most
    // [`CHUNK_BATCH_BYTES`] of chunks and their compressed copies at once (a `BLOCKSIZE` makes chunks
    // of up to 1 GiB), fewer in a process with little memory ([`chunks_in_flight`]): one batch is
    // all the chunks, except for large ones.
    let total = grid.iter().product::<usize>();
    let chunk_bytes = chunk_len * size;
    // A chunk, and its compressed copy (Blosc: its buffer, a block and a stream).
    let peak = chunk_bytes.saturating_add(blosc.as_ref().map_or(chunk_bytes, |b| b.peak_bytes(chunk_bytes, size)));
    let batch = chunks_in_flight(peak, a.shape.iter().product::<usize>().saturating_mul(size), crate::dataset::fallible::usable_memory());
    // The chunk of the chunk grid index `idx`.
    let build_chunk = |idx: &[usize]| -> Result<Vec<u8>> {
        // Fallibly: a `BLOCKSIZE` allows chunks of up to 1 GiB, which the machine may not hold.
        let mut chunk = crate::dataset::fallible::filled(chunk_len * size, 0u8, "a Zarr chunk")?;
        // Only a chunk past the array's edge keeps samples of its fill value.
        let partial = (0..nd).any(|d| (idx[d] + 1) * a.chunks[d] > a.shape[d]);
        if (a.fill.is_some() || skips_fill) && partial {
            for c in chunk.chunks_mut(size) {
                c.copy_from_slice(&fill);
            }
        }
        if nd == 0 {
            // A scalar (0-dimensional) array: its one value.
            put_le(a.data, size, 0, &mut chunk);
        } else {
            copy_rows(a, idx, &mut chunk);
        }
        Ok(chunk)
    };
    // The file of the chunk of the grid index `idx`, in the grid of the array the block belongs to.
    let chunk_file = |idx: &[usize]| -> Result<Destination> {
        let names: Vec<String> = idx.iter().zip(origin).map(|(i, o)| (i + o).to_string()).collect();
        dir.join(&match version {
            // A scalar's one chunk is `0` (v2) or `c` (v3).
            Version::V2 if nd == 0 => "0".to_string(),
            Version::V2 => names.join("."),
            Version::V3 if nd == 0 => "c".to_string(),
            Version::V3 => format!("c/{}", names.join("/")),
        })
    };
    match a.shard {
        Some(shard) => {
            // An inner chunk all of the fill value of the array's metadata is left out, as zarr-python
            // leaves out empty chunks: with no fill value, each type's default fill, NaN for floats
            // and 0 for integers.
            let empty = match a.fill {
                Some(_) => fill.clone(),
                None => encode_fill_le(a.data_type, Some(v3_fill(a)), None),
            };
            let encode = |idx: &[usize]| -> Result<Option<Vec<u8>>> {
                let chunk = build_chunk(idx)?;
                if chunk.chunks_exact(size).all(|c| c == empty.as_slice()) {
                    return Ok(None);
                }
                compress(codec, blosc, chunk, size).map(Some)
            };
            // The block's shards, whole shards of the array (see [`ZarrWriter::write_block`]): the grid
            // index of its first in the array's grid of shards.
            let shard_origin: Vec<usize> = (0..nd).map(|d| origin[d] * a.chunks[d] / shard[d]).collect();
            let shard_path = |idx: &[usize]| -> Result<Destination> {
                let names: Vec<String> = idx.iter().zip(&shard_origin).map(|(i, o)| (i + o).to_string()).collect();
                dir.join(&format!("c/{}", names.join("/")))
            };
            write_shards(a.chunks, shard, &grid, batch, encode, shard_path)?;
        }
        None => {
            let write_chunk = |k: usize| -> Result<()> {
                let idx = grid_index(k, &grid);
                let (chunk, file) = (build_chunk(&idx)?, chunk_file(&idx)?);
                if skips_fill && chunk.chunks_exact(size).all(|v| v == fill.as_slice()) {
                    // A block written again ([`ZarrWriter::write_block`]) may have written the chunk before.
                    return file.remove_file();
                }
                if version == Version::V3 {
                    file.create_parent()?;
                }
                file.write(compress(codec, blosc, chunk, size)?)
            };
            // Uploads wait on the server, not on the cores.
            if dir.is_remote() {
                return each(true, total, batch.min(REMOTE_AT_ONCE), write_chunk);
            }
            for start in (0..total).step_by(batch) {
                let results = crate::par::map_range_coarse(batch.min(total - start), |i| write_chunk(start + i));
                results.into_iter().collect::<Result<Vec<()>>>()?;
            }
        }
    }
    Ok(())
}

/// The `n` rows of `bands` bands of `w` samples that `parts` hold in turn (each the rows taken, the part, and
/// the part's number of rows, every band after band), band after band.
fn band_rows(data_type: DataType, bands: usize, w: usize, n: usize, parts: &[(std::ops::Range<usize>, &RasterData, usize)]) -> RasterData {
    let mut out = RasterData::new_filled(data_type, bands * n * w, 0.0);
    macro_rules! join {
        ($($v:ident),*) => {
            match &mut out {
                $(RasterData::$v(out) => {
                    let mut row = 0;
                    for (taken, part, m) in parts {
                        let RasterData::$v(part) = part else { unreachable!("the parts are of the level's type") };
                        for b in 0..bands {
                            out[(b * n + row) * w..][..taken.len() * w].copy_from_slice(&part[(b * m + taken.start) * w..][..taken.len() * w]);
                        }
                        row += taken.len();
                    }
                })*
            }
        };
    }
    join!(U8, I8, U16, I16, U32, I32, U64, I64, F32, F64);
    out
}

/// The fill value a Zarr v3 array records, which v3 requires: the array's own, or, as GDAL 3.13.3
/// writes it, NaN for floats and 0 for integers. A sharded write leaves out the chunks all of it.
fn v3_fill(a: &NewArray) -> f64 {
    a.fill.unwrap_or(if matches!(a.data_type, DataType::F32 | DataType::F64) { f64::NAN } else { 0.0 })
}

/// Writes one array (metadata and chunks), returning its metadata documents by file name.
fn write_array(dir: &Destination, a: &NewArray, compressor: &Compressor, version: Version) -> Result<Vec<(String, Value)>> {
    write_array_with_fill(dir, a, None, compressor, version)
}

fn write_array_with_fill(
    dir: &Destination,
    a: &NewArray,
    integer_fill: Option<i128>,
    compressor: &Compressor,
    version: Version,
) -> Result<Vec<(String, Value)>> {
    debug_assert!(a.shard.is_none() || version == Version::V3, "Zarr v2 has no shards");
    dir.create_dir()?;
    let (_, compressor_meta, blosc) = compressor;
    let size = a.data_type.size_bytes();
    if !matches!(a.data, Samples::Absent) {
        write_chunks_with_fill(dir, a, integer_fill, compressor, version, &vec![0; a.shape.len()])?;
    }
    let docs = match version {
        Version::V2 => {
            let zarray = json!({
                "chunks": a.chunks,
                "compressor": compressor_meta,
                "dtype": dtype_v2(a.data_type),
                "fill_value": fill_json_exact(a.fill, integer_fill, a.data_type),
                "filters": null,
                "order": "C",
                "shape": a.shape,
                "zarr_format": 2,
            });
            let mut attrs = a.attrs.clone();
            attrs["_ARRAY_DIMENSIONS"] = a.dims.clone();
            vec![(".zarray".to_string(), zarray), (".zattrs".to_string(), attrs)]
        }
        Version::V3 => {
            let mut codecs = vec![json!({"name": "bytes", "configuration": {"endian": "little"}})];
            if let Some(b) = blosc {
                codecs.push(b.meta_v3(Some(size)));
            } else if !compressor_meta.is_null() {
                codecs.push(compressor_meta.clone());
            }
            // Sharded: the chunk grid is of shards, whose codec holds the chunks' codecs and an index
            // at the end, with a CRC32C checksum (as zarr-python writes it).
            let mut chunk_shape = a.chunks;
            if let Some(shard) = a.shard {
                codecs = vec![json!({
                    "name": "sharding_indexed",
                    "configuration": {
                        "chunk_shape": a.chunks,
                        "codecs": codecs,
                        "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}],
                        "index_location": "end",
                    },
                })];
                chunk_shape = shard;
            }
            let fill = fill_json_exact(Some(v3_fill(a)), a.fill.and(integer_fill), a.data_type);
            let meta = json!({
                "zarr_format": 3,
                "node_type": "array",
                "shape": a.shape,
                "data_type": a.data_type.as_str(),
                "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": chunk_shape}},
                "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
                "fill_value": fill,
                "codecs": codecs,
                "attributes": a.attrs,
                "dimension_names": a.dims,
            });
            vec![("zarr.json".to_string(), meta)]
        }
    };
    for (name, doc) in &docs {
        dir.join(name)?.write_document(doc)?;
    }
    Ok(docs)
}

/// The index along each dimension (C order) of the `k`-th cell of a grid of `grid` cells.
fn grid_index(k: usize, grid: &[usize]) -> Vec<usize> {
    let mut idx = vec![0usize; grid.len()];
    let mut rest = k;
    for d in (0..grid.len()).rev() {
        idx[d] = rest % grid[d];
        rest /= grid[d];
    }
    idx
}

/// Writes the shards (of shape `shard`, a multiple of `chunks`) of an array of `grid` chunks: each
/// file holds its inner chunks encoded by `encode_chunk` (`None`: absent, as is one past the array's
/// edge), one after another in C order, then the index of their `(offset, length)` (`u64`,
/// little-endian; absent: both `u64::MAX`) and its CRC32C. A shard with none of its chunks is not
/// written. Chunks are encoded in parallel, `batch` at once, in the order of the shards, and a
/// shard is written as soon as its chunks are: a batch and a shard are held at once, the shard as
/// an entry for each of its chunks, so that many small chunks in a large shard (1-pixel chunks in a
/// 4096 x 4096 shard: 16.7 million) cost their entries as well as their bytes. `grid` is the chunk
/// grid of what is written (a whole array, or a block of whole shards), and `path` gives the file
/// of each of its shards from the shard's index within it (the block's shard origin added by the
/// caller). In an object store, shards are encoded and sent several at once, as many as a batch holds.
fn write_shards<E, F>(chunks: &[usize], shard: &[usize], grid: &[usize], batch: usize, encode_chunk: E, path: F) -> Result<()>
where
    E: Fn(&[usize]) -> Result<Option<Vec<u8>>> + Sync,
    F: Fn(&[usize]) -> Result<Destination> + Sync,
{
    let per: Vec<usize> = shard.iter().zip(chunks).map(|(s, c)| s / c).collect();
    let shards: Vec<usize> = grid.iter().zip(&per).map(|(g, p)| g.div_ceil(*p)).collect();
    let (inner, total) = (per.iter().product::<usize>(), shards.iter().product::<usize>());
    let chunk_of = |k: usize| -> Vec<usize> {
        let (s, i) = (grid_index(k / inner, &shards), grid_index(k % inner, &per));
        (0..grid.len()).map(|d| s[d] * per[d] + i[d]).collect()
    };
    let encode_at = |k: usize| -> Result<Option<Vec<u8>>> {
        let idx = chunk_of(k);
        if idx.iter().zip(grid).any(|(i, g)| i >= g) { Ok(None) } else { encode_chunk(&idx) }
    };
    // `held` is left empty: its chunks are not held beside their shard while that is sent.
    let write_shard = |s: usize, held: &mut Vec<Option<Vec<u8>>>| -> Result<()> {
        let file = path(&grid_index(s, &shards))?;
        if held.iter().all(Option::is_none) {
            held.clear();
            // A block written again ([`ZarrWriter::write_block`]) may have written the shard before.
            return file.remove_file();
        }
        let bytes = encode::shard(held);
        held.clear();
        file.create_parent()?;
        file.write(bytes)
    };
    let at_once = (batch / inner.max(1)).min(total).min(REMOTE_AT_ONCE);
    if at_once > 1 && path(&grid_index(0, &shards))?.is_remote() {
        return each(true, total, at_once, |s| {
            let mut held = crate::par::map_range_coarse(inner, |i| encode_at(s * inner + i)).into_iter().collect::<Result<Vec<_>>>()?;
            write_shard(s, &mut held)
        });
    }
    let mut held: Vec<Option<Vec<u8>>> = Vec::with_capacity(inner);
    let count = total * inner;
    for start in (0..count).step_by(batch) {
        let results = crate::par::map_range_coarse(batch.min(count - start), |i| encode_at(start + i));
        for (i, r) in results.into_iter().enumerate() {
            held.push(r?);
            if held.len() == inner {
                write_shard((start + i) / inner, &mut held)?;
            }
        }
    }
    Ok(())
}

/// How a written store records its georeferencing (GDAL's `GEOREFERENCING_CONVENTION`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Convention {
    /// GDAL's: `_CRS`, X and Y coordinate arrays.
    Gdal,
    /// GeoZarr's `spatial:` and `proj:` conventions, besides the coordinate arrays.
    SpatialProj,
    /// CF: a `spatial_ref` grid mapping variable with `crs_wkt` and `GeoTransform` (rioxarray's).
    Cf,
}

fn convention(name: &str, uuid: &str, what: &str) -> Value {
    json!({
        "schema_url": format!("https://raw.githubusercontent.com/zarr-conventions/{what}/refs/tags/v0.1/schema.json"),
        "spec_url": format!("https://github.com/zarr-conventions/{what}/blob/v0.1/README.md"),
        "uuid": uuid,
        "name": name,
        "description": match name {
            "proj" => "Coordinate reference system information for geospatial data",
            "spatial" => "Spatial coordinate information",
            _ => "Multiscale layout of zarr datasets",
        },
    })
}

/// The `proj:` attributes of a CRS: its code, or its PROJJSON.
fn proj_attrs(s: &crate::crs::SpatialRef, attrs: &mut Value) {
    if let Some(code) = s.authority_code() {
        attrs["proj:code"] = json!(code);
    } else if let Some(pj) = super::wkt::gdal_wkt(s)
        .and_then(|w| crate::drivers::vector::projjson::from_wkt1(&w, None))
        .or_else(|| s.to_gdal_projjson(false).ok())
        .or_else(|| s.to_projjson().ok().and_then(|j| serde_json::from_str(&j).ok()))
    {
        attrs["proj:projjson"] = pj;
    }
}

/// GeoZarr `spatial:` attributes of a raster whose spatial dimensions are `dims` (`[y, x]`).
fn spatial_attrs(r: &Raster, dims: [&str; 2], attrs: &mut Value) {
    let (x0, y1) = (r.x_min, r.y_max());
    attrs["spatial:dimensions"] = json!(dims);
    attrs["spatial:registration"] = json!("pixel");
    attrs["spatial:transform_type"] = json!("affine");
    attrs["spatial:transform"] = json!([r.cell_size_x, 0.0, x0, 0.0, -r.cell_size_y, y1]);
    attrs["spatial:shape"] = json!([r.rows, r.cols]);
    attrs["spatial:bbox"] = json!([x0, y1 - r.rows as f64 * r.cell_size_y, x0 + r.cols as f64 * r.cell_size_x, y1]);
}

/// A group's metadata documents by file name, added to `meta` (v2) under `prefix`.
fn group_docs(attrs: &Value, version: Version, meta: &mut serde_json::Map<String, Value>, prefix: &str) -> Vec<(&'static str, Value)> {
    match version {
        Version::V2 => {
            let docs = vec![(".zgroup", json!({"zarr_format": 2})), (".zattrs", attrs.clone())];
            meta.extend(docs.iter().map(|(name, doc)| (format!("{prefix}{name}"), doc.clone())));
            docs
        }
        Version::V3 => vec![("zarr.json", json!({"zarr_format": 3, "node_type": "group", "attributes": attrs}))],
    }
}

/// Writes a group's metadata documents.
fn write_group(dir: &Destination, attrs: &Value, version: Version, meta: &mut serde_json::Map<String, Value>, prefix: &str) -> Result<()> {
    dir.create_dir()?;
    for (name, doc) in group_docs(attrs, version, meta, prefix) {
        dir.join(name)?.write_document(&doc)?;
    }
    Ok(())
}

/// The shape and chunk shape of a raster's array: `[Y, X]`, or `[Band, Y, X]` with several bands, in
/// chunks of up to 256 rows and columns (one band), or GDAL's `BLOCKSIZE`, a 0 keeping the default of
/// its dimension.
fn array_extent(r: &Raster, block: Option<&[usize]>) -> (Vec<usize>, Vec<usize>) {
    let (shape, chunks) = if r.bands == 1 {
        (vec![r.rows, r.cols], vec![r.rows.min(256), r.cols.min(256)])
    } else {
        (vec![r.bands, r.rows, r.cols], vec![1, r.rows.min(256), r.cols.min(256)])
    };
    let chunks = match block {
        Some(b) => b.iter().zip(&chunks).map(|(&n, &d)| if n == 0 { d } else { n }).collect(),
        None => chunks,
    };
    (shape, chunks)
}

/// Why `names[i]` cannot name a directory of a store beside those named before it (`None`: it can), on any
/// volume a store may be copied to.
fn directory_name_problem(names: &[String], i: usize) -> Option<&'static str> {
    // Windows' device names, which no file or directory can take, an extension or not: `COM` and
    // `LPT` take a digit from 1 to 9 or a superscript 1, 2 or 3.
    let device = |n: &str| {
        let stem = n.split('.').next().unwrap_or(n).trim_end().to_uppercase();
        matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$")
            || ["COM", "LPT"].iter().any(|p| {
                stem.strip_prefix(p).is_some_and(|d| matches!(d, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
            })
    };
    // Names compared as case-insensitive volumes compare them: case folded (`Σ`, `σ` and `ς` alike; `ß` as `ss`).
    let folded = |n: &str| n.to_uppercase().to_lowercase();
    let n = names[i].as_str();
    Some(if n.is_empty() {
        "is empty"
    } else if n.contains(['/', '\\']) {
        "has a path separator in it"
    } else if n.contains(['<', '>', ':', '"', '|', '?', '*']) || n.chars().any(char::is_control) {
        "has a character Windows refuses in it"
    } else if n.contains(['#', '%']) {
        "has '#' or '%' in it, which a URL of the store reads otherwise"
    } else if n.starts_with('.') {
        "starts with '.'"
    } else if n.ends_with('.') {
        "ends with '.', which Windows leaves out"
    } else if n.to_lowercase() == "zarr.json" {
        "is the group's metadata file"
    } else if device(n) {
        "is a Windows device name"
    } else if names[..i].iter().any(|m| folded(m) == folded(n)) {
        // Unicode case aside, as APFS and NTFS fold it (their normalization is not checked).
        "repeats another name, its case aside"
    } else {
        return None;
    })
}

/// The names of a written array's dimensions: terrio's `DIMENSION_NAMES` (bands, rows, columns; rows and columns
/// for one band), which also name the coordinate arrays, or GDAL's (`Band`, then `Y` and `X`, or `y` and `x` with
/// the CF convention).
struct DimensionNames {
    band: String,
    y: String,
    x: String,
}

impl DimensionNames {
    fn new(given: Option<&str>, bands: usize, array: &str, conv: Convention) -> Result<Self> {
        let (y, x) = if conv == Convention::Cf { ("y", "x") } else { ("Y", "X") };
        let Some(given) = given else {
            // The array is named after the store: a coordinate array of the same name would overwrite it. Where
            // names keep their case (Linux), `x` beside `X` is two directories and is written as before; macOS and
            // Windows volumes ignore case, so there the names are compared case folded.
            let same = |a: &str, b: &str| {
                if cfg!(any(target_os = "macos", windows)) { a.to_lowercase() == b.to_lowercase() } else { a == b }
            };
            if same(array, y) || same(array, x) {
                return Err(Error::InvalidArgument(format!(
                    "the array '{array}' (named after the store) has the name of a coordinate array of the store: rename the store or pass DIMENSION_NAMES"
                )));
            }
            // The grid mapping variable the CF convention adds beside the array.
            if conv == Convention::Cf && same(array, "spatial_ref") {
                return Err(Error::InvalidArgument(format!(
                    "the array '{array}' (named after the store) is the name of the grid mapping variable the CF convention adds: rename the store"
                )));
            }
            return Ok(Self { band: "Band".into(), y: y.into(), x: x.into() });
        };
        let names: Vec<&str> = given.split(',').map(str::trim).collect();
        let n = if bands == 1 { 2 } else { 3 };
        if names.len() != n {
            return Err(Error::InvalidArgument(format!(
                "DIMENSION_NAMES takes {n} names separated by commas ({}), not '{given}'",
                if bands == 1 { "rows, columns: one band" } else { "bands, rows, columns" }
            )));
        }
        let band = (bands > 1).then(|| names[0]);
        let (yn, xn) = (names[n - 2], names[n - 1]);
        // The rows' and columns' names are coordinate arrays' directories, beside the array's (its name first);
        // the bands' is no directory, but repeats neither.
        let dirs: Vec<String> = [array, yn, xn].map(String::from).to_vec();
        let folded = |n: &str| n.to_uppercase().to_lowercase();
        let lower = |n: &str| n.to_ascii_lowercase();
        let problem = (1..3)
            .find_map(|i| directory_name_problem(&dirs, i).map(|why| (dirs[i].clone(), why)))
            .or_else(|| {
                // The grid mapping variable of the CF convention, and GDAL's overview groups.
                band.into_iter()
                    .chain([yn, xn])
                    .find(|n| lower(n) == "spatial_ref" || lower(n).starts_with("ovr_"))
                    .map(|n| (n.to_string(), "is the name of an array or a group the writer adds"))
            })
            .or_else(|| {
                // The array's name too: xarray opens no array with a dimension of its own name.
                let repeated = |b: &str| b.is_empty() || [array, yn, xn].iter().any(|n| folded(n) == folded(b));
                band.filter(|b| repeated(b)).map(|b| (b.to_string(), "is empty or repeats another name, its case aside"))
            })
            .or_else(|| {
                // A reader finds the rows and columns by these names.
                (X_NAMES.contains(&lower(yn).as_str()) || Y_NAMES.contains(&lower(xn).as_str()))
                    .then(|| (format!("{yn},{xn}"), "would be read as the other axis (rows named as columns, or columns as rows)"))
            })
            .or_else(|| {
                // Nor the bands by a row's or a column's name, which the reader would take for that axis.
                band.filter(|b| X_NAMES.contains(&lower(b).as_str()) || Y_NAMES.contains(&lower(b).as_str()))
                    .map(|b| (b.to_string(), "would be read as the rows or the columns"))
            });
        if let Some((name, why)) = problem {
            return Err(Error::InvalidArgument(format!("DIMENSION_NAMES '{given}': '{name}' {why} (the array is '{array}')")));
        }
        Ok(Self { band: band.unwrap_or("Band").into(), y: yn.into(), x: xn.into() })
    }
}

/// Writes a raster as the array `name` of the group `dir`, with its coordinate arrays (and grid
/// mapping variable), adding their metadata to `meta` under `prefix`; its chunks too, unless `stream`.
#[allow(clippy::too_many_arguments)]
fn write_level(
    dir: &Destination,
    name: &str,
    r: &Raster,
    nodata: Option<f64>,
    integer_nodata: Option<i128>,
    compressor: &Compressor,
    block: Option<&[usize]>,
    shard: Option<&[usize]>,
    band_metadata: &[crate::BandMetadata],
    version: Version,
    conv: Convention,
    names: &DimensionNames,
    stream: bool,
    meta: &mut serde_json::Map<String, Value>,
    prefix: &str,
) -> Result<()> {
    let (xname, yname) = (names.x.as_str(), names.y.as_str());
    let (shape, chunks) = array_extent(r, block);
    let dims = if r.bands == 1 { json!([yname, xname]) } else { json!([names.band, yname, xname]) };
    let colors: Vec<_> = (0..r.bands)
        .map(|i| band_metadata.get(i).and_then(|b| b.color_interp.as_deref()).unwrap_or(if r.bands == 1 { "Gray" } else { "Undefined" }))
        .collect();
    let mut attrs = json!({"COLOR_INTERPRETATION": if r.bands == 1 { json!(colors[0]) } else { json!(colors) }});
    let s = super::common::spatial_ref(&r.crs);
    match conv {
        // GDAL's `_CRS` with GeoZarr too: GDAL 3.12 and earlier do not read `proj:`.
        Convention::Gdal | Convention::SpatialProj => {
            if !s.is_unknown() {
                let mut c = serde_json::Map::new();
                if let Some(w) = super::wkt::gdal_wkt(&s) {
                    c.insert("wkt".into(), json!(w));
                }
                if let Some(code) = s.epsg {
                    c.insert("url".into(), json!(format!("http://www.opengis.net/def/crs/EPSG/0/{code}")));
                }
                attrs["_CRS"] = Value::Object(c);
            }
        }
        Convention::Cf => {
            attrs["grid_mapping"] = json!("spatial_ref");
            attrs["coordinates"] = json!("spatial_ref");
        }
    }
    if conv == Convention::SpatialProj {
        let mut conventions = Vec::new();
        if !s.is_unknown() {
            conventions.push(convention("proj", PROJ_UUID, "proj"));
            proj_attrs(&s, &mut attrs);
        }
        conventions.push(convention("spatial", SPATIAL_UUID, "spatial"));
        spatial_attrs(r, [yname, xname], &mut attrs);
        attrs["zarr_conventions"] = json!(conventions);
    }
    let shard = shard.map(|s| encode::level_shard(s, &shape, &chunks)).transpose()?;
    // Band-major, each band row-major: the array's C order.
    // With `stream`, the raster has no samples: a [`ZarrWriter`] writes the chunks.
    let data = if stream { Samples::Absent } else { Samples::Typed(&r.data) };
    let array =
        NewArray { shape: &shape, chunks: &chunks, data_type: r.data_type, data, fill: nodata, dims, attrs, shard: shard.as_deref() };
    for (file, doc) in write_array_with_fill(&dir.join(name)?, &array, integer_nodata, compressor, version)? {
        meta.insert(format!("{prefix}{name}/{file}"), doc);
    }

    // Coordinates of the pixel centres.
    let is_geog_wkt = |w: String| {
        let t = w.trim_start();
        t.starts_with("GEOGCS")
            || t.starts_with("GEOGCRS")
            || t.starts_with("GEOGRAPHICCRS")
            || t.starts_with("GEODCRS")
            || t.starts_with("GEODETICCRS")
    };
    let geographic = s.epsg.and_then(|c| crate::crs::SpatialRef::from_epsg(c).ok()).and_then(|c| c.to_wkt()).is_some_and(is_geog_wkt)
        || super::wkt::gdal_wkt(&s).is_some_and(is_geog_wkt);
    let xs: Vec<u8> = (0..r.cols).flat_map(|c| (r.x_min + (c as f64 + 0.5) * r.cell_size_x).to_le_bytes()).collect();
    let ys: Vec<u8> = (0..r.rows).flat_map(|row| (r.y_max() - (row as f64 + 0.5) * r.cell_size_y).to_le_bytes()).collect();
    for (dim, n, data, axis) in [(xname, r.cols, xs, "X"), (yname, r.rows, ys, "Y")] {
        let fill = (version == Version::V3).then_some(f64::NAN);
        let attrs = if conv == Convention::Cf {
            match (geographic, axis) {
                (true, "X") => json!({"standard_name": "longitude", "long_name": "longitude", "units": "degrees_east", "axis": "X"}),
                (true, _) => json!({"standard_name": "latitude", "long_name": "latitude", "units": "degrees_north", "axis": "Y"}),
                (false, "X") => {
                    json!({"standard_name": "projection_x_coordinate", "long_name": "x coordinate of projection", "units": "metre", "axis": "X"})
                }
                (false, _) => {
                    json!({"standard_name": "projection_y_coordinate", "long_name": "y coordinate of projection", "units": "metre", "axis": "Y"})
                }
            }
        } else {
            json!({})
        };
        let coord = NewArray {
            shape: &[n],
            chunks: &[n],
            data_type: DataType::F64,
            data: Samples::Le(&data),
            fill,
            dims: json!([dim]),
            attrs,
            shard: None,
        };
        for (file, doc) in write_array(&dir.join(dim)?, &coord, &(None, Value::Null, None), version)? {
            meta.insert(format!("{prefix}{dim}/{file}"), doc);
        }
    }
    if conv == Convention::Cf {
        // rioxarray's grid mapping variable: a scalar with the CRS and geotransform.
        let mut gm = json!({});
        if let Some(w) = super::wkt::gdal_wkt(&s) {
            gm["crs_wkt"] = json!(w);
            gm["spatial_ref"] = json!(w);
        }
        let gt = crate::geo_transform(r);
        gm["GeoTransform"] = json!(gt.iter().map(|v| super::super::ops::vrt::fmt_number(*v)).collect::<Vec<_>>().join(" "));
        let zero = 0i64.to_le_bytes();
        let var = NewArray {
            shape: &[],
            chunks: &[],
            data_type: DataType::I64,
            data: Samples::Le(&zero),
            fill: Some(0.0),
            dims: json!([]),
            attrs: gm,
            shard: None,
        };
        for (file, doc) in write_array(&dir.join("spatial_ref")?, &var, &(None, Value::Null, None), version)? {
            meta.insert(format!("{prefix}spatial_ref/{file}"), doc);
        }
    }
    Ok(())
}

/// The raster of an overview of `w` x `h` pixels of `r`, without its samples: its size and
/// georeferencing, the pixels `r.cols / w` (and `r.rows / h`) times larger, from the same corner.
fn overview_header(r: &Raster, w: usize, h: usize) -> Raster {
    let (rx, ry) = (r.cols as f64 / w as f64, r.rows as f64 / h as f64);
    let cell_size_y = r.cell_size_y * ry;
    Raster {
        cols: w,
        rows: h,
        bands: r.bands,
        x_min: r.x_min,
        y_min: r.y_max() - h as f64 * cell_size_y,
        cell_size_x: r.cell_size_x * rx,
        cell_size_y,
        nodata: r.nodata,
        data_type: r.data_type,
        crs: r.crs.clone(),
        metadata: r.metadata.clone(),
        data: RasterData::new_filled(r.data_type, 0, 0.0),
    }
}

/// The overview levels of `OVERVIEW_LEVELS` `factors` of a raster `r` (`ovr_<factor>x`), without
/// their samples, and how each is computed from the level above it.
fn overview_levels(r: &Raster, nodata: Option<f64>, factors: &[usize], resampling: Resampling) -> Vec<(usize, Raster, pyramid::Step)> {
    let mut above = (r.cols, r.rows);
    factors
        .iter()
        .map(|&f| {
            let size = (r.cols.div_ceil(f), r.rows.div_ceil(f));
            let step = pyramid::Step { above, size, bands: r.bands, data_type: r.data_type, nodata, resampling };
            above = size;
            (f, overview_header(r, size.0, size.1), step)
        })
        .collect()
}

/// The overview factors of an `OVERVIEW_LEVELS` creation option: `2,4,8`, or `AUTO` (halving
/// until the raster fits in 256 pixels, as GDAL's default levels).
fn overview_factors(v: &str, cols: usize, rows: usize) -> Result<Vec<usize>> {
    if v.eq_ignore_ascii_case("AUTO") {
        return Ok(crate::ops::overview::automatic_levels(cols, rows, 256));
    }
    if v.eq_ignore_ascii_case("NONE") || v.is_empty() {
        return Ok(Vec::new());
    }
    let mut out: Vec<usize> = v
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.trim()
                .parse::<usize>()
                .ok()
                .filter(|f| *f >= 2)
                .ok_or_else(|| Error::InvalidArgument(format!("invalid overview level '{s}'")))
        })
        .collect::<Result<_>>()?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Writes a raster as a Zarr group, as GDAL does: the array (named after the store, with
/// dimensions `[Band,] Y, X`), X and Y coordinate arrays, the CRS in `_CRS`, and (v2) consolidated
/// metadata. `format` is GDAL's `FORMAT` creation option: `ZARR_V2` (the default) or `ZARR_V3`.
#[cfg(test)]
pub(crate) fn write(r: &Raster, nodata: Option<f64>, path: &Path, compression: Option<&str>, format: Option<&str>) -> Result<()> {
    let co: Vec<(String, String)> = format.map(|f| ("FORMAT".to_string(), f.to_string())).into_iter().collect();
    write_with(r, nodata, path, compression, &co, &[])
}

/// The groups of the levels of a raster of `cols` by `rows`, full resolution first, then each of
/// `OVERVIEW_LEVELS`, with `MULTISCALES_LAYOUT=LEVEL_GROUPS` (`None` with GDAL's layout):
/// `MULTISCALES_LEVEL_NAMES`, one for each level, or by default `0`, `1`, `2`..., each without the
/// spaces around it. Refused: names given with GDAL's layout, a count other than the levels', and
/// a name that is not a child group's (empty, `zarr.json`, starting with `.`, or with `/` or `\`
/// in it), that one of Windows' file systems refuses (with `<>:"|?*` or a control character in it,
/// ending in a `.`, or a device name such as `CON`, `COM1` or `CONIN$`), or that repeats another,
/// its case aside, as the case-insensitive file systems of macOS and Windows would hold both in
/// one directory. [`write_with`] and [`ZarrWriter::create`] both take the names from here.
fn level_groups(co: &[(String, String)], cols: usize, rows: usize) -> Result<Option<Vec<String>>> {
    let opt = |key: &str| co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
    let count = overview_factors(opt("OVERVIEW_LEVELS").unwrap_or("NONE"), cols, rows)?.len() + 1;
    // terrio's `MULTISCALES_LAYOUT`: GDAL's (the full resolution in the root group, overviews in
    // `ovr_<N>x` groups) or every level in a group of its own, named by `MULTISCALES_LEVEL_NAMES`.
    let per_level = match opt("MULTISCALES_LAYOUT").map(str::to_ascii_uppercase).as_deref() {
        None | Some("GDAL") => false,
        Some("LEVEL_GROUPS") => true,
        Some(other) => {
            return Err(Error::InvalidArgument(format!("Zarr multiscales layout '{other}' is not supported (GDAL, LEVEL_GROUPS)")));
        }
    };
    let value = opt("MULTISCALES_LEVEL_NAMES");
    if !per_level {
        return match value {
            Some(_) => Err(Error::InvalidArgument("MULTISCALES_LEVEL_NAMES needs MULTISCALES_LAYOUT=LEVEL_GROUPS".into())),
            None => Ok(None),
        };
    }
    let Some(v) = value else { return Ok(Some((0..count).map(|i| i.to_string()).collect())) };
    let names: Vec<String> = v.split(',').map(|n| n.trim().to_string()).collect();
    if names.len() != count {
        return Err(Error::InvalidArgument(format!(
            "MULTISCALES_LEVEL_NAMES '{v}' has {} name{}, {count} expected (the full resolution and each of OVERVIEW_LEVELS)",
            names.len(),
            if names.len() == 1 { "" } else { "s" }
        )));
    }
    for i in 0..names.len() {
        if let Some(why) = directory_name_problem(&names, i) {
            return Err(Error::InvalidArgument(format!("MULTISCALES_LEVEL_NAMES '{v}': '{}' {why}", names[i])));
        }
    }
    Ok(Some(names))
}

/// The Zarr version of the `FORMAT` creation option: `ZARR_V2` (the default) or `ZARR_V3`.
fn format_version(co: &[(String, String)]) -> Result<Version> {
    match co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("FORMAT")).map(|(_, v)| v.to_ascii_uppercase()).as_deref() {
        None | Some("ZARR_V2") | Some("V2") | Some("2") => Ok(Version::V2),
        Some("ZARR_V3") | Some("V3") | Some("3") => Ok(Version::V3),
        Some(other) => Err(Error::InvalidArgument(format!("Zarr format '{other}' is not supported (ZARR_V2, ZARR_V3)"))),
    }
}

/// The compressor of `compression` or the `COMPRESS` creation option, and the `BLOCKSIZE` of a raster `r`'s
/// chunks (`None` when not given). Fails on an unknown compression or level before anything is created.
fn compressor_and_block(
    r: &Raster,
    compression: Option<&str>,
    co: &[(String, String)],
    version: Version,
) -> Result<(Compressor, Option<Vec<usize>>)> {
    let opt = |key: &str| co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
    // GDAL's `COMPRESS` creation option, unless the compression is given apart (as for GeoTIFF).
    let compressor = compressor(compression.or(opt("COMPRESS")), co, version)?;
    let mut defaults = vec![r.rows.min(256), r.cols.min(256)];
    if r.bands > 1 {
        defaults.insert(0, 1);
    }
    let block = encode::block_shape(opt("BLOCKSIZE"), &defaults, r.data_type.size_bytes())?;
    Ok((compressor, block))
}

/// terrio's `SHARD_SIZE` (Zarr v3; see [`encode::shard_shape`]), checked against the full
/// resolution before anything is written, as [`encode::level_shard`] checks each level: a size
/// past the array is the array rounded up to chunks (a 4096 shard of a 200-pixel raster is one
/// shard), and one within it is a multiple of its dimension's chunk.
fn shard_option(r: &Raster, co: &[(String, String)], version: Version, block: Option<&[usize]>) -> Result<Option<Vec<usize>>> {
    let value = co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("SHARD_SIZE")).map(|(_, v)| v.as_str());
    let (shape, chunks) = array_extent(r, block);
    let Some(s) = encode::shard_shape(value, shape.len())? else { return Ok(None) };
    if version != Version::V3 {
        return Err(Error::InvalidArgument("SHARD_SIZE needs FORMAT=ZARR_V3 (Zarr v2 has no sharding)".into()));
    }
    encode::level_shard(&s, &shape, &chunks)?;
    Ok(Some(s))
}

/// Writes a raster as a Zarr group (see the module's documentation), with GDAL's creation options
/// `FORMAT` (`ZARR_V2`, the default, or `ZARR_V3`), `COMPRESS` (`NONE`, `GZIP`, `ZSTD`, and `ZLIB`
/// in v2; the `compression` argument takes precedence over it) at `ZLIB_LEVEL`, `GZIP_LEVEL` or
/// `ZSTD_LEVEL` (see [`compressor`]); `BLOSC` and `LZ4` (v2) with their options, `BLOCKSIZE`
/// (the chunk size; see the `encode` module) and terrio's `SHARD_SIZE` (v3: the shards holding
/// the chunks); `GEOREFERENCING_CONVENTION` (`GDAL`, `SPATIAL_PROJ` or `CF`), and terrio's
/// `OVERVIEW_LEVELS`, `OVERVIEW_RESAMPLING`, `MULTISCALES_LAYOUT`, `MULTISCALES_LEVEL_NAMES` and
/// `DIMENSION_NAMES` (see [`DimensionNames`]).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_with(
    r: &Raster,
    nodata: Option<f64>,
    path: &Path,
    compression: Option<&str>,
    co: &[(String, String)],
    band_metadata: &[crate::BandMetadata],
) -> Result<()> {
    write_with_integer_nodata(r, nodata, None, path, compression, co, band_metadata)
}

pub(crate) fn write_with_integer_nodata(
    r: &Raster,
    nodata: Option<f64>,
    integer_nodata: Option<i128>,
    path: &Path,
    compression: Option<&str>,
    co: &[(String, String)],
    band_metadata: &[crate::BandMetadata],
) -> Result<()> {
    let place = Destination::new(path);
    write_store(r, nodata, integer_nodata, &place, compression, co, band_metadata).inspect_err(|_| {
        if place.sent_any() {
            place.warn_of_objects_left();
        }
    })
}

/// [`write_with`] at `path`.
fn write_store(
    r: &Raster,
    nodata: Option<f64>,
    integer_nodata: Option<i128>,
    path: &Destination,
    compression: Option<&str>,
    co: &[(String, String)],
    band_metadata: &[crate::BandMetadata],
) -> Result<()> {
    // The last of a repeated option wins, as in the GeoTIFF writer.
    let opt = |key: &str| co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
    let version = format_version(co)?;
    let conv = match opt("GEOREFERENCING_CONVENTION").map(str::to_ascii_uppercase).as_deref() {
        None | Some("GDAL") => Convention::Gdal,
        Some("SPATIAL_PROJ") | Some("GEOZARR") => Convention::SpatialProj,
        Some("CF") => Convention::Cf,
        Some(other) => {
            return Err(Error::InvalidArgument(format!(
                "Zarr georeferencing convention '{other}' is not supported (GDAL, SPATIAL_PROJ, CF)"
            )));
        }
    };
    let factors = overview_factors(opt("OVERVIEW_LEVELS").unwrap_or("NONE"), r.cols, r.rows)?;
    let level_names = level_groups(co, r.cols, r.rows)?;
    let per_level = level_names.is_some();
    let resampling = overview_resampling(co)?;
    // The pixels are written later, chunk by chunk, and the overviews from them (see [`ZarrWriter`]).
    let stream = HEADER_ONLY.with(std::cell::Cell::get);
    let (compressor, block) = compressor_and_block(r, compression, co, version)?;
    let block = block.as_deref();
    let shard = shard_option(r, co, version, block)?;
    let shard = shard.as_deref();
    if path.exists()? {
        return Err(Error::InvalidArgument(format!("{} already exists", path.shown())));
    }
    let name = path.array_name();
    let names = DimensionNames::new(opt("DIMENSION_NAMES"), r.bands, &name, conv)?;
    let mut meta = serde_json::Map::new();

    // The overviews, each resampled from the level above it (see the `pyramid` module); written
    // without their samples with the full resolution's.
    let mut levels = overview_levels(r, nodata, &factors, resampling);
    if !stream {
        for k in 0..levels.len() {
            let data = pyramid_level(r, &levels, k)?;
            levels[k].1.data = data;
        }
    }

    // The groups of the levels below the root: GDAL's `ovr_<N>x` overviews, or every level's.
    let groups: Vec<String> = match &level_names {
        Some(names) => names.clone(),
        None => levels.iter().map(|(f, _, _)| format!("ovr_{f}x")).collect(),
    };
    let (base, overviews) = if per_level { (Some(groups[0].clone()), &groups[1..]) } else { (None, &groups[..]) };

    // The root group: a multiscales layout when there are overviews (or levels in groups).
    let mut root = json!({});
    if !levels.is_empty() || per_level {
        let nd = if r.bands == 1 { 2 } else { 3 };
        let ones: Vec<f64> = vec![1.0; nd];
        let mut layout = vec![match &base {
            // The full resolution as the convention's examples give it, with its position.
            Some(group) => {
                let mut item = json!({"asset": group, "transform": {"scale": ones, "translation": vec![0.0; nd]}});
                if conv == Convention::SpatialProj {
                    let mut sa = json!({});
                    spatial_attrs(r, ["Y", "X"], &mut sa);
                    item["spatial:shape"] = sa["spatial:shape"].clone();
                    item["spatial:transform"] = sa["spatial:transform"].clone();
                }
                item
            }
            None => json!({"asset": name, "transform": {"scale": ones}}),
        }];
        let mut prev = (base.clone().unwrap_or_else(|| name.clone()), r.cols, r.rows);
        for ((_, l, _), asset) in levels.iter().zip(overviews) {
            let asset = asset.clone();
            let (w, h) = (l.cols, l.rows);
            let mut scale = vec![prev.2 as f64 / h as f64, prev.1 as f64 / w as f64];
            if nd == 3 {
                scale.insert(0, 1.0);
            }
            let mut item = json!({
                "asset": asset,
                "derived_from": prev.0,
                "transform": {"scale": scale, "translation": vec![0.0; nd]},
                "resampling_method": resampling.name(),
            });
            if conv == Convention::SpatialProj {
                let mut sa = json!({});
                spatial_attrs(l, ["Y", "X"], &mut sa);
                item["spatial:shape"] = sa["spatial:shape"].clone();
                item["spatial:transform"] = sa["spatial:transform"].clone();
            }
            layout.push(item);
            prev = (asset, w, h);
        }
        let mut conventions = vec![convention("multiscales", MULTISCALES_UUID, "multiscales")];
        let s = super::common::spatial_ref(&r.crs);
        if conv == Convention::SpatialProj {
            if !s.is_unknown() {
                conventions.push(convention("proj", PROJ_UUID, "proj"));
                proj_attrs(&s, &mut root);
            }
            conventions.push(convention("spatial", SPATIAL_UUID, "spatial"));
            root["spatial:dimensions"] = json!([names.y, names.x]);
        }
        root["zarr_conventions"] = json!(conventions);
        root["multiscales"] = json!({"layout": layout, "resampling_method": resampling.name()});
    }
    path.create_dir()?;
    let mut root_docs = group_docs(&root, version, &mut meta, "");
    match &base {
        Some(group) => {
            let dir = path.join(group)?;
            write_group(&dir, &json!({}), version, &mut meta, &format!("{group}/"))?;
            write_level(
                &dir,
                &name,
                r,
                nodata,
                integer_nodata,
                &compressor,
                block,
                shard,
                band_metadata,
                version,
                conv,
                &names,
                stream,
                &mut meta,
                &format!("{group}/"),
            )?;
        }
        None => write_level(
            path,
            &name,
            r,
            nodata,
            integer_nodata,
            &compressor,
            block,
            shard,
            band_metadata,
            version,
            conv,
            &names,
            stream,
            &mut meta,
            "",
        )?,
    }
    for ((_, l, _), group) in levels.iter().zip(overviews) {
        let dir = path.join(group)?;
        write_group(&dir, &json!({}), version, &mut meta, &format!("{group}/"))?;
        write_level(
            &dir,
            &name,
            l,
            nodata,
            integer_nodata,
            &compressor,
            block,
            shard,
            band_metadata,
            version,
            conv,
            &names,
            stream,
            &mut meta,
            &format!("{group}/"),
        )?;
    }
    if version == Version::V2 {
        let consolidated = json!({"metadata": meta, "zarr_consolidated_format": 1});
        root_docs.reverse();
        root_docs.push((".zmetadata", consolidated));
    }
    // Last: readers open the store by these (`.zattrs`, then `.zgroup`, then the `.zmetadata` that holds
    // both), so a store whose write stopped is not read as a whole one.
    for (name, doc) in &root_docs {
        path.join(name)?.write_document(doc)?;
    }
    let documents = path.take_documents();
    if stream {
        // After the chunks: [`ZarrWriter::finish`] sends them.
        DOCUMENTS.set(documents);
        return Ok(());
    }
    documents.into_iter().try_for_each(|(file, bytes)| file.write(bytes))
}

/// The samples of overview level `k` of `levels` ([`overview_levels`]) of the raster `r`, from the
/// level above it, whose samples are computed.
fn pyramid_level(r: &Raster, levels: &[(usize, Raster, pyramid::Step)], k: usize) -> Result<RasterData> {
    let above = if k == 0 { &r.data } else { &levels[k - 1].1.data };
    levels[k].2.level(above)
}

/// The `OVERVIEW_RESAMPLING` creation option: nearest neighbour by default.
fn overview_resampling(co: &[(String, String)]) -> Result<Resampling> {
    match co.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case("OVERVIEW_RESAMPLING")) {
        Some((_, m)) => Resampling::parse(m),
        None => Ok(Resampling::Nearest),
    }
}

thread_local! {
    /// Set by [`ZarrWriter::create`] while it writes the store: [`write_with`] then leaves the array's chunks to
    /// [`ZarrWriter::write_block`]. A flag of the thread rather than a creation option, so that no caller's options
    /// can give a store without its pixels.
    static HEADER_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The metadata documents that [`write_with`] then leaves to [`ZarrWriter::finish`], in an object store.
    static DOCUMENTS: std::cell::Cell<Vec<(Destination, Vec<u8>)>> = const { std::cell::Cell::new(Vec::new()) };
}

/// A new Zarr store whose array is written one block at a time, in any order, from several threads,
/// so that a raster larger than memory (computed block by block) is never held whole.
///
/// [`ZarrWriter::create`] writes everything but the array's chunks, as [`write_raster_dataset`](crate::write_raster_dataset)
/// does for a raster of the same size and options (the group, the array's metadata, the coordinate arrays, the
/// georeferencing and the consolidated metadata): the store is then complete, its missing chunks reading as the fill
/// value. [`write_block`](ZarrWriter::write_block) then writes the chunks of a block, the same bytes that the whole
/// raster's write gives them. With `OVERVIEW_LEVELS`, [`finish`](ZarrWriter::finish) then writes the overviews, each
/// from the level above it as written, a strip of rows at a time: the chunks the whole raster's write gives them.
/// In a sharded store (`SHARD_SIZE`), a block is made of whole shards ([`block_shape`](ZarrWriter::block_shape)), each
/// written at once with the chunks it holds, and `finish` writes strips of whole shard rows.
/// The overviews' metadata is written by `create`, so a store whose writer is dropped before `finish` (or
/// [`remove`](ZarrWriter::remove)) reads its overviews as the fill value, and one with a block written after
/// `finish` holds stale overviews: the drop warns of either.
///
/// In an object store (`s3://`, `az://`), the store is not complete when it is created: `create` writes no metadata
/// document, and `finish` writes them all, after the overviews, by which readers open the store. The objects of one
/// whose writer is dropped before are left.
#[derive(Debug)]
pub struct ZarrWriter {
    /// The store.
    dir: Destination,
    /// The array, in the store.
    array_dir: Destination,
    /// The metadata documents that [`ZarrWriter::finish`] writes, in an object store.
    documents: Vec<(Destination, Vec<u8>)>,
    version: Version,
    compressor: Compressor,
    /// The array's shape and chunk shape: `[Y, X]`, or `[Band, Y, X]` with several bands.
    shape: Vec<usize>,
    chunks: Vec<usize>,
    data_type: DataType,
    fill: Option<f64>,
    integer_fill: Option<i128>,
    /// The shape of the array's shards (`SHARD_SIZE`, Zarr v3; `None`: none), a multiple of `chunks`.
    shard: Option<Vec<usize>>,
    /// The overviews, largest first, which [`ZarrWriter::finish`] writes.
    levels: Vec<WriterLevel>,
    /// Whether the store was removed: blocks being written (which hold a shared guard) end before it is, and
    /// none is written after, which would bring part of it back.
    removed: std::sync::RwLock<bool>,
    /// Whether [`ZarrWriter::finish`] wrote the overviews, and the metadata documents of an object store.
    finished: std::sync::atomic::AtomicBool,
    /// Whether the writer takes no more blocks: [`ZarrWriter::finish`] was called on a store in an object store,
    /// or [`ZarrWriter::stop`] after a failure.
    closed: std::sync::atomic::AtomicBool,
    /// Whether the store existed before ([`ZarrWriter::open`]): it is never removed.
    existing: bool,
    /// The Zarr format its metadata declares (3 for a `zarr.json`, even with the dotted chunk keys of `version`).
    zarr_format: u8,
    /// The array's attributes of a store that existed (an object, empty for one without, or created).
    attributes: Value,
    /// The array's dimension names of a store that existed, as its metadata has them (empty for one without, or
    /// created).
    dimension_names: Vec<String>,
}

impl Drop for ZarrWriter {
    fn drop(&mut self) {
        let removed = *self.removed.read().unwrap_or_else(|e| e.into_inner());
        if removed || self.finished.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if self.dir.is_remote() {
            // Never empty: `create` sent the coordinates.
            self.dir.warn_of_objects_left();
        } else if !self.levels.is_empty() {
            crate::warnings::warn(format!(
                "the Zarr store {} was left without its overviews (ZarrWriter::finish was not called after its last block): they read as the fill value, or are stale",
                self.dir.shown()
            ));
        }
    }
}

/// The `(bands, rows, columns)` of the shape of a raster's array, `[Y, X]` or `[Band, Y, X]`.
fn raster_shape(shape: &[usize]) -> [usize; 3] {
    match shape[..] {
        [y, x] => [1, y, x],
        [b, y, x] => [b, y, x],
        _ => unreachable!("a raster's array has two or three dimensions"),
    }
}

/// An overview level of a [`ZarrWriter`]'s store.
#[derive(Debug)]
struct WriterLevel {
    array_dir: Destination,
    shape: Vec<usize>,
    chunks: Vec<usize>,
    /// Its shards, as [`write_level`] gives them: the store's `SHARD_SIZE` within the level.
    shard: Option<Vec<usize>>,
    /// How it is computed from the level above.
    step: pyramid::Step,
}

/// Samples of `data_type` from their little-endian bytes.
fn le_samples(data_type: DataType, bytes: &[u8]) -> RasterData {
    macro_rules! from_le {
        ($($v:ident: $t:ty),*) => {
            match data_type {
                $(DataType::$v => {
                    // A zeroed buffer, each thread filling a piece of it.
                    let mut out = vec![<$t>::default(); bytes.len() / size_of::<$t>()];
                    let len = crate::par::chunk_len(out.len(), 1 << 16);
                    crate::par::chunks_mut(&mut out, len, |i, o| {
                        for (o, e) in o.iter_mut().zip(bytes[i * len * size_of::<$t>()..].chunks_exact(size_of::<$t>())) {
                            *o = <$t>::from_le_bytes(e.try_into().unwrap_or_default());
                        }
                    });
                    RasterData::$v(out)
                })*
            }
        };
    }
    from_le!(U8: u8, I8: i8, U16: u16, I16: i16, U32: u32, I32: i32, U64: u64, I64: i64, F32: f32, F64: f64)
}

/// The source rows of each read of the level above that `write_overviews` made, by array, for tests.
#[cfg(test)]
static OVERVIEW_READS: std::sync::Mutex<Vec<(String, std::ops::Range<usize>)>> = std::sync::Mutex::new(Vec::new());

impl ZarrWriter {
    /// Creates the store at `path` for the raster described by `header` (its size, bands, data type, nodata, CRS and
    /// geotransform; it holds no pixels) with the creation options and compression of `options`. With
    /// `OVERVIEW_LEVELS`, call [`ZarrWriter::finish`] once every block is written: until then the overviews read as
    /// the fill value. In an object store, always call it: the store does not open before.
    ///
    /// # Errors
    /// When `path` exists (it is left as it is), the raster is empty, the options are refused (as for a whole raster),
    /// or the store cannot be written (what was created is removed, but in an object store, which a warning says).
    pub fn create(path: &str, header: &RasterDataset, options: &crate::RasterWriteOptions) -> Result<Self> {
        let dir = Destination::new(Path::new(path));
        // An object store's prefix is checked by the write, which deletes nothing there.
        let existed = dir.is_remote() || dir.exists()?;
        let mut o = options.clone();
        o.driver = Some(RasterDriver::Zarr);
        // Refused before anything is created.
        let r = &header.raster;
        if r.cols == 0 || r.rows == 0 || r.bands == 0 {
            return Err(Error::InvalidArgument(format!("a raster of {} by {} with {} bands is empty", r.cols, r.rows, r.bands)));
        }
        let version = format_version(&o.creation_options)?;
        let (compressor, block) = compressor_and_block(&header.raster, o.compression.as_deref(), &o.creation_options, version)?;
        // The array is in the root group, or with `MULTISCALES_LAYOUT=LEVEL_GROUPS` in the group of
        // the full resolution, and each overview in its own. Names are counted against every level
        // asked for, as `write_with` counts them.
        let names = level_groups(&o.creation_options, r.cols, r.rows)?;
        let group = names.as_ref().map(|names| names[0].clone());
        // Everything the writer needs is worked out before the store is written, so that an error after
        // the write cannot leave it behind.
        let (shape, chunks) = array_extent(&header.raster, block.as_deref());
        // The shards of each level, as [`write_level`] gives them.
        let requested = shard_option(r, &o.creation_options, version, block.as_deref())?;
        let shards = |shape: &[usize], chunks: &[usize]| requested.as_ref().map(|s| encode::level_shard(s, shape, chunks)).transpose();
        let shard = shards(&shape, &chunks)?;
        let name = dir.array_name();
        let array_dir = match &group {
            Some(group) => dir.join(group)?.join(&name)?,
            None => dir.join(&name)?,
        };
        // The overviews, as the write gives them (it refused their options otherwise), in their groups.
        let opt = |key: &str| o.creation_options.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str());
        let factors = overview_factors(opt("OVERVIEW_LEVELS").unwrap_or("NONE"), r.cols, r.rows)?;
        let levels: Vec<WriterLevel> = overview_levels(r, header.nodata(), &factors, overview_resampling(&o.creation_options)?)
            .into_iter()
            .enumerate()
            .map(|(k, (f, level, step))| {
                let (shape, chunks) = array_extent(&level, block.as_deref());
                let shard = shards(&shape, &chunks)?;
                let group = names.as_ref().map_or_else(|| format!("ovr_{f}x"), |names| names[k + 1].clone());
                Ok(WriterLevel { array_dir: dir.join(&group)?.join(&name)?, shape, chunks, shard, step })
            })
            .collect::<Result<_>>()?;
        // Cleared on the way out, a panic included, so that the thread's later writes have their chunks.
        struct HeaderOnly;
        impl Drop for HeaderOnly {
            fn drop(&mut self) {
                HEADER_ONLY.with(|h| h.set(false));
            }
        }
        HEADER_ONLY.with(|h| h.set(true));
        let guard = HeaderOnly;
        let written = crate::write_raster_dataset(header, path, &o);
        drop(guard);
        if let Err(e) = written {
            // The write's error is the one returned; a store left in place is reported as a warning.
            // A store the write never made (its parent is not a directory, say) is no warning.
            if !existed
                && let Err(cleanup) = dir.remove_all()
                && dir.exists().unwrap_or(true)
            {
                crate::warnings::warn(format!("the incomplete Zarr store {path} was not removed: {cleanup}"));
            }
            return Err(e);
        }
        Ok(Self {
            dir,
            array_dir,
            documents: DOCUMENTS.take(),
            version,
            compressor,
            shape,
            chunks,
            data_type: header.raster.data_type,
            fill: header.nodata(),
            integer_fill: crate::dataset::exact_nodata(header.integer_nodata(), header.nodata()),
            shard,
            levels,
            removed: std::sync::RwLock::new(false),
            finished: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
            existing: false,
            zarr_format: if version == Version::V3 { 3 } else { 2 },
            attributes: json!({}),
            dimension_names: Vec::new(),
        })
    }

    /// Opens the store at `path`, which exists, to write blocks into it ([`ZarrWriter::write_block`]) at the chunks
    /// (or shards) they cover, as terrio or another writer made it. The new chunks are encoded as the store's
    /// are: no compression, or zlib, gzip, zstd or LZ4 (at the default level of the codec), with the array's own
    /// fill value and, in Zarr v3, shards whose index is at the end with a checksum. The store is never removed
    /// by this writer, and its metadata, coordinates and overviews are left as they are.
    ///
    /// # Errors
    /// When `path` is not a local Zarr store, its raster has more than three dimensions or does not end with
    /// `(rows, columns)`, it has overviews (they would be left stale), or its chunks are encoded otherwise (Blosc,
    /// a byte shuffle, big-endian samples, a transposition, a value-changing codec, other chunk keys...).
    pub fn open(path: &str) -> Result<Self> {
        Self::open_growing(path, 0)
    }

    /// Opens the store at `path` as [`ZarrWriter::open`] does, grown by `bands` along its first dimension (its bands):
    /// the blocks of the new bands are written with [`ZarrWriter::write_block`], the last one rewritten whole when
    /// the old bands do not end on a block, and [`ZarrWriter::finish`] then writes the new shape (and the colour
    /// interpretation of the bands) in the store's metadata, which readers see as it was until then (each document is replaced by a
    /// renamed one, but a process killed between two of them can leave them out of step).
    ///
    /// # Errors
    /// When `bands` is 0, or [`ZarrWriter::open`] refuses the store, or its array is not 3-D (a raster of one band is
    /// stored without a band dimension), has another array along the bands in its group (a coordinate, say: it would be left short), or its
    /// group holds consolidated metadata of Zarr v3 (it would be left stale).
    pub fn append(path: &str, bands: usize) -> Result<Self> {
        if bands == 0 {
            return Err(Error::InvalidArgument("there is no band to append".into()));
        }
        Self::open_growing(path, bands)
    }

    fn open_growing(path: &str, grow: usize) -> Result<Self> {
        let dir = Destination::new(Path::new(path));
        if dir.is_remote() {
            return Err(Error::Unsupported("blocks are written into a Zarr store on this machine only".into()));
        }
        if !dir.exists()? {
            return Err(Error::InvalidArgument(format!("the Zarr store {path} does not exist")));
        }
        let node = Node::local(Path::new(path));
        let (array, group, ms) = locate(&node)?;
        let unsupported = |what: &str| Error::Unsupported(format!("blocks are not written into {path}: {what}"));
        if ms.is_some_and(|m| m.layout.len() > 1) {
            return Err(unsupported("it has overviews, which a block would leave stale"));
        }
        // A group of several rasters: the one written would be the first listed. Its path names one.
        if read_array_opt(&node)?.is_none() && group_arrays(&node).iter().filter(|(_, a)| a.shape.len() >= 2).count() > 1 {
            return Err(unsupported("it holds several arrays of rows and columns: give the path of one of them"));
        }
        let nd = array.shape.len();
        if !(2..=3).contains(&nd) {
            return Err(unsupported("its array is not a raster of rows and columns, with at most one more dimension for bands"));
        }
        let group_attrs = group.as_ref().map_or(json!({}), group_attrs);
        if axes(&array, &[&array.attrs, &group_attrs]) != (nd - 1, nd - 2) {
            return Err(unsupported("its rows and columns are not its last two dimensions"));
        }
        // Shards are written under `c/`, as Zarr v3's default chunk keys have them.
        let version = match (array.key_prefix.as_str(), array.separator.as_str()) {
            ("", ".") if array.pipeline.shard.is_none() => Version::V2,
            ("c/", "/") => Version::V3,
            _ => return Err(unsupported("its chunk keys are not zarr-python's default ones")),
        };
        // Booleans are read as bytes: a byte that is not 0 or 1 would not be a boolean.
        let document = |name: &str| array.node.json(name).ok().flatten();
        let declared = document(".zarray").map(|m| m["dtype"].clone()).or_else(|| document("zarr.json").map(|m| m["data_type"].clone()));
        if declared
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|d| matches!(d.strip_prefix(['|', '<', '>', '=']).unwrap_or(d), "b1" | "bool"))
        {
            return Err(unsupported("it holds booleans"));
        }
        // A 64-bit integer fill value that is not representable as that 64-bit integer type (e.g.
        // out-of-range or float) would be rounded before chunk fill comparison.
        if matches!(array.data_type, DataType::U64 | DataType::I64)
            && let Some(fill) =
                document(".zarray").map(|m| m["fill_value"].clone()).or_else(|| document("zarr.json").map(|m| m["fill_value"].clone()))
            && let Value::Number(n) = fill
            && array.integer_fill.is_none()
            && let Some(f) = array.fill
            && n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)) != Some(f as i128)
        {
            return Err(unsupported("its fill value is an integer that a float cannot hold exactly"));
        }
        // Rows stored south first are read north-up: a block's rows would be written in the other order.
        let (_, source) = open_node_with::<false>(&node, &[], false)?;
        if source.levels.first().is_some_and(|l| l.south_up) {
            return Err(unsupported("its rows are stored south first (read north-up)"));
        }
        // The samples and the codecs of a chunk, then those of a shard around its chunks.
        let plain = |p: &Pipeline| {
            p.order.is_none()
                && !p.fortran
                && p.little_endian
                && p.stored.is_none_or(|s| s == Stored::Type(array.data_type))
                && p.steps.is_empty()
        };
        let p = &array.pipeline;
        let (chunks, shard, inner) = match &p.shard {
            Some(s) => {
                if !plain(p) || !p.codecs.is_empty() || !s.index_checksum || s.index_at_start || s.inner.shard.is_some() {
                    return Err(unsupported("its shards are not of the kind terrio writes (an index at the end, with a checksum)"));
                }
                (s.chunks.clone(), Some(array.chunks.clone()), &s.inner)
            }
            None => (array.chunks.clone(), None, p),
        };
        if !plain(inner) {
            return Err(unsupported("its samples are big-endian, transposed, or stored as another type"));
        }
        let codec = match inner.codecs[..] {
            [] => None,
            [Codec::Zlib] => Some((Codec::Zlib, 6)),
            [Codec::Gzip] => Some((Codec::Gzip, 6)),
            [Codec::Zstd] => Some((Codec::Zstd, 1)),
            [Codec::Lz4] => Some((Codec::Lz4, 1)),
            _ => return Err(unsupported("its chunks are compressed other than by zlib, gzip, zstd or LZ4, or filtered")),
        };
        // The store's root is the directory of the array's node or one above it.
        let (root, key) = array.node.store_and_key();
        // A chunk that is a link would send its bytes to the file it names: what cannot be listed counts as one.
        fn has_link(dir: &Path) -> std::io::Result<bool> {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() || (kind.is_dir() && has_link(&entry.path())?) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        // The path given may itself be a link, as for any output; the array's directory inside it may not (read_dir follows a link).
        let mut inside = Path::new(root).to_path_buf();
        for part in key.split('/').filter(|p| !p.is_empty()) {
            inside.push(part);
            match std::fs::symlink_metadata(&inside) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(unsupported("its array's directory is a symbolic link, which a chunk written there would follow"));
                }
                Ok(_) => {}
                Err(e) => return Err(unsupported(&format!("its directories cannot all be listed, to check for symbolic links ({e})"))),
            }
        }
        match has_link(&inside) {
            Ok(false) => {}
            Ok(true) => return Err(unsupported("it holds a symbolic link, which a chunk written there would follow")),
            Err(e) => return Err(unsupported(&format!("its directories cannot all be listed, to check for symbolic links ({e})"))),
        }
        let (mut shape, mut documents) = (array.shape.clone(), Vec::new());
        let (root_node, root_str) = (Node::local(Path::new(root)), root);
        let root = Destination::new(Path::new(root));
        let array_dir = if key.is_empty() { root.clone() } else { root.join(key)? };
        if grow > 0 {
            if nd != 3 {
                return Err(unsupported("its array has no band dimension (a raster of one band is stored without one)"));
            }
            if array.shape[0].checked_add(grow).is_none_or(|n| n > MAX_BANDS) {
                return Err(unsupported(&format!("it would hold more than {MAX_BANDS} bands, which terrio does not read")));
            }
            // Each group above the array, up to the store's root: a reader takes coordinates from any of them, and
            // a group below the root is itself a store whose consolidated metadata the append would leave stale.
            let bands = array.dims.first().filter(|d| !d.is_empty());
            let (mut own, mut above) = (array.node.name(), array.node.parent());
            while let Some(g) = above {
                if bands.is_some_and(|d| other_array_has_dimension(&g, &own, d)) {
                    return Err(unsupported("another array of its group has the dimension of its bands, and would be left short"));
                }
                let dir = Path::new(root_str).join(g.store_and_key().1);
                let consolidated = std::fs::symlink_metadata(dir.join(".zmetadata")).is_ok()
                    || crate::memfs::read(&dir.join("zarr.json"))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                        .is_some_and(|m| !m["consolidated_metadata"].is_null());
                if g.parent().is_some() && consolidated {
                    return Err(unsupported("a group above its array holds consolidated metadata, which would be left stale"));
                }
                (own, above) = (g.name(), g.parent());
            }
            // The one document written outside the array's directory, checked for links above.
            if std::fs::symlink_metadata(Path::new(root_str).join(".zmetadata")).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(unsupported("its consolidated metadata is a symbolic link, which the new shape would be written through"));
            }
            // Read as it is: the store's own nodes hide it.
            let group =
                crate::memfs::read(&Path::new(root_str).join("zarr.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            if group.is_some_and(|g| !g["consolidated_metadata"].is_null()) {
                return Err(unsupported("its group holds consolidated metadata, which would be left stale"));
            }
            shape[0] += grow;
            let new_bands = shape[0];
            // The colour interpretation of each band, as a new raster of several bands has it.
            let grown = |attrs: &mut Value| -> bool {
                match attrs.get_mut("COLOR_INTERPRETATION").and_then(Value::as_array_mut) {
                    Some(colors) => {
                        colors.resize(new_bands, json!("Undefined"));
                        true
                    }
                    None => false,
                }
            };
            // Each document as it is, with the new shape: a store's own order (the array's, then the consolidated
            // metadata that readers open first).
            let prefix = if key.is_empty() { String::new() } else { format!("{key}/") };
            // One that cannot be read as consolidated metadata is left as it is.
            let mut consolidated = if version == Version::V2 {
                root_node.json(".zmetadata").ok().flatten().filter(|c| c["metadata"].is_object())
            } else {
                None
            };
            if array.node.json(".zarray")?.is_some() {
                let mut doc = array.node.json(".zarray")?.unwrap_or_default();
                doc["shape"][0] = json!(new_bands);
                let mut attrs = array.node.json(".zattrs")?.unwrap_or_else(|| json!({}));
                let colors = grown(&mut attrs);
                if let Some(c) = consolidated.as_mut() {
                    c["metadata"][format!("{prefix}.zarray")] = doc.clone();
                    if colors {
                        c["metadata"][format!("{prefix}.zattrs")] = attrs.clone();
                    }
                }
                documents.push((array_dir.join(".zarray")?, doc));
                if colors {
                    documents.push((array_dir.join(".zattrs")?, attrs));
                }
                documents.extend(consolidated.map(|c| root.join(".zmetadata").map(|d| (d, c))).transpose()?);
            } else {
                let mut doc = array.node.json("zarr.json")?.unwrap_or_default();
                doc["shape"][0] = json!(new_bands);
                if doc["attributes"].is_object() {
                    grown(&mut doc["attributes"]);
                }
                documents.push((array_dir.join("zarr.json")?, doc));
            }
        }
        let documents =
            documents.into_iter().map(|(file, doc)| (file, serde_json::to_string_pretty(&doc).unwrap_or_default().into_bytes())).collect();
        Ok(Self {
            dir,
            array_dir,
            documents,
            version,
            compressor: (codec, Value::Null, None),
            shape,
            chunks,
            data_type: array.data_type,
            fill: array.fill,
            integer_fill: array.integer_fill,
            shard,
            levels: Vec::new(),
            removed: std::sync::RwLock::new(false),
            finished: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
            existing: true,
            zarr_format: if document(".zarray").is_some() { 2 } else { 3 },
            // Zarr v3 documents may have no `attributes`.
            attributes: if array.attrs.is_object() { array.attrs.clone() } else { json!({}) },
            dimension_names: array.dims.clone(),
        })
    }

    /// The attributes of the array of a store opened with [`ZarrWriter::open`], as JSON (an object, empty when it has none).
    pub fn attributes(&self) -> String {
        self.attributes.to_string()
    }

    /// The array's dimension names of a store opened with [`ZarrWriter::open`] or [`ZarrWriter::append`], as its
    /// metadata has them (empty when it has none).
    pub fn dimension_names(&self) -> &[String] {
        &self.dimension_names
    }

    /// The Zarr format of the store: 2 or 3.
    pub fn zarr_format(&self) -> u8 {
        self.zarr_format
    }

    /// The data type of the array.
    pub fn data_type(&self) -> DataType {
        self.data_type
    }

    /// The chunk shape of the array, as `(bands, rows, columns)`.
    pub fn chunk_shape(&self) -> [usize; 3] {
        raster_shape(&self.chunks)
    }

    /// The shape of the units a block is made of, as `(bands, rows, columns)`: the array's shards (`SHARD_SIZE`), or
    /// its chunks without shards, at most the array's extent (a shard past the array is the array rounded up to
    /// chunks). A block is a multiple of it along each dimension (but at the array's edge).
    pub fn block_shape(&self) -> [usize; 3] {
        let [b, y, x] = raster_shape(self.shard.as_deref().unwrap_or(&self.chunks));
        let [bands, rows, cols] = raster_shape(&self.shape);
        [b.min(bands), y.min(rows), x.min(cols)]
    }

    /// Writes the chunks of a block of `shape` `(bands, rows, columns)` at `offset`, its samples band-major, each band
    /// row-major, in the writer's data type. Blocks are independent: they may be written in any order and at the same time.
    ///
    /// # Errors
    /// When the block is not made of whole units of [`block_shape`](ZarrWriter::block_shape), chunks or shards (it
    /// starts on such a boundary, and ends on one or at the array's edge), lies beyond the array, or does not match
    /// the data type or the number of samples; in an object store, after [`ZarrWriter::finish`]. A failed write may
    /// leave some of the block's chunks (or shards) written.
    pub fn write_block(&self, offset: [usize; 3], shape: [usize; 3], data: &RasterData) -> Result<()> {
        let skip = 3 - self.shape.len();
        if offset[..skip].iter().any(|o| *o != 0) || shape[..skip].iter().any(|n| *n != 1) {
            return Err(Error::InvalidArgument("the array has one band".into()));
        }
        let (offset, shape) = (&offset[skip..], &shape[skip..]);
        if data.data_type() != self.data_type || data.len() != shape.iter().product::<usize>() {
            return Err(Error::InvalidArgument(format!(
                "a block of {shape:?} {:?} samples is not {} samples of {:?}",
                data.data_type(),
                shape.iter().product::<usize>(),
                self.data_type
            )));
        }
        // Whole shards: a shard is written at once, from the chunks it holds.
        let (unit, units) = match &self.shard {
            Some(shard) => (shard, "shards"),
            None => (&self.chunks, "chunks"),
        };
        for d in 0..shape.len() {
            let (start, n, chunk, size) = (offset[d], shape[d], unit[d], self.shape[d]);
            let end = start.saturating_add(n);
            if n == 0 || start % chunk != 0 || end > size || (end % chunk != 0 && end != size) {
                return Err(Error::InvalidArgument(format!(
                    "a block of {n} at {start} along dimension {d} is not made of whole {units} of {chunk} in {size}"
                )));
            }
        }
        let removed = self.removed.read().unwrap_or_else(|e| e.into_inner());
        if *removed {
            return Err(Error::InvalidArgument("the store was removed".into()));
        }
        // Readers may already open the store, and would read the fill value for a chunk whose upload fails.
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::InvalidArgument(
                "no block is written to a store once `finish` was called on an object store, nor after `stop`".into(),
            ));
        }
        // Overviews written before this block are stale until `finish` writes them again.
        if !self.levels.is_empty() {
            self.finished.store(false, std::sync::atomic::Ordering::Release);
        }
        let origin: Vec<usize> = offset.iter().zip(&self.chunks).map(|(o, c)| o / c).collect();
        let block = NewArray {
            shape,
            chunks: &self.chunks,
            data_type: self.data_type,
            data: Samples::Typed(data),
            fill: self.fill,
            dims: Value::Null,
            attrs: Value::Null,
            shard: self.shard.as_deref(),
        };
        write_chunks_with_fill(&self.array_dir, &block, self.integer_fill, &self.compressor, self.version, &origin)
    }

    /// Writes the overviews of `OVERVIEW_LEVELS`, once every block is written: each from the level above it, read
    /// back from the store a strip of rows at a time, so that no level is held whole. Without overviews, there is
    /// nothing to write. In an object store, this writes the metadata documents, which make the objects a store.
    ///
    /// # Errors
    /// When the store was removed, or a level cannot be read or written (some of its chunks may be written).
    pub fn finish(&self) -> Result<()> {
        self.finish_reading(None, None)
    }

    /// [`ZarrWriter::finish`], computing `per_read` rows of a level from each read of the level above (by
    /// default, as many as about 64 MB of it holds), and writing each level in strips of `strip` rows rounded up to
    /// whole chunk or shard rows (by default, about 64 MB, or one chunk or shard row when that is larger).
    fn finish_reading(&self, per_read: Option<usize>, strip: Option<usize>) -> Result<()> {
        if self.dir.is_remote() {
            // The blocks being written (which hold a shared guard) end before the documents are sent.
            let _none = self.removed.write().unwrap_or_else(|e| e.into_inner());
            self.closed.store(true, std::sync::atomic::Ordering::Release);
        }
        let removed = self.removed.read().unwrap_or_else(|e| e.into_inner());
        if *removed {
            return Err(Error::InvalidArgument("the store was removed".into()));
        }
        self.dir.with_options(|| self.write_overviews(per_read, strip))?;
        self.documents.iter().try_for_each(|(file, bytes)| file.write(bytes.clone()))?;
        self.finished.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Writes the chunks of the overviews: see [`ZarrWriter::finish_reading`].
    fn write_overviews(&self, per_read: Option<usize>, strip: Option<usize>) -> Result<()> {
        for (k, level) in self.levels.iter().enumerate() {
            let above = if k == 0 { &self.array_dir } else { &self.levels[k - 1].array_dir };
            let above = read_array(&above.reader(&self.documents)?)?;
            let step = &level.step;
            let ((w, h), (aw, ah)) = (step.size, step.above);
            let nd = level.shape.len();
            let chunk_rows = level.chunks[nd - 2];
            // About 64 MB of values, counted as 8-byte values, a whole number of chunk rows, or of shard
            // rows (a shard is written at once): at least one.
            let unit_rows = level.shard.as_ref().map_or(chunk_rows, |s| s[nd - 2]);
            let rows = match strip {
                Some(n) => n.max(1).div_ceil(unit_rows) * unit_rows,
                None => crate::ops::strips::strip_rows(w, step.bands, 8, Some(unit_rows)),
            };
            // The rows of a strip are computed a few at a time, each from about 64 MB of the level above
            // (its rows as read, and as samples), however many of its rows an overview row needs: whole
            // chunk rows of it, so that each of its chunks is decoded once.
            let above_chunks = if k == 0 { &self.chunks } else { &self.levels[k - 1].chunks };
            let above_rows = crate::ops::strips::strip_rows(aw, step.bands, 16, Some(above_chunks[nd - 2]));
            // An averaged level asked for by default is computed in whole chunk rows of its average
            // ([`Step::chunk_rows`]), as many at once as `per_read` holds: a read of any rows holds the source
            // rows of every chunk row it touches, so cut anywhere else they were read twice. The rest of the
            // last one waits in `kept`.
            let by_default = per_read.is_none();
            let per_read = per_read.unwrap_or((above_rows * h / ah.max(1)).max(1));
            // So that a chunk of the level above taller than a chunk row is not decoded for each.
            let aligned = if by_default { step.chunk_rows().map(|unit| unit * (per_read / unit).max(1)) } else { None };
            // Rows `y0..y0 + m` of the level (every band), from the rows of the level above they need.
            let compute = |y0: usize, m: usize| -> Result<RasterData> {
                let need =
                    step.needed(y0..y0 + m).ok_or_else(|| Error::InvalidData(format!("overview rows {y0}..{} read no row", y0 + m)))?;
                let (mut start, mut region) = (vec![0, need.start, 0], vec![step.bands, need.len(), aw]);
                if nd == 2 {
                    start.remove(0);
                    region.remove(0);
                }
                #[cfg(test)]
                OVERVIEW_READS.lock().unwrap().push((above.node.display().to_string(), need.clone()));
                let held = le_samples(self.data_type, &read_region(&above, &start, &region)?);
                step.rows(&held, need.start, y0..y0 + m)
            };
            let mut kept: Option<(usize, usize, RasterData)> = None;
            for y in (0..h).step_by(rows) {
                let n = rows.min(h - y);
                let data = if let Some(unit) = aligned {
                    // The chunk rows the strip touches: their first row, their number of rows and their samples.
                    let mut pieces: Vec<(usize, usize, RasterData)> = Vec::new();
                    let mut y0 = y;
                    while y0 < y + n {
                        let (c0, c1) = (y0 / unit * unit, ((y0 / unit + 1) * unit).min(h));
                        pieces.push(match kept.take() {
                            Some(piece) if piece.0 == c0 => piece,
                            _ => (c0, c1 - c0, compute(c0, c1 - c0)?),
                        });
                        y0 = c1;
                    }
                    let taken = |c0: usize, m: usize| y.max(c0) - c0..(y + n).min(c0 + m) - c0;
                    let data = if let [(c0, m, _)] = pieces[..] {
                        if taken(c0, m) == (0..m) { Some(pieces.remove(0).2) } else { None }
                    } else {
                        None
                    };
                    let data = data.unwrap_or_else(|| {
                        let parts: Vec<_> = pieces.iter().map(|(c0, m, d)| (taken(*c0, *m), d, *m)).collect();
                        band_rows(self.data_type, step.bands, w, n, &parts)
                    });
                    // Only a chunk row that goes on into the next strip is kept.
                    kept = pieces.pop().filter(|(c0, m, _)| c0 + m > y + n);
                    data
                } else {
                    let mut parts = Vec::new();
                    for y0 in (y..y + n).step_by(per_read) {
                        let m = per_read.min(y + n - y0);
                        parts.push((m, compute(y0, m)?));
                    }
                    if parts.len() == 1 {
                        parts.remove(0).1
                    } else {
                        let parts: Vec<_> = parts.iter().map(|(m, d)| (0..*m, d, *m)).collect();
                        band_rows(self.data_type, step.bands, w, n, &parts)
                    }
                };
                let mut block = vec![step.bands, n, w];
                let mut origin = vec![0, y / chunk_rows, 0];
                if nd == 2 {
                    block.remove(0);
                    origin.remove(0);
                }
                let array = NewArray {
                    shape: &block,
                    chunks: &level.chunks,
                    data_type: self.data_type,
                    data: Samples::Typed(&data),
                    fill: self.fill,
                    dims: Value::Null,
                    attrs: Value::Null,
                    shard: level.shard.as_deref(),
                };
                write_chunks_with_fill(&level.array_dir, &array, self.integer_fill, &self.compressor, self.version, &origin)?;
            }
        }
        Ok(())
    }

    /// Takes no more blocks, after a failure, once the blocks being written have ended: a block that ends later (a
    /// computation's other threads) would overwrite what is written next, a retry.
    pub fn stop(&self) {
        let _none = self.removed.write().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Removes the store, after a failure that leaves it incomplete (the writer is then of no use): once the
    /// blocks being written have ended, and no other is written.
    ///
    /// # Errors
    /// When part of the store could not be removed (it is left; no block is written to it after this call), or
    /// it was removed before: a second call removes nothing, not even a store made at the path since. The objects
    /// sent to an object store are always left.
    pub fn remove(&self) -> Result<()> {
        if self.existing {
            return Err(Error::InvalidArgument("a store that existed before is not removed".into()));
        }
        let mut removed = self.removed.write().unwrap_or_else(|e| e.into_inner());
        if *removed {
            return Err(Error::InvalidArgument("the store was already removed".into()));
        }
        *removed = true;
        self.dir.remove_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `AUTO` levels are the automatic levels of an overview build: the loop it replaced, for
    /// sizes around each power of two and the 256 limit, and for huge ones.
    #[test]
    fn auto_overview_levels_halve_until_256_pixels() {
        let old = |cols: usize, rows: usize| {
            let mut out = Vec::new();
            let mut f = 2;
            while cols.max(rows).div_ceil(f / 2) > 256 {
                out.push(f);
                f *= 2;
            }
            out
        };
        let edges = [0, 1, 2, 255, 256, 257, 511, 512, 513, 1023, 1024, 1025, 65_536, 1 << 40, usize::MAX / 4];
        let sizes: Vec<usize> = (1..=5000).step_by(7).chain(edges).collect();
        for &c in &sizes {
            for &r in sizes.iter().step_by(5).chain(&edges) {
                assert_eq!(overview_factors("AUTO", c, r).unwrap(), old(c, r), "{c}x{r}");
                assert_eq!(overview_factors("auto", r, c).unwrap(), old(r, c), "{r}x{c}");
            }
        }
        assert_eq!(overview_factors("AUTO", 1000, 300).unwrap(), vec![2, 4]);
    }

    /// A local store is read while every thread of the pool waits for a lock the reading thread
    /// holds (a raster shared with the pool's tasks): the read does not wait for the pool.
    #[test]
    #[cfg(unix)]
    fn a_local_store_is_read_while_the_pool_waits_for_the_readers_lock() {
        crate::par::alone(30, || {
            crate::set_max_threads(4).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.zarr").to_str().unwrap().to_string();
            let raster = crate::Raster::new(crate::RasterConfig {
                cols: 64,
                rows: 64,
                bands: 1,
                data_type: crate::DataType::U8,
                ..Default::default()
            });
            let options = crate::RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::Zarr),
                creation_options: vec![("BLOCKSIZE".into(), "16,16".into())],
                ..Default::default()
            };
            crate::write_raster_dataset(&crate::RasterDataset::new(raster, false), &path, &options).unwrap();
            let reader = std::sync::Mutex::new(crate::open_raster_lazy(&path).unwrap());
            let mut held = reader.lock().unwrap();
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| crate::par::map_range(4 * crate::par::threads(), |_| drop(reader.lock())));
                std::thread::sleep(std::time::Duration::from_millis(200));
                let read = held.read();
                drop(held);
                waiting.join().unwrap();
                read.unwrap().raster.cols == 64
            })
        });
    }

    /// Threads of the pool help a reader while another thread's call works on the pool, as the
    /// writer's does in a conversion: the reader does not decode every chunk alone.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn the_pool_helps_decode_chunks_while_another_thread_uses_it() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        crate::par::alone(30, || {
            crate::set_max_threads(4).unwrap();
            let (held, release) = (AtomicUsize::new(0), AtomicBool::new(false));
            let decoding = AtomicUsize::new(0);
            let calls: Vec<AtomicUsize> = (0..8).map(|_| AtomicUsize::new(0)).collect();
            std::thread::scope(|s| {
                // Two of the four threads are kept at work until the chunks are decoded.
                s.spawn(|| {
                    crate::par::map_range_coarse(2, |_| {
                        held.fetch_add(1, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                    })
                });
                while held.load(Ordering::SeqCst) < 2 {
                    std::thread::yield_now();
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                let decoded = at_most(8, 4, |i| {
                    calls[i].fetch_add(1, Ordering::SeqCst);
                    // The first three chunks are decoded at once: by the reader and the two others.
                    decoding.fetch_add(1, Ordering::SeqCst);
                    while decoding.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                    if std::time::Instant::now() < deadline { Ok(()) } else { Err(bad("no thread came to help")) }
                });
                release.store(true, Ordering::SeqCst);
                decoded.unwrap();
            });
            calls.iter().all(|c| c.load(Ordering::SeqCst) == 1)
        });
    }

    /// A thread keeps the allocations of the chunk buffers it releases for the next chunk: the
    /// smallest that holds the size asked, at most [`SPARE_BUFFERS`] of them, none over
    /// [`SPARE_KEPT`], each empty.
    #[test]
    fn spare_chunk_buffers_are_reused_and_bounded() {
        while spare(0).is_some() {}
        let (small, large) = (Vec::<u8>::with_capacity(1 << 10), Vec::<u8>::with_capacity(1 << 16));
        let (small_at, large_at) = (small.as_ptr(), large.as_ptr());
        recycle(small);
        recycle(large);
        assert!(spare(1 << 17).is_none());
        let mut got = spare(1 << 9).unwrap();
        assert_eq!(got.as_ptr(), small_at, "the smallest buffer that holds the size");
        assert!(got.is_empty());
        got.extend_from_slice(&[7; 100]);
        recycle(got);
        assert!(spare(1 << 12).is_some_and(|b| b.as_ptr() == large_at));
        while spare(0).is_some() {}
        recycle(Vec::with_capacity(SPARE_KEPT + 1));
        recycle(Vec::new());
        assert!(spare(0).is_none(), "a buffer over the cap, or without capacity, is not kept");
        for i in 0..SPARE_BUFFERS + 2 {
            recycle(Vec::with_capacity((i + 1) << 10));
        }
        let kept = std::iter::from_fn(|| spare(0)).map(|b| b.capacity()).collect::<Vec<_>>();
        assert_eq!(kept.len(), SPARE_BUFFERS);
        assert!(kept.iter().all(|&c| c >= 3 << 10), "the smallest are dropped: {kept:?}");
    }

    /// A chunk is fetched into a buffer that the chunk before it left, of its size or up to twice as
    /// large, else into one of its own length: not one grown by doubling, beside spares never used.
    #[cfg(remote)]
    #[test]
    fn a_chunk_is_fetched_into_a_spare_buffer_of_about_its_size() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let (server, _) = crate::http::test_server(data.clone());
        let url = crate::http::Remote::Url(format!("{server}/0.0"));
        let fetch = || crate::http::ObjectFetcher::new().get(&url, crate::http::ByteRange::Whole).unwrap().unwrap();
        while spare(0).is_some() {}
        let own = fetch();
        assert_eq!((own.capacity(), &own), (data.len(), &data));
        for (capacity, reused) in [(100_000, true), (200_000, true), (99_999, false), (200_001, false)] {
            while spare(0).is_some() {}
            let before = vec![0xAA; capacity];
            let at = before.as_ptr();
            recycle(before);
            let got = fetch();
            assert_eq!(got, data);
            assert_eq!(got.as_ptr() == at, reused, "a spare of {capacity} bytes");
            assert_eq!(spare(0).is_none(), reused, "one that is not used is kept");
        }
        recycle(Vec::with_capacity(1 << 10));
        assert!(spare_near(0).is_none(), "a response of no declared length");
        assert!(spare(0).is_some(), "leaves the spares");
    }

    /// Chunks decoded and read through a thread's spare buffers give the bytes of those read
    /// through fresh ones, whatever stale bytes a spare holds.
    #[test]
    fn decoding_into_a_spare_buffer_gives_the_same_bytes() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let packed = zrip::compress(&data, 3).unwrap();
        while spare(0).is_some() {}
        let fresh = decompress(&Codec::Zstd, packed.clone(), data.len()).unwrap();
        assert_eq!(fresh, data);
        recycle(vec![0xAA; data.len() + 4096]);
        let reused = decompress(&Codec::Zstd, packed, data.len()).unwrap();
        assert_eq!(reused, data);
        recycle(reused);
        assert_eq!(decompress(&Codec::Crc32c, [data.as_slice(), &[0; 4]].concat(), data.len()).unwrap(), data);
    }

    /// `proj:projjson` with a NUL (`\u0000`) in its name (EPSG:32631's PROJ 9.8.1 PROJJSON without its code) is
    /// read as without it: the WKT built from it has the name cut at the NUL.
    #[test]
    fn a_projjson_with_a_nul_in_its_name_is_read() {
        // EPSG:32631's PROJ 9.8.1 PROJJSON without its code, so that it is read through WKT.
        let data: serde_json::Value = serde_json::from_str(include_str!("../../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(data["projjson"]["projjson"].as_str().unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("id");
        let plain = v.to_string();
        v["name"] = "WGS\0 84 / UTM zone 31N".into();
        let text = v.to_string();
        assert!(text.contains(r"WGS\u0000 84"), "{text}");
        let crs = |t: &str| {
            let a = serde_json::json!({ "proj:projjson": serde_json::from_str::<serde_json::Value>(t).unwrap() });
            proj_crs::<true>(&a).map(|c| crate::crs::SpatialRef::from_raster_crs(&c).to_proj4())
        };
        assert!(crs(&plain).flatten().is_some());
        assert_eq!(crs(&text), crs(&plain));
    }

    /// The EPSG:32631 PROJJSON of the CRS test data, without its code, so that it is read
    /// through WKT.
    fn utm31_projjson_without_code() -> serde_json::Value {
        let data: serde_json::Value = serde_json::from_str(include_str!("../../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let mut pj: serde_json::Value = serde_json::from_str(data["projjson"]["projjson"].as_str().unwrap()).unwrap();
        pj.as_object_mut().unwrap().remove("id");
        pj
    }

    /// The PROJ string of a CRS found.
    fn proj4_of(c: Option<CrsInfo>) -> Option<String> {
        crate::crs::SpatialRef::from_raster_crs(&c.expect("a CRS")).to_proj4()
    }

    /// A `proj:code` terrio cannot resolve leaves the `proj:epsg`, `proj:wkt2` or
    /// `proj:projjson` beside it to be read, as each reads alone.
    #[test]
    fn an_unresolved_proj_code_falls_back_to_the_other_proj_keys() {
        let unresolved = "NOPE:1";
        assert!(crate::crs::SpatialRef::parse_literal(unresolved).is_err());
        assert_eq!(proj_crs::<true>(&serde_json::json!({ "proj:code": unresolved })), None);
        let pj = utm31_projjson_without_code();
        let wkt = crate::crs::SpatialRef::from_epsg(32631).unwrap().to_wkt().unwrap();
        for (key, value) in [("proj:epsg", serde_json::json!(32631)), ("proj:wkt2", serde_json::json!(wkt)), ("proj:projjson", pj)] {
            let alone = proj_crs::<true>(&serde_json::json!({ key: value.clone() }));
            assert!(alone.is_some(), "{key}");
            let beside = proj_crs::<true>(&serde_json::json!({ "proj:code": unresolved, key: value }));
            assert_eq!(beside, alone, "{key}");
            assert!(proj4_of(beside).is_some_and(|p| p.contains("+zone=31")), "{key}");
        }
        // A `proj:epsg` terrio does not know falls through as well.
        assert!(crate::crs::SpatialRef::from_epsg(1).is_err());
        let after_epsg = proj_crs::<true>(&serde_json::json!({ "proj:epsg": 1, "proj:wkt2": wkt }));
        assert_eq!(after_epsg, proj_crs::<true>(&serde_json::json!({ "proj:wkt2": wkt })));
        assert!(proj4_of(after_epsg).is_some_and(|p| p.contains("+zone=31")));
    }

    /// An empty `proj:wkt2` beside an unresolved `proj:code` names no CRS, so that the group's is
    /// read, and is skipped without a warning.
    #[test]
    fn an_empty_proj_wkt2_gives_way_to_the_group_crs_without_a_warning() {
        let array = serde_json::json!({ "proj:code": "NOPE:1", "proj:wkt2": " " });
        let (crs, warnings) = crate::warnings::capture(|| proj_crs::<true>(&array));
        assert_eq!(crs, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        let group = serde_json::json!({ "proj:code": "EPSG:32631" });
        let g = geozarr::<true>(&[&array, &group], |_, _| None);
        assert_eq!(g.crs, proj_crs::<true>(&group));
        assert!(proj4_of(g.crs).is_some_and(|p| p.contains("+zone=31")));
    }

    /// An unreadable `proj:wkt2` gives way to the `proj:projjson` beside it, or, with none, to the
    /// group's CRS, with a warning. Alone, it is not used when it has no CRS definition's form:
    /// WKT whose root is not a CRS keyword or whose brackets do not close, or an authority code, a
    /// PROJ string or PROJJSON, which terrio reads elsewhere but are not WKT. With that form (a
    /// root the CRS engine does not list, #1292, or a definition it refuses), it is kept as an
    /// unknown CRS, as GDAL may read it: without a code, also when it declares one (an `ID` or
    /// `AUTHORITY` node), which is not identified from a definition the engine refuses.
    #[test]
    fn an_unreadable_proj_wkt2_is_kept_only_in_a_crs_definition_form() {
        let pj = utm31_projjson_without_code();
        let group = serde_json::json!({ "proj:code": "EPSG:32631" });
        let projjson_text = pj.to_string();
        let not_wkt = ["not wkt", "EPSG:32631", "+proj=utm +zone=31 +datum=WGS84 +units=m +no_defs", projjson_text.as_str()];
        // A root the CRS engine does not list yet (#1292): once it does, it reads this one, which
        // then leaves this list.
        let time_crs = "TIMECRS[\"GPS time\",TDATUM[\"Time origin\",TIMEORIGIN[1980-01-01]],CS[temporal,1],AXIS[\"time (T)\",future],TIMEUNIT[\"day\",86400.0]]";
        // Definitions declaring EPSG:32631 that the CRS engine refuses: roots it does not list, and
        // one nested deeper than its WKT reader allows.
        let time_crs_with_id = "TIMECRS[\"t\",ID[\"EPSG\",32631]]";
        let fitted_cs = "FITTED_CS[\"x\",PARAM_MT[\"Affine\"],PROJCS[\"y\",AUTHORITY[\"EPSG\",\"32631\"]],AUTHORITY[\"EPSG\",\"32631\"]]";
        let deep = format!("PROJCS[\"x\",{}AUTHORITY[\"EPSG\",\"32631\"]{}]", "FOO[".repeat(200), "]".repeat(200));
        let kept_inputs = [time_crs, " PROJCRS[\"x\"] ", time_crs_with_id, fitted_cs, deep.as_str()];
        let refused_inputs = ["PROJCRS[\"x\",BASEGEOGCRS[", "FOO[\"x\"]", "PROJCRS[\"x\"] trailing"].into_iter().chain(not_wkt);
        for unreadable in kept_inputs.into_iter().chain(refused_inputs) {
            let kept = kept_inputs.contains(&unreadable);
            // Each input given to the CRS engine (shaped as WKT) is one it refuses. The others
            // never reach it: it reads some of them (`EPSG:32631`) elsewhere.
            assert!(!kept || wkt_shaped(unreadable), "{unreadable}");
            if wkt_shaped(unreadable) {
                assert!(crate::crs::SpatialRef::parse_literal(unreadable).is_err(), "{unreadable}");
            }
            let alone = serde_json::json!({ "proj:wkt2": unreadable });
            let (crs, warnings) = crate::warnings::capture(|| proj_crs::<true>(&alone));
            let expected = if kept { "Zarr: proj:wkt2 kept as an unknown CRS (" } else { "Zarr: proj:wkt2 not used (" };
            assert!(warnings.len() == 1 && warnings[0].starts_with(expected), "{unreadable}: {warnings:?}");
            if kept {
                let crs = crs.expect(unreadable);
                assert_eq!((crs.epsg, crs.wkt.as_deref()), (None, Some(unreadable.trim())), "{unreadable}");
            } else {
                assert_eq!(crs, None, "{unreadable}");
            }
            let beside = serde_json::json!({ "proj:wkt2": unreadable, "proj:projjson": pj.clone() });
            let (crs, warnings) = crate::warnings::capture(|| proj_crs::<true>(&beside));
            assert_eq!(crs, proj_crs::<true>(&serde_json::json!({ "proj:projjson": pj.clone() })), "{unreadable}");
            assert!(warnings.len() == 1 && warnings[0].starts_with("Zarr: proj:wkt2 not used ("), "{unreadable}: {warnings:?}");
            let (g, warnings) = crate::warnings::capture(|| geozarr::<true>(&[&alone, &group], |_, _| None));
            assert_eq!(g.crs, proj_crs::<true>(&group), "{unreadable}");
            assert!(warnings.len() == 1 && warnings[0].starts_with("Zarr: proj:wkt2 not used ("), "{unreadable}: {warnings:?}");
        }
    }

    /// A `proj:wkt2` that opens with a byte-order mark reads as it does without one, as a vector
    /// driver's stored definition does: readable, kept as an unknown CRS, or, a mark alone, empty.
    #[test]
    fn a_proj_wkt2_opening_with_a_byte_order_mark_reads_as_without_it() {
        let wkt = crate::crs::SpatialRef::from_epsg(32631).unwrap().to_wkt().unwrap();
        let time_crs = "TIMECRS[\"GPS time\",TDATUM[\"Time origin\",TIMEORIGIN[1980-01-01]],CS[temporal,1],AXIS[\"time (T)\",future],TIMEUNIT[\"day\",86400.0]]";
        for text in [wkt.as_str(), time_crs] {
            let plain = crate::warnings::capture(|| proj_crs::<true>(&serde_json::json!({ "proj:wkt2": text })));
            for marked in [format!("\u{feff}{text}"), format!(" \u{feff} {text}")] {
                let read = crate::warnings::capture(|| proj_crs::<true>(&serde_json::json!({ "proj:wkt2": marked })));
                assert_eq!(read, plain, "{marked:?}");
            }
            assert!(plain.0.is_some(), "{text}");
        }
        assert!(
            proj4_of(proj_crs::<true>(&serde_json::json!({ "proj:wkt2": format!("\u{feff}{wkt}") })))
                .is_some_and(|p| p.contains("+zone=31"))
        );
        let (crs, warnings) = crate::warnings::capture(|| proj_crs::<true>(&serde_json::json!({ "proj:wkt2": "\u{feff}" })));
        assert_eq!(crs, None);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// The warning for an unreadable `proj:wkt2` shows the line breaks, control codes and format
    /// controls of the attribute it quotes as spaces: a terminal escape or a bidi override in the
    /// store's metadata does not reach the output.
    #[test]
    fn the_proj_wkt2_warning_quotes_control_characters_as_spaces() {
        let hostile = "PROJCRS[\"a\u{1b}[31mb\nc\u{202e}d\u{7}\"";
        for text in [hostile.to_string(), format!("FOO[{hostile}]")] {
            let (_, warnings) = crate::warnings::capture(|| proj_crs::<true>(&serde_json::json!({ "proj:wkt2": text })));
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(!warnings[0].chars().any(|c| c.is_control() || c == '\u{202e}'), "{:?}", warnings[0]);
        }
    }

    /// The warning for an unreadable `proj:wkt2` quotes at most the start of a long attribute.
    #[test]
    fn the_proj_wkt2_warning_quotes_the_start_of_a_long_attribute() {
        let long = format!("FOO[\"{}\"]", "x".repeat(50_000));
        let (crs, warnings) = crate::warnings::capture(|| proj_crs::<true>(&serde_json::json!({ "proj:wkt2": long })));
        assert_eq!(crs, None);
        assert!(
            !warnings.is_empty() && warnings.iter().all(|w| w.chars().count() < 300),
            "{:?}",
            warnings.iter().map(|w| w.len()).collect::<Vec<_>>()
        );
    }

    /// Writes the array `key` of a store: elements numbered in C order, in chunks of `chunks`, with the
    /// elements past the edge 0.
    fn write_numbered(root: &Path, v2: bool, key: &str, dims: &[&str], shape: &[usize], chunks: &[usize]) {
        let dir = root.join(key);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |file: &str, v: Value| std::fs::write(dir.join(file), v.to_string()).unwrap();
        if v2 {
            write(".zattrs", json!({"_ARRAY_DIMENSIONS": dims}));
            write(
                ".zarray",
                json!({"zarr_format": 2, "shape": shape, "chunks": chunks, "dtype": "<i4", "compressor": null, "fill_value": 0,
                    "order": "C", "filters": null}),
            );
        } else {
            write(
                "zarr.json",
                json!({"zarr_format": 3, "node_type": "array", "shape": shape, "data_type": "int32", "fill_value": 0,
                    "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": chunks}},
                    "chunk_key_encoding": {"name": "default"}, "dimension_names": dims, "attributes": {},
                    "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}),
            );
        }
        let grid: Vec<usize> = shape.iter().zip(chunks).map(|(n, c)| n.div_ceil(*c)).collect();
        for chunk in 1..=grid.iter().product() {
            let at = band_index(&grid, chunk);
            let values = (1..=chunks.iter().product()).flat_map(|e| {
                let place: Vec<usize> = band_index(chunks, e).iter().zip(&at).zip(chunks).map(|((e, a), c)| a * c + e).collect();
                let inside = place.iter().zip(shape).all(|(p, n)| p < n);
                let value = place.iter().zip(shape).fold(0, |v, (p, n)| v * n + p);
                (if inside { value as i32 } else { 0 }).to_le_bytes()
            });
            let at: Vec<String> = at.iter().map(usize::to_string).collect();
            let file = if v2 { dir.join(at.join(".")) } else { dir.join("c").join(at.join("/")) };
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, values.collect::<Vec<u8>>()).unwrap();
        }
    }

    /// Runs `f` until it misses no object, fetching them from `store` in between.
    fn fetching<T>(objects: &crate::sparse::SparseObjects, store: &Path, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        for _ in 0..32 {
            let result = f();
            if !objects.has_missing() {
                return result;
            }
            for (key, range) in objects.missing() {
                let part = |file: Vec<u8>| match range {
                    Range::Whole => file,
                    Range::At(offset, n) => file.into_iter().skip(offset as usize).take(n as usize).collect(),
                    Range::Suffix(n) => file[file.len().saturating_sub(n as usize)..].to_vec(),
                };
                objects.insert(&key, range, std::fs::read(store.join(&key)).ok().map(part));
            }
        }
        panic!("the fetches do not converge");
    }

    /// An Icechunk repository is read from the files the caller fetches as it is from its directory, in
    /// either version of the format, whether its name says what it is or not, its arrays in chunks and in
    /// shards. An array it does not have is an error, and so are files that are no store.
    #[test]
    fn a_repository_is_read_from_the_files_the_caller_fetches() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/icechunk");
        let open = |files: &str, name: &str, key: &str| {
            let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
            let store = data.join(files);
            let array = fetching(&objects, &store, || ZarrArray::open_objects_epsg_only(objects.clone(), name, key));
            (objects, store, array)
        };
        for version in ["v1", "v2"] {
            for name in ["dem.icechunk", "dem"] {
                for key in ["dem", "more/sharded", "/dem"] {
                    let whole = crate::open_raster(&format!("ZARR:\"{}\":/{key}", data.join(version).display())).unwrap().raster;
                    let (objects, store, array) = open(version, name, key);
                    let mut array = array.unwrap();
                    let r = &array.header().raster;
                    assert_eq!((r.cols, r.rows, r.bands, &r.data_type), (whole.cols, whole.rows, whole.bands, &whole.data_type));
                    let (all, corner) = (crate::Window::full(whole.cols, whole.rows), crate::Window::new(30, 30, 5, 4));
                    let read = fetching(&objects, &store, || array.read(all, &[])).unwrap().to_f64_vec();
                    assert_eq!(read, whole.data.to_f64_vec(), "{version} {name} {key}");
                    let lazy = || crate::LazyRaster::from_zarr_objects(objects.clone(), name, key);
                    let mut lazy = fetching(&objects, &store, lazy).unwrap();
                    let part = fetching(&objects, &store, || lazy.read_window(corner, &Default::default())).unwrap();
                    let expected: Vec<f64> = (30..34).flat_map(|y| (30..35).map(move |x| y * whole.cols + x)).map(|i| read[i]).collect();
                    assert_eq!(part.raster.data.to_f64_vec(), expected);
                }
            }
            let (_, _, absent) = open(version, "dem.icechunk", "absent");
            assert!(absent.is_err(), "{version}");
        }
        for name in ["none", "none.icechunk"] {
            let error = open("absent", name, "dem").2.err().unwrap().to_string();
            assert_eq!(error, format!("Zarr: no Zarr metadata at {name}/dem"));
        }
        // Virtual chunks outside the repository are refused without opening an external client.
        let (objects, store, web) = open("virtual", "virtual.icechunk", "web");
        let mut web = web.unwrap();
        let all = crate::Window::full(web.header().raster.cols, web.header().raster.rows);
        let err = fetching(&objects, &store, || web.read(all, &[])).unwrap_err().to_string();
        assert!(
            err.contains("outside the repository")
                && (err.contains("caller-fetched stores do not read") || err.contains("this build does not read")),
            "{err}"
        );
    }

    /// Positions after the name of an array fix its first dimensions other than x and y, and the others
    /// are its bands: read whole, by window, by pixel and from objects the caller fetches, in either
    /// version of the format, for any order of the dimensions and any number of positions.
    #[test]
    fn positions_after_the_name_of_an_array_fix_its_first_dimensions() {
        let cases: &[(&[&str], &[usize])] = &[
            (&["y", "x"], &[4, 5]),
            (&["t", "y", "x"], &[3, 4, 5]),
            (&["y", "t", "x"], &[4, 3, 5]),
            (&["y", "x", "t"], &[4, 5, 3]),
            (&["t", "z", "y", "x"], &[2, 3, 4, 5]),
            (&["t", "y", "z", "x"], &[2, 4, 3, 5]),
            (&["u", "t", "z", "y", "x"], &[2, 3, 2, 4, 5]),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (n, &(dims, shape)) in cases.iter().enumerate() {
            for (v2, whole) in [(true, true), (true, false), (false, true), (false, false)] {
                let store = dir.path().join(format!("{n}_{v2}_{whole}.zarr"));
                let chunks: Vec<usize> = shape.iter().map(|&n| if whole { n } else { 2 }).collect();
                write_numbered(&store, v2, "g/a", dims, shape, &chunks);
                let group = if v2 {
                    (".zgroup", json!({"zarr_format": 2}))
                } else {
                    ("zarr.json", json!({"zarr_format": 3, "node_type": "group"}))
                };
                for of in [store.clone(), store.join("g")] {
                    std::fs::write(of.join(group.0), group.1.to_string()).unwrap();
                }
                let axis = |name: &str| dims.iter().position(|d| *d == name).unwrap();
                let (y, x) = (axis("y"), axis("x"));
                let others: Vec<usize> = (0..dims.len()).filter(|&d| d != y && d != x).collect();
                for count in 0..=others.len() {
                    // The last position of the first dimension, then the one before in the next...
                    let at: Vec<usize> = others[..count].iter().enumerate().map(|(k, &d)| shape[d] - 1 - k % 2).collect();
                    let suffix: String = at.iter().map(|i| format!(":{i}")).collect();
                    let sizes: Vec<usize> = others[count..].iter().map(|&d| shape[d]).collect();
                    let bands: usize = sizes.iter().product();
                    let value = |band: usize, row: usize, col: usize| {
                        let mut place = vec![0; dims.len()];
                        let along = at.iter().copied().chain(band_index(&sizes, band));
                        others.iter().zip(along).for_each(|(&d, i)| place[d] = i);
                        (place[y], place[x]) = (row, col);
                        place.iter().zip(shape).fold(0, |v, (p, n)| v * n + p) as f64
                    };
                    let expected = |bands: &[usize], rows: &[usize], cols: &[usize]| -> Vec<f64> {
                        let pixels = |b| rows.iter().flat_map(move |&r| cols.iter().map(move |&c| value(b, r, c)));
                        bands.iter().flat_map(|&b| pixels(b)).collect()
                    };
                    let all: Vec<usize> = (1..=bands).collect();
                    let last_first: Vec<usize> = (1..=bands).rev().collect();
                    let window = crate::Window::new(1, 1, 3, 2);
                    for name in [format!("ZARR:\"{}\":/g/a{suffix}", store.display()), format!("ZARR:{}:/g/a{suffix}", store.display())] {
                        let read = crate::open_raster(&name).unwrap().raster;
                        assert_eq!((read.cols, read.rows, read.bands), (5, 4, bands), "{name}");
                        assert_eq!(read.data.to_f64_vec(), expected(&all, &[0, 1, 2, 3], &[0, 1, 2, 3, 4]), "{name}");
                        let mut lazy = crate::open_raster_lazy(&name).unwrap();
                        assert_eq!(lazy.band_count(), bands, "{name}");
                        let options = crate::WindowOptions { bands: last_first.clone(), overview: None };
                        let part = lazy.read_window(window, &options).unwrap().raster.data;
                        assert_eq!(part.to_f64_vec(), expected(&last_first, &[1, 2], &[1, 2, 3]), "{name}");
                        let pixels = lazy.read_sampled(&[0, 4], &[3], &options).unwrap().unwrap();
                        assert_eq!(pixels.to_f64_vec(), expected(&last_first, &[3], &[0, 4]), "{name}");
                    }
                    let key = format!("g/a{suffix}");
                    let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
                    let read = fetching(&objects, &store, || {
                        ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", &key)?.read(window, &last_first)
                    });
                    assert_eq!(read.unwrap().to_f64_vec(), expected(&last_first, &[1, 2], &[1, 2, 3]), "{key}");
                    let lazy = fetching(&objects, &store, || crate::LazyRaster::from_zarr_objects(objects.clone(), "s.zarr", &key));
                    assert_eq!(lazy.unwrap().band_count(), bands, "{key}");
                }
            }
        }
    }

    /// The coordinates of a dimension are the values and the attributes of the array of its name, in the
    /// group of the array or the nearest above, whatever its type and chunks, at positions of the array
    /// too. None when there is none of its size; an error for a dimension it does not have, for text, for
    /// a chunk that is cut short.
    #[test]
    fn coordinates_are_those_of_the_array_named_as_the_dimension() {
        let dir = tempfile::tempdir().unwrap();
        for v2 in [true, false] {
            let store = dir.path().join(format!("{v2}.zarr"));
            let coordinate = |key: &str, size: usize, chunk: usize, dtype: (&str, &str), values: &[u8], attributes: Value| {
                let path = store.join(key);
                let mut attributes = attributes;
                let metadata = if v2 {
                    if attributes.is_object() {
                        attributes["_ARRAY_DIMENSIONS"] = json!([key.rsplit('/').next()]);
                    }
                    json!({"zarr_format": 2, "shape": [size], "chunks": [chunk], "dtype": dtype.0, "compressor": null, "fill_value": 0,
                        "order": "C", "filters": null})
                } else {
                    let mut m = json!({"zarr_format": 3, "node_type": "array", "shape": [size], "data_type": dtype.1, "fill_value": 0,
                        "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [chunk]}},
                        "chunk_key_encoding": {"name": "default"},
                        "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]});
                    if attributes.is_object() {
                        m["attributes"] = attributes.clone();
                    }
                    m
                };
                std::fs::create_dir_all(path.join("c")).unwrap();
                std::fs::write(path.join(if v2 { ".zarray" } else { "zarr.json" }), metadata.to_string()).unwrap();
                if v2 && attributes.is_object() {
                    std::fs::write(path.join(".zattrs"), attributes.to_string()).unwrap();
                }
                for (i, part) in values.chunks(chunk * values.len() / size.next_multiple_of(chunk)).enumerate() {
                    std::fs::write(path.join(if v2 { i.to_string() } else { format!("c/{i}") }), part).unwrap();
                }
            };
            let dims = ["time", "step", "bare", "level", "name", "cut", "none", "y", "x"];
            write_numbered(&store, v2, "g/a", &dims, &[3, 2, 1, 2, 2, 2, 2, 4, 5], &[3, 2, 1, 2, 2, 2, 2, 4, 5]);
            for group in [store.clone(), store.join("g")] {
                let (file, metadata) = if v2 {
                    (".zgroup", json!({"zarr_format": 2}))
                } else {
                    ("zarr.json", json!({"zarr_format": 3, "node_type": "group"}))
                };
                std::fs::write(group.join(file), metadata.to_string()).unwrap();
            }
            let units = json!({"units": "seconds since 1970-01-01", "calendar": "proleptic_gregorian"});
            let times = [1_766_707_200i64, 1_766_728_800, 1_766_750_400];
            let bytes: Vec<u8> = times.iter().chain(&[0]).flat_map(|t| t.to_le_bytes()).collect();
            coordinate("g/time", 3, 2, ("<i8", "int64"), &bytes, units.clone());
            // The nearest array is taken, so this root array is shadowed by g/time.
            coordinate("time", 3, 3, ("<f8", "float64"), &[0; 24], json!({}));
            let steps: Vec<u8> = [0.5f32, 6.0].iter().flat_map(|t| t.to_le_bytes()).collect();
            coordinate("step", 2, 1, ("<f4", "float32"), &steps, json!({"units": "hours"}));
            // An array without attributes metadata still yields an empty JSON object.
            coordinate("bare", 1, 1, ("<f8", "float64"), &42.0f64.to_le_bytes(), Value::Null);
            // An array of another size is not treated as coordinates.
            coordinate("level", 5, 5, ("|u1", "uint8"), &[1; 5], json!({}));
            coordinate("name", 2, 2, ("<U1", "string"), &[0; 8], json!({}));
            coordinate("cut", 2, 2, ("<f8", "float64"), &[0; 9], json!({}));
            for key in ["g/a", "g/a:1:0"] {
                let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
                let array = fetching(&objects, &store, || ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", key)).unwrap();
                let sizes: Vec<usize> = array.dimensions().iter().map(|d| d.1).collect();
                assert_eq!(
                    (array.dimensions().iter().map(|d| d.0).collect::<Vec<_>>(), sizes),
                    (dims.to_vec(), vec![3, 2, 1, 2, 2, 2, 2, 4, 5])
                );
                let read = |name: &str| fetching(&objects, &store, || array.coordinates(name));
                let (values, attributes) = read("time").unwrap().unwrap();
                assert_eq!(values, times.map(|t| t as f64), "{key}, v2 {v2}");
                let attributes: Value = serde_json::from_str(&attributes).unwrap();
                assert_eq!((&attributes["units"], &attributes["calendar"]), (&units["units"], &units["calendar"]));
                assert_eq!(read("step").unwrap().unwrap().0, [0.5, 6.0]);
                assert_eq!(read("bare").unwrap().unwrap(), (vec![42.0], "{}".to_string()));
                assert_eq!((read("level").unwrap(), read("none").unwrap()), (None, None));
                assert_eq!(read("absent").unwrap_err().to_string(), "Zarr: the array has no dimension 'absent'");
                assert!(read("name").is_err() && read("cut").is_err(), "{key}, v2 {v2}");
            }
        }
    }

    /// A read of an array of bands whose chunks do not have its dimensions is an error, as that of an array
    /// of rows and columns: the array itself, or a level of a multiscales layout.
    #[test]
    fn chunks_without_the_dimensions_of_the_array_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        for (name, n) in [("0", 8), ("1", 4), ("2", 2)] {
            write_numbered(&store, false, name, &["t", "y", "x"], &[2, n, n], &[1, 2, 2]);
        }
        let metadata = std::fs::read_to_string(store.join("1/zarr.json")).unwrap();
        std::fs::write(store.join("1/zarr.json"), metadata.replace("\"chunk_shape\":[1,2,2]", "\"chunk_shape\":[]")).unwrap();
        let attributes = json!({"multiscales": {"layout": [{"asset": "0"}, {"asset": "1"}, {"asset": "2"}]}});
        let group = json!({"zarr_format": 3, "node_type": "group", "attributes": attributes});
        std::fs::write(store.join("zarr.json"), group.to_string()).unwrap();
        let mut lazy = crate::open_raster_lazy(&format!("ZARR:\"{}\":/0", store.display())).unwrap();
        assert!(metadata.contains("\"chunk_shape\":[1,2,2]"));
        assert_eq!(lazy.overviews(), [(4, 4), (2, 2)]);
        let level = |i| crate::WindowOptions { bands: vec![1], overview: Some(i) };
        let refused = "chunk shape and array shape differ in rank";
        assert!(lazy.read_window(crate::Window::full(4, 4), &level(0)).err().unwrap().to_string().contains(refused));
        assert!(lazy.read_window(crate::Window::full(2, 2), &level(1)).is_ok());
        let mut array = crate::open_raster_lazy(&format!("ZARR:\"{}\":/1", store.display())).unwrap();
        let read = array.read_window(crate::Window::full(4, 4), &Default::default());
        assert!(read.err().unwrap().to_string().contains(refused));
    }

    /// The levels of a multiscales layout are read at the positions of the array.
    #[test]
    fn overviews_are_read_at_the_positions_of_the_array() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        write_numbered(&store, false, "0", &["t", "z", "y", "x"], &[2, 3, 4, 4], &[1, 2, 2, 2]);
        write_numbered(&store, false, "1", &["t", "z", "y", "x"], &[2, 3, 2, 2], &[1, 2, 2, 2]);
        let attributes = json!({"multiscales": {"layout": [{"asset": "0"}, {"asset": "1"}]}});
        let group = json!({"zarr_format": 3, "node_type": "group", "attributes": attributes});
        std::fs::write(store.join("zarr.json"), group.to_string()).unwrap();
        for (positions, band, first) in [(":1:2", 1, 20), (":1", 3, 20), ("", 6, 20), (":0:1", 1, 4)] {
            let mut lazy = crate::open_raster_lazy(&format!("ZARR:\"{}\":/0{positions}", store.display())).unwrap();
            assert_eq!(lazy.overviews(), [(2, 2)], "{positions}");
            let options = crate::WindowOptions { bands: vec![band], overview: Some(0) };
            let read = lazy.read_window(crate::Window::full(2, 2), &options).unwrap().raster.data;
            assert_eq!(read.to_f64_vec(), (first..first + 4).map(f64::from).collect::<Vec<_>>(), "{positions}");
            // And from objects the caller fetches.
            let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
            let key = format!("0{positions}");
            let open = || ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", &key);
            let mut array = fetching(&objects, &store, open).unwrap();
            assert_eq!(array.overviews(), [(2, 2)], "{positions}");
            let window = crate::Window::new(1, 0, 1, 2);
            let read = fetching(&objects, &store, || array.read_overview(0, window, &[band])).unwrap();
            assert_eq!(read.to_f64_vec(), [f64::from(first + 1), f64::from(first + 3)], "{positions}");
            assert!(array.read_overview(0, crate::Window::full(4, 4), &[band]).is_err());
            let absent = array.read_overview(1, window, &[band]).unwrap_err().to_string();
            assert_eq!(absent, "Zarr: the array has no overview 1");
            let overflow = array.read_overview(usize::MAX, window, &[band]).unwrap_err().to_string();
            assert_eq!(overflow, format!("Zarr: the array has no overview {}", usize::MAX));
        }
    }

    /// Too many positions, one past a dimension, and one that is no number are errors; an array whose own
    /// name ends as positions do is read by it; an array of more bands than are read names its dimensions
    /// in its error, and is read at a position.
    #[test]
    fn positions_an_array_does_not_have_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        write_numbered(&store, false, "a", &["t", "z", "y", "x"], &[2, 3, 4, 5], &[2, 3, 4, 5]);
        write_numbered(&store, false, "flat", &["y", "x"], &[4, 5], &[4, 5]);
        std::fs::write(store.join("zarr.json"), json!({"zarr_format": 3, "node_type": "group"}).to_string()).unwrap();
        let open = |array: &str| {
            let name = format!("ZARR:\"{}\":/{array}", store.display());
            let whole = crate::open_raster(&name).map(|r| r.raster.bands).map_err(|e| e.to_string());
            assert_eq!(whole, crate::open_raster_lazy(&name).map(|r| r.band_count()).map_err(|e| e.to_string()), "{array}");
            let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
            let fetched = fetching(&objects, &store, || crate::LazyRaster::from_zarr_objects(objects.clone(), "s.zarr", array));
            assert_eq!(fetched.map(|r| r.band_count()).ok(), whole.clone().ok(), "{array}");
            whole
        };
        assert_eq!(open("a:1:2"), Ok(1));
        assert_eq!(open("a:1:2:0").unwrap_err(), "Zarr: too many positions (3) for the dimensions other than x and y: t (2), z (3)");
        assert_eq!(open("flat:0").unwrap_err(), "Zarr: too many positions (1) for the dimensions other than x and y: none");
        assert_eq!(open("a:2").unwrap_err(), "Zarr: position 2 is past the 2 of dimension t");
        assert_eq!(open("a:1:3").unwrap_err(), "Zarr: position 3 is past the 3 of dimension z");
        for absent in [
            "a:-1:0",
            "a:x",
            "a:",
            "a::",
            "a:1:",
            "a:1:2:",
            "a::1:2",
            "a:1::2",
            "a:+1:2",
            "a: 1:2",
            "missing:1",
            "a:99999999999999999999999",
        ] {
            assert!(open(absent).is_err(), "{absent}");
        }
        #[cfg(not(windows))]
        {
            write_numbered(&store, false, "2026-12-26T00:00", &["t", "y", "x"], &[3, 4, 5], &[3, 4, 5]);
            assert_eq!(open("2026-12-26T00:00"), Ok(3));
        }
        write_numbered(&store, false, "long", &["t", "z", "y", "x"], &[1, 1, 1, 1], &[1, 1, 1, 1]);
        let metadata = std::fs::read_to_string(store.join("long/zarr.json")).unwrap();
        std::fs::write(store.join("long/zarr.json"), metadata.replace("\"shape\":[1,1,1,1]", "\"shape\":[3997,61,1,1]")).unwrap();
        let error = open("long").unwrap_err();
        assert!(error.ends_with("such as long:0:0, of its dimensions t (3997), z (61)"), "{error}");
        assert_eq!((open("long:3996"), open("long:3996:60")), (Ok(61), Ok(1)));
        std::fs::write(store.join("long/zarr.json"), metadata.replace("\"shape\":[1,1,1,1]", "\"shape\":[61,70000,1,1]")).unwrap();
        let error = open("long:5").unwrap_err();
        assert!(error.ends_with("such as long:5:0, of its dimensions t (61), z (70000)"), "{error}");
        write_numbered(&store, false, "g/long", &["t", "z", "y", "x"], &[1, 1, 1, 1], &[1, 1, 1, 1]);
        std::fs::write(store.join("g/zarr.json"), json!({"zarr_format": 3, "node_type": "group"}).to_string()).unwrap();
        std::fs::write(store.join("g/long/zarr.json"), metadata.replace("\"shape\":[1,1,1,1]", "\"shape\":[3997,61,1,1]")).unwrap();
        let error = open("g/long").unwrap_err();
        assert!(error.ends_with("such as g/long:0:0, of its dimensions t (3997), z (61)"), "{error}");
        let root_array = dir.path().join("root.zarr");
        write_numbered(&root_array, false, "", &["t", "z", "y", "x"], &[1, 1, 1, 1], &[1, 1, 1, 1]);
        std::fs::write(root_array.join("zarr.json"), metadata.replace("\"shape\":[1,1,1,1]", "\"shape\":[3997,61,1,1]")).unwrap();
        let error = crate::open_raster_lazy(&format!("ZARR:\"{}\"", root_array.display())).map(|_| ()).unwrap_err().to_string();
        assert!(error.ends_with("such as /:0:0, of its dimensions t (3997), z (61)"), "{error}");
        assert_eq!(crate::open_raster_lazy(&format!("ZARR:\"{}\":/:0:0", root_array.display())).unwrap().band_count(), 1);
        let name = format!("ZARR:\"{}\":/a:1", store.display());
        let error = crate::multidim::open(&name).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("without positions"), "{error}");
    }

    /// Selecting a position near `usize::MAX` in a chunked array does not overflow chunk-end
    /// intersection checks in whole, window, or sampled reads.
    #[test]
    fn positions_near_usize_max_read_whole_window_and_sampled() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        let array_dir = store.join("a");
        std::fs::create_dir_all(&array_dir).unwrap();
        std::fs::write(store.join("zarr.json"), json!({"zarr_format": 3, "node_type": "group"}).to_string()).unwrap();
        let shape = [usize::MAX, 2, 2];
        let meta = json!({
            "zarr_format": 3, "node_type": "array", "shape": shape, "data_type": "int32", "fill_value": 0,
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [2, 2, 2]}},
            "chunk_key_encoding": {"name": "default"}, "dimension_names": ["t", "y", "x"], "attributes": {},
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]
        });
        std::fs::write(array_dir.join("zarr.json"), meta.to_string()).unwrap();
        let last = usize::MAX - 1;
        let chunk_file = array_dir.join(format!("c/{}/0/0", last / 2));
        std::fs::create_dir_all(chunk_file.parent().unwrap()).unwrap();
        let vals: [i32; 8] = [11, 12, 13, 14, 21, 22, 23, 24];
        let bytes: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        std::fs::write(chunk_file, bytes).unwrap();
        let expected: Vec<f64> = vals[(last % 2) * 4..(last % 2 + 1) * 4].iter().map(|&v| f64::from(v)).collect();
        let name = format!("ZARR:\"{}\":/a:{last}", store.display());
        let whole = crate::open_raster(&name).unwrap().raster;
        assert_eq!(whole.data.to_f64_vec(), expected);
        let mut lazy = crate::open_raster_lazy(&name).unwrap();
        let opts = crate::WindowOptions { bands: vec![1], overview: None };
        let one = lazy.read_window(crate::Window::new(1, 1, 1, 1), &opts).unwrap().raster.data;
        assert_eq!(one.to_f64_vec(), vec![expected[3]]);
        let full = lazy.read_window(crate::Window::full(2, 2), &opts).unwrap().raster.data;
        assert_eq!(full.to_f64_vec(), expected);
        let sampled = lazy.read_sampled(&[0, 1], &[1], &opts).unwrap().unwrap();
        assert_eq!(sampled.to_f64_vec(), vec![expected[2], expected[3]]);
    }

    /// The bands at a position keep their own color, of the list the array has for all its bands.
    #[test]
    fn bands_at_a_position_have_their_own_color() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        write_numbered(&store, true, "a", &["t", "band", "y", "x"], &[2, 3, 4, 5], &[2, 3, 4, 5]);
        std::fs::write(store.join(".zgroup"), json!({"zarr_format": 2}).to_string()).unwrap();
        let colors = ["Red", "Green", "Blue", "Cyan", "Magenta", "Yellow"];
        let attributes = json!({"_ARRAY_DIMENSIONS": ["t", "band", "y", "x"], "COLOR_INTERPRETATION": colors});
        std::fs::write(store.join("a/.zattrs"), attributes.to_string()).unwrap();
        for (positions, expected) in [("", &colors[..]), (":1", &colors[3..]), (":0:1", &colors[1..2]), (":1:2", &colors[5..])] {
            let lazy = crate::open_raster_lazy(&format!("ZARR:\"{}\":/a{positions}", store.display())).unwrap();
            let read: Vec<_> = lazy.header().band_metadata.iter().map(|b| b.color_interp.clone().unwrap()).collect();
            assert_eq!(read, expected, "{positions}");
        }
    }

    /// Positions after the name of a group whose array is read: nothing is asked for a node named with
    /// them, which a server may refuse.
    #[test]
    fn positions_of_the_array_of_a_group_ask_for_no_node_named_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("s.zarr");
        write_numbered(&store, true, "g/0", &["t", "y", "x"], &[3, 4, 5], &[3, 4, 5]);
        std::fs::write(store.join(".zgroup"), json!({"zarr_format": 2}).to_string()).unwrap();
        std::fs::write(store.join("g/.zgroup"), json!({"zarr_format": 2}).to_string()).unwrap();
        std::fs::write(store.join("g/.zattrs"), json!({"multiscales": {"layout": [{"asset": "0"}]}}).to_string()).unwrap();
        let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
        let mut asked = Vec::new();
        let opened = loop {
            let opened = ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", "g:2");
            if !objects.has_missing() {
                break opened.unwrap();
            }
            for (key, range) in objects.missing() {
                objects.insert(&key, range, std::fs::read(store.join(&key)).ok());
                asked.push(key);
            }
        };
        assert_eq!(opened.header().raster.bands, 1);
        assert!(!asked.iter().any(|key| key.contains(':')), "{asked:?}");

        // A malformed metadata document at the stripped path surfaces its parse error instead of
        // falling back to probing a node named with the positions.
        std::fs::create_dir_all(store.join("bad")).unwrap();
        std::fs::write(store.join("bad/.zgroup"), "{not json").unwrap();
        let objects = std::sync::Arc::new(crate::sparse::SparseObjects::new());
        let mut asked = Vec::new();
        let err = loop {
            let result = ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", "bad:2");
            if !objects.has_missing() {
                break result.err().unwrap().to_string();
            }
            for (key, range) in objects.missing() {
                objects.insert(&key, range, std::fs::read(store.join(&key)).ok());
                asked.push(key);
            }
        };
        assert!(err.contains("not valid JSON"), "{err}");
        assert!(!asked.iter().any(|key| key.contains(':')), "{asked:?}");
    }

    /// The projected grids of a product that names its CRS on its root group have it, at any depth, in
    /// either version of the format and spelling of the name, with the CRS engine or without. Not a grid
    /// of latitudes and longitudes, nor one that has its own CRS, and a code that names none gives none.
    #[test]
    fn projected_grids_have_the_crs_the_root_group_of_their_product_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |file: &str, v: Value| {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, v.to_string()).unwrap();
        };
        let arrays = [
            ("b04", json!(["y", "x"]), json!({}), true),
            ("a/r10m/b04", json!(["y", "x"]), json!({}), true),
            ("a/angles", json!(["angle", "y", "x"]), json!({}), true),
            ("a/aod", json!(["latitude", "longitude"]), json!({}), false),
            ("a/rows", json!(["rows", "columns"]), json!({}), false),
            ("own", json!(["y", "x"]), json!({"proj:code": "EPSG:32631"}), false),
        ];
        for (v2, name, code) in [
            (true, "horizontal_crs_code", "EPSG:32637"),
            (true, "horizontal_CRS_code", "EPSG:32637"),
            (false, "horizontal_crs_code", "EPSG:32637"),
            (false, "horizontal_crs_code", "unknown"),
        ] {
            let attrs = json!({"other_metadata": {name: code}});
            if v2 {
                write(".zgroup", json!({"zarr_format": 2}));
                write(".zattrs", attrs);
            } else {
                for file in [".zattrs", ".zgroup"] {
                    std::fs::remove_file(root.join(file)).ok();
                }
                write("zarr.json", json!({"zarr_format": 3, "node_type": "group", "attributes": attrs}));
            }
            for (key, dims, own, named) in &arrays {
                let shape = vec![2; dims.as_array().unwrap().len()];
                if v2 {
                    let mut attrs = own.clone();
                    attrs["_ARRAY_DIMENSIONS"] = dims.clone();
                    write(&format!("{key}/.zattrs"), attrs);
                    write(
                        &format!("{key}/.zarray"),
                        json!({"zarr_format": 2, "shape": shape, "chunks": shape, "dtype": "<u2", "compressor": null,
                            "fill_value": 0, "order": "C", "filters": null}),
                    );
                } else {
                    std::fs::remove_dir_all(root.join(key)).ok();
                    write(
                        &format!("{key}/zarr.json"),
                        json!({"zarr_format": 3, "node_type": "array", "shape": shape, "data_type": "uint16", "fill_value": 0,
                            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": shape}},
                            "chunk_key_encoding": {"name": "default"}, "dimension_names": dims, "attributes": own,
                            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}),
                    );
                }
                let expected = if *key == "own" { Some(32631) } else { (*named && code != "unknown").then_some(32637) };
                let what = format!("{key}, {name} {code}, v2 {v2}");
                let node = Node::local(root).join(key);
                let crs = |header: RasterDataset| header.raster.crs;
                let (full, lean) =
                    (crs(open_node_with::<true>(&node, &[], false).unwrap().0), crs(open_node_with::<false>(&node, &[], false).unwrap().0));
                assert_eq!((full.epsg, full.wkt.is_some()), (expected, expected.is_some()), "{what}");
                assert_eq!((lean.epsg, lean.wkt), (expected, None), "{what}");
            }
        }
    }

    /// The root group's attributes are not asked from a server for its CRS: a request more, which fails the
    /// opening where the server refuses what it does not have. With consolidated metadata they are known.
    #[test]
    fn the_crs_a_root_group_names_costs_no_request() {
        use crate::sparse::SparseObjects;
        let array = json!({"zarr_format": 2, "shape": [2, 2], "chunks": [2, 2], "dtype": "<u2", "compressor": null,
            "fill_value": 0, "order": "C", "filters": null});
        let documents = json!({
            ".zgroup": {"zarr_format": 2},
            ".zattrs": {"other_metadata": {"horizontal_crs_code": "EPSG:32637"}},
            "g/h/i/a/.zarray": array,
            "g/h/i/a/.zattrs": {"_ARRAY_DIMENSIONS": ["y", "x"]},
        });
        for consolidated in [false, true] {
            let objects = std::sync::Arc::new(SparseObjects::new());
            let mut asked = Vec::new();
            let opened = loop {
                let opened = ZarrArray::open_objects_epsg_only(objects.clone(), "s.zarr", "g/h/i/a");
                if !objects.has_missing() {
                    break opened.unwrap();
                }
                for (key, range) in objects.missing() {
                    let document = match key.as_str() {
                        ".zmetadata" if consolidated => json!({"zarr_consolidated_format": 1, "metadata": documents}),
                        _ => documents[&key].clone(),
                    };
                    objects.insert(&key, range, (!document.is_null()).then(|| document.to_string().into_bytes()));
                    asked.push(key);
                }
            };
            assert!(!asked.iter().any(|key| key == ".zattrs"), "{asked:?}");
            assert_eq!(opened.header().raster.crs.epsg, consolidated.then_some(32637));
        }
    }

    /// Authority codes name their EPSG code in either form; other authorities name none.
    #[test]
    fn epsg_codes_of_authority_codes() {
        assert_eq!(epsg_code("EPSG:32631"), Some(32631));
        assert_eq!(epsg_code("epsg:4326"), Some(4326));
        assert_eq!(epsg_code("urn:ogc:def:crs:EPSG::3857"), Some(3857));
        assert_eq!(epsg_code("urn:ogc:def:crs:EPSG:6.6:4326"), Some(4326));
        assert_eq!(epsg_code("https://www.opengis.net/def/crs/EPSG/0/32630"), Some(32630));
        assert_eq!(epsg_code("http://www.opengis.net/def/crs/EPSG/0/4326"), Some(4326));
        assert_eq!(epsg_code("https://example.org/def/crs/EPSG/0/4326"), None);
        assert_eq!(epsg_code("https://www.opengis.net/def/crs/OGC/0/4326"), None);
        assert_eq!(epsg_code("urn:ogc:def:crs:OGC:1.3:84"), None);
        assert_eq!(epsg_code("OGC:CRS84"), None);
        assert_eq!(epsg_code("EPSG:x"), None);
        assert_eq!(proj_crs::<false>(&json!({"proj:epsg": 32630})).and_then(|c| c.epsg), Some(32630));
        assert_eq!(proj_crs::<false>(&json!({"proj:wkt2": "PROJCRS[...]"})), None);
        for attributes in [
            json!({"proj:code": "https://www.opengis.net/def/crs/EPSG/0/32630"}),
            json!({"proj:epsg": 32630}),
            json!({"proj:projjson": {"id": {"authority": "EPSG", "code": 32630}}}),
        ] {
            assert_eq!(proj_crs::<false>(&attributes).and_then(|c| c.epsg), Some(32630));
            assert_eq!(proj_crs::<true>(&attributes).and_then(|c| c.epsg), Some(32630));
        }
        for attributes in [
            json!({"url": "https://www.opengis.net/def/crs/EPSG/0/32630"}),
            json!({"projjson": {"id": {"authority": "EPSG", "code": 32630}}}),
        ] {
            assert_eq!(crs_attribute::<false>(&attributes).and_then(|c| c.epsg), Some(32630));
            assert_eq!(crs_attribute::<true>(&attributes).and_then(|c| c.epsg), Some(32630));
        }
        assert_eq!(crs_attribute::<false>(&json!({"projjson": {"id": {"authority": "EPSG", "code": 4294967296_u64}}})), None);
        for code in [json!(4294971622_u64), json!("4294971622")] {
            let attributes = json!({"proj:projjson": {"id": {"authority": "EPSG", "code": code}}});
            assert_eq!(proj_crs::<false>(&attributes), None);
            assert_eq!(proj_crs::<true>(&attributes), None);
        }
        for engine in [false, true] {
            let attributes = json!({"url": "https://example.com/crs/4326"});
            let crs = if engine { crs_attribute::<true>(&attributes) } else { crs_attribute::<false>(&attributes) };
            assert_eq!(crs, None);
        }
    }

    #[test]
    fn repeated_fill_is_n_copies_of_the_element() {
        for n in [0, 1, 2, 3, 7, 1000] {
            let fill = [1u8, 2, 3];
            assert_eq!(repeated(&fill, n, "test").unwrap(), fill.repeat(n), "n = {n}");
        }
        assert_eq!(repeated(&[0, 0], 5, "test").unwrap(), vec![0; 10]);
    }

    #[test]
    fn parallel_coordinates_keep_the_callers_chunk_policy_for_absent_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("a");
        let coordinate = dir.path().join("coordinate");
        for (path, shape, chunks) in [(&main, vec![2, 2, 1, 1], vec![2, 2, 1, 1]), (&coordinate, vec![2], vec![MAX_CHUNK_BYTES / 8 + 1])] {
            std::fs::create_dir_all(path).unwrap();
            let meta = serde_json::json!({"zarr_format":2,"shape":shape,"chunks":chunks,
                "dtype":"<f8","compressor":null,"fill_value":7,"order":"C","filters":null});
            std::fs::write(path.join(".zarray"), serde_json::to_vec(&meta).unwrap()).unwrap();
        }
        std::fs::write(main.join(".zattrs"), r#"{"_ARRAY_DIMENSIONS":["time","level","y","x"]}"#).unwrap();
        let array = read_array(&Node::local(&main)).unwrap();
        let coordinate = Node::local(&coordinate);
        // The oversized chunk is absent: only two fill values are allocated.
        for (setting, has_values) in [("YES", true), ("NO", false)] {
            let metadata = crate::config::with_options(&[("TERRIO_ZARR_ALLOW_BIG_TILE_SIZE", setting)], || {
                band_dim_metadata(&array, &[0, 1], |_| read_array(&coordinate).ok())
            });
            assert_eq!(metadata.iter().any(|(key, value)| key == "BAND_1_DIM_time_VALUE" && value == "7"), has_values);
        }
    }

    /// `ZARR_ALLOW_BIG_TILE_SIZE` is read as GDAL's `CPLTestBool` after trimming: only `NO`,
    /// `FALSE`, `OFF` and `0` (any case) refuse; an unknown word is true; an empty or blank value
    /// counts as unset, so it refuses.
    #[test]
    fn big_chunks_setting_reads_gdal_words_trimmed() {
        for key in ["TERRIO_ZARR_ALLOW_BIG_TILE_SIZE", "ZARR_ALLOW_BIG_TILE_SIZE"] {
            for (value, allowed) in [
                ("YES", true),
                ("true", true),
                ("On", true),
                ("1", true),
                ("maybe", true),
                ("2", true),
                (" yes ", true),
                ("NO", false),
                ("false", false),
                ("Off", false),
                ("0", false),
                (" no ", false),
                ("\toff\n", false),
                ("", false),
                ("  ", false),
            ] {
                assert_eq!(crate::config::with_options(&[(key, value)], big_chunks_allowed), allowed, "{key}={value:?}");
            }
        }
    }

    #[test]
    fn repeated_dimension_names_keep_each_dimensions_shape_check() {
        let dir = tempfile::tempdir().unwrap();
        let array_dir = dir.path().join("a");
        let coord_dir = dir.path().join("level");
        for (path, shape) in [(&array_dir, vec![2, 3, 1, 1]), (&coord_dir, vec![2])] {
            std::fs::create_dir_all(path).unwrap();
            let meta = serde_json::json!({"zarr_format":2,"shape":shape,"chunks":shape,
                "dtype":"<f8","compressor":null,"fill_value":null,"order":"C","filters":null});
            std::fs::write(path.join(".zarray"), serde_json::to_vec(&meta).unwrap()).unwrap();
        }
        std::fs::write(array_dir.join(".zattrs"), r#"{"_ARRAY_DIMENSIONS":["level","level","y","x"]}"#).unwrap();
        std::fs::write(coord_dir.join("0"), [10f64, 20.].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>()).unwrap();
        let array = read_array(&Node::local(&array_dir)).unwrap();
        let coordinate = Node::local(&coord_dir);
        let metadata = band_dim_metadata(&array, &[0, 1], |_| read_array(&coordinate).ok());
        // The shared coordinate has length two, so only the first dimension uses it.
        assert_eq!(metadata.iter().filter(|(name, _)| name == "BAND_1_DIM_level_VALUE").count(), 1);
    }

    #[test]
    fn numbers_bands_of_many_dimensions_as_gdal() {
        // (time 2, level 3): band 1 is (0, 0), band 2 (0, 1), band 4 (1, 0).
        assert_eq!(band_index(&[2, 3], 1), vec![0, 0]);
        assert_eq!(band_index(&[2, 3], 2), vec![0, 1]);
        assert_eq!(band_index(&[2, 3], 4), vec![1, 0]);
        assert_eq!(band_index(&[2, 3], 6), vec![1, 2]);
        assert_eq!(band_index(&[2, 3, 4], 24), vec![1, 2, 3]);
        assert_eq!(band_index(&[5], 3), vec![2]);
        assert!(band_index(&[], 1).is_empty());
    }

    #[test]
    fn blosclz_literals_and_matches() {
        // A literal run of 3 bytes, then a match of 4 bytes at distance 3.
        let stream = [2u8, b'a', b'b', b'c', (2 << 5), 2];
        assert_eq!(blosclz_decompress(&stream, 7).unwrap(), b"abcabca");
    }

    #[test]
    fn bit_unshuffles() {
        // Eight 16-bit elements 0..8 bit-shuffled: one row of 8 bits per bit of each byte.
        let elems: Vec<u16> = (0..8).map(|i| i * 3 + 1).collect();
        let mut shuffled = [0u8; 16];
        for (i, e) in elems.iter().enumerate() {
            for bit in 0..16 {
                if e >> bit & 1 == 1 {
                    let p = bit * 8 + i;
                    shuffled[p / 8] |= 1 << (p % 8);
                }
            }
        }
        let out = bit_unshuffled(&shuffled, 2, 2);
        let back: Vec<u16> = out.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(back, elems);
    }

    /// [`bit_unshuffle`] of a whole block, into a new buffer.
    fn bit_unshuffled(block: &[u8], typesize: usize, version: u8) -> Vec<u8> {
        let (mut out, mut planes) = (block.to_vec(), vec![0x5A; block.len()]);
        bit_unshuffle(&mut out, &mut planes, typesize, version, true);
        out
    }

    /// Blosc's bit unshuffle, a bit at a time, as the format describes it.
    fn bit_unshuffle_bitwise(block: &[u8], bsize: usize, typesize: usize, version: u8) -> Vec<u8> {
        let nelems = bsize / typesize;
        if version <= 2 && !nelems.is_multiple_of(8) {
            return block[..bsize].to_vec();
        }
        let n = nelems - nelems % 8;
        let mut out = vec![0u8; bsize];
        for j in 0..typesize {
            for kk in 0..8 {
                for i in 0..n {
                    let p = (j * 8 + kk) * n + i;
                    if (block[p / 8] >> (p % 8)) & 1 != 0 {
                        out[i * typesize + j] |= 1 << kk;
                    }
                }
            }
        }
        out[n * typesize..bsize].copy_from_slice(&block[n * typesize..bsize]);
        out
    }

    #[test]
    fn bit_unshuffles_as_the_bitwise_definition() {
        // Pseudo-random blocks (xorshift): element sizes 1 to 16, element counts a multiple of 8
        // or not, blocks with bytes past their last whole element, in format versions 2 and 3.
        // From 256 elements, groups of 8 rows' bytes are transposed in lanes; 808 and 811 leave
        // groups past the last whole lanes.
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        };
        for typesize in [1usize, 2, 3, 4, 8, 16] {
            for nelems in [1, 3, 7, 8, 16, 24, 64, 256, 808, 811, 1000, 4096, 4101] {
                for extra in [0, 1, typesize.saturating_sub(1)] {
                    let bsize = nelems * typesize + extra;
                    let block: Vec<u8> = (0..bsize).map(|_| next()).collect();
                    for version in [2, 3] {
                        let fast = bit_unshuffled(&block, typesize, version);
                        assert_eq!(fast, bit_unshuffle_bitwise(&block, bsize, typesize, version), "{typesize} {nelems} {extra} {version}");
                    }
                }
            }
        }
    }

    /// A chunk of blocks larger than the scratch kept (zeroed by the allocator, not kept)
    /// unshuffles each block as the bit and byte unshuffle definitions do, from stored streams.
    #[test]
    fn blosc_blocks_larger_than_the_scratch_kept_unshuffle_as_their_definition() {
        let (typesize, bsize) = (4usize, 3 << 19);
        let data: Vec<u8> = (0..2 * bsize).map(|i| (i * 31 % 251) as u8).collect();
        for shuffle in [0x04u8, 0x01] {
            // Version 2, unsplit (0x10), stored streams (each its block's size).
            let mut src = vec![2, 1, 0x10 | shuffle, typesize as u8];
            for v in [2 * bsize, bsize, 0, 24, 24 + 4 + bsize] {
                src.extend((v as u32).to_le_bytes());
            }
            for block in data.chunks(bsize) {
                src.extend((bsize as u32).to_le_bytes());
                src.extend(block);
            }
            let out = blosc_decompress(&src, 4 * bsize).unwrap();
            for (k, block) in data.chunks(bsize).enumerate() {
                let want = if shuffle == 0x04 {
                    bit_unshuffled(block, typesize, 2)
                } else {
                    // Byte `j` of element `e` is byte `j * n + e` of the block.
                    let n = bsize / typesize;
                    (0..bsize).map(|i| block[(i % typesize) * n + i / typesize]).collect()
                };
                assert!(out[k * bsize..(k + 1) * bsize] == want[..], "shuffle {shuffle:#x}, block {k}");
            }
        }
    }

    /// A shuffled Blosc chunk placed block by block into a region's rows, in any region of the
    /// chunk and with blocks ending inside a row, holds the bytes that decoding the chunk and
    /// copying it there does, and a corrupt stream is the error decoding it is.
    #[test]
    fn blosc_blocks_are_unshuffled_into_the_regions_rows() {
        let (cshape, origin) = ([5usize, 7, 6], [10usize, 0, 12]);
        let n: usize = cshape.iter().product();
        // Elements of 2, 3 (the generic interleave), 4 and 8 bytes, in blocks of 40 elements (the
        // last of 10), 64 (the last of 18) and 210 (one block): the last block of a bit-shuffled
        // chunk is not a multiple of 8 elements.
        for (size, per) in [2usize, 3, 4, 8].into_iter().flat_map(|s| [40usize, 64, 210].map(move |p| (s, p))) {
            let data: Vec<u8> = (0..n * size).map(|i| (i * 37 % 251) as u8).collect();
            // Unsplit (0x10), LZ4 (compressor 1), the streams stored (a stream as long as its block is
            // stored as it is).
            let (blocksize, nblocks) = (per * size, n.div_ceil(per));
            let chunk = |version: u8, shuffle: u8| {
                let mut src = vec![version, 1, 1 << 5 | 0x10 | shuffle, size as u8];
                for v in [n * size, blocksize, 0] {
                    src.extend((v as u32).to_le_bytes());
                }
                let mut at = 16 + 4 * nblocks;
                for b in data.chunks(blocksize) {
                    src.extend((at as u32).to_le_bytes());
                    at += 4 + b.len();
                }
                for b in data.chunks(blocksize) {
                    src.extend((b.len() as u32).to_le_bytes());
                    src.extend(b);
                }
                src
            };
            for (version, shuffle) in [(2, 0x01), (2, 0x04), (3, 0x04), (2, 0x05), (3, 0x05)] {
                let src = chunk(version, shuffle);
                assert!(blosc_places(&src, n, size));
                let decoded = blosc_decompress(&src, n * size).unwrap();
                // Bit-shuffled blocks of a size Blosc version 2 leaves as they are decode to themselves.
                if shuffle & 0x01 != 0 {
                    assert_ne!(decoded, data);
                }
                // Regions of an array holding the chunk among others: whole, inside, past its ends.
                for (start, shape) in [
                    ([10usize, 0, 12], [5usize, 7, 6]),
                    ([11, 2, 13], [3, 4, 3]),
                    ([8, 0, 10], [8, 9, 9]),
                    ([12, 6, 17], [2, 1, 3]),
                    ([0, 0, 0], [11, 3, 13]),
                ] {
                    let len: usize = shape.iter().product::<usize>() * size;
                    let mut want = vec![0xEE; len];
                    scatter(&decoded, &origin, &cshape, &mut want, &start, &shape, size);
                    let mut got = vec![0xEE; len];
                    let mut place = |first: usize, count: usize, write: &mut dyn FnMut(usize, &mut [u8])| {
                        place_elements(&origin, &cshape, (first, count), &mut got, &start, &shape, size, write)
                    };
                    blosc_place(&src, size, &mut place).unwrap();
                    assert_eq!(
                        got, want,
                        "size {size}, blocks of {per}, version {version}, shuffle {shuffle:#x}, region {start:?} {shape:?}"
                    );
                }
            }
            // A stream past the chunk's end, and a chunk cut off, are errors as when decoding the chunk.
            let src = chunk(2, 0x01);
            let mut past = src.clone();
            past[16 + 4 * nblocks..][..4].copy_from_slice(&0xFFFFu32.to_le_bytes());
            let mut none = |_: usize, _: usize, _: &mut dyn FnMut(usize, &mut [u8])| {};
            for bad_src in [&past[..], &src[..src.len() - 3]] {
                let a = blosc_place(bad_src, size, &mut none).unwrap_err().to_string();
                let b = blosc_decompress(bad_src, n * size).unwrap_err().to_string();
                assert_eq!(a, b);
            }
            // Not placed: an element other than the type, no shuffle, an unusual block size.
            assert!(!blosc_places(&src, n, size + 1) && !blosc_places(&src, n + 1, size));
            let mut plain = src.clone();
            plain[2] &= !0x01;
            assert!(!blosc_places(&plain, n, size));
            let mut odd = src.clone();
            odd[8..12].copy_from_slice(&(blocksize as u32 + 1).to_le_bytes());
            assert!(!blosc_places(&odd, n, size));
        }
    }

    /// A Blosc block split into one stream per byte of its elements is refused when its size is
    /// not a multiple of its stream count, before any stream is read, and a short stream is
    /// reported with the bytes decoded up to its end.
    #[test]
    fn blosc_split_blocks_refuse_uneven_sizes_and_short_streams() {
        // Version 2, LZ4 (compressor 1), split (no 0x10 flag), unshuffled; one block.
        let chunk = |typesize: u8, size: u32, streams: &[&[u8]]| {
            let mut src = vec![2, 1, 1 << 5, typesize];
            for v in [size, size, 0, 20] {
                src.extend(v.to_le_bytes());
            }
            for s in streams {
                src.extend((s.len() as u32).to_le_bytes());
                src.extend(*s);
            }
            src
        };
        // 400 bytes of 3-byte elements: 133 per stream, one byte left over.
        let e = blosc_decompress(&chunk(3, 400, &[]), 1 << 20).unwrap_err().to_string();
        assert!(e.contains("a block of 400 bytes in 3 streams"), "{e}");
        // 256 bytes of 2-byte elements: the first stream stored whole (128 bytes), the second an
        // LZ4 stream of 10 bytes.
        let short = lz4_flex::block::compress(&[7u8; 10]);
        let e = blosc_decompress(&chunk(2, 256, &[&[1u8; 128], &short]), 1 << 20).unwrap_err().to_string();
        assert!(e.contains("a block decompressing to 138 bytes, 256 expected"), "{e}");
    }

    /// Blosc Zstandard streams, one frame a block, decode into their blocks through the thread's
    /// decoder, from block to block and chunk to chunk; a stream decoding to more or fewer bytes
    /// than its block is an error.
    #[test]
    fn blosc_zstd_streams_decode_into_their_blocks() {
        // Version 2, Zstandard (compressor 4), unsplit (0x10), unshuffled; blocks of 1000 bytes.
        let chunk = |blocks: &[Vec<u8>]| {
            let frames: Vec<Vec<u8>> = blocks.iter().map(|b| zrip::compress(b, 3).unwrap()).collect();
            let mut src = vec![2, 1, 4 << 5 | 0x10, 1];
            let nbytes: usize = blocks.iter().map(Vec::len).sum();
            for v in [nbytes, 1000, 0] {
                src.extend((v as u32).to_le_bytes());
            }
            let mut at = 16 + 4 * frames.len();
            for f in &frames {
                src.extend((at as u32).to_le_bytes());
                at += 4 + f.len();
            }
            for f in &frames {
                src.extend((f.len() as u32).to_le_bytes());
                src.extend(f);
            }
            src
        };
        let blocks: Vec<Vec<u8>> = (0..3).map(|k| (0..1000).map(|i| ((i * (k + 3)) % 97 + k * 50) as u8).collect()).collect();
        for _ in 0..2 {
            assert_eq!(blosc_decompress(&chunk(&blocks), 3000).unwrap(), blocks.concat());
        }
        // The last block of 600 bytes: a leftover block.
        let tail = vec![blocks[0].clone(), blocks[1][..600].to_vec()];
        assert_eq!(blosc_decompress(&chunk(&tail), 1600).unwrap(), tail.concat());
        // One block of 1000 bytes whose frame holds 1001, then one holding 999.
        let one = |n: usize| {
            let mut src = chunk(&[vec![5u8; 1000]]);
            let frame = zrip::compress(&vec![5u8; n], 3).unwrap();
            src.truncate(20);
            src.extend((frame.len() as u32).to_le_bytes());
            src.extend(&frame);
            src
        };
        let e = blosc_decompress(&one(1001), 1000).unwrap_err().to_string();
        assert!(e.contains("zstd: a chunk decompressing to more than 1000 bytes"), "{e}");
        let e = blosc_decompress(&one(999), 1000).unwrap_err().to_string();
        assert!(e.contains("a block decompressing to 999 bytes, 1000 expected"), "{e}");
        // After frames that failed partway (cut short, or a byte of the block corrupted), the
        // thread's decoder decodes the next frames to their values.
        let whole = chunk(&blocks);
        let first = 20 + 4 * 2 + 4;
        let corrupted = {
            let mut src = whole.clone();
            for b in &mut src[first + 8..] {
                *b ^= 0x5a;
            }
            src
        };
        for bad in [&whole[..whole.len() - 7], &corrupted[..]] {
            assert!(blosc_decompress(bad, 3000).is_err());
            assert_eq!(blosc_decompress(&whole, 3000).unwrap(), blocks.concat());
            assert!(zstd_decode(&bad[first..], 3000).is_err());
            assert_eq!(zstd_decode(&zrip::compress(&blocks[2], 3).unwrap(), 1000).unwrap(), blocks[2]);
        }
    }

    /// Windows whose region is already in the window's order (north up, the bands asked one after
    /// another) are decoded into the window's values in place: missing chunks hold the fill value,
    /// edge chunks only their part inside the array, and bands asked out of order, repeated or
    /// with gaps, read through the rearranging path, agree with them.
    #[test]
    fn windows_read_in_place_hold_the_fill_and_agree_with_rearranged_reads() {
        let dir = tempfile::tempdir().unwrap();
        // 3 bands of 5 x 6 (rows x columns), chunks of 1 x 2 x 4, Int16, fill -9999; chunk (1, 0, 0)
        // and the edge chunk (2, 2, 1) stored, every other chunk missing.
        let path = dir.path().join("cube.zarr");
        std::fs::create_dir_all(&path).unwrap();
        let zarray = r#"{"zarr_format": 2, "shape": [3, 5, 6], "chunks": [1, 2, 4], "dtype": "<i2",
            "compressor": null, "fill_value": -9999, "order": "C", "filters": null}"#;
        std::fs::write(path.join(".zarray"), zarray).unwrap();
        let value = |b: usize, y: usize, x: usize| (b * 100 + y * 10 + x) as i16;
        let stored = |b: usize, cy: usize, cx: usize| -> Vec<u8> {
            (0..2).flat_map(|y| (0..4).map(move |x| (cy * 2 + y, cx * 4 + x))).flat_map(|(y, x)| value(b, y, x).to_le_bytes()).collect()
        };
        std::fs::write(path.join("1.0.0"), stored(1, 0, 0)).unwrap();
        std::fs::write(path.join("2.2.1"), stored(2, 2, 1)).unwrap();
        let want = |b: usize, y: usize, x: usize| {
            if (b == 1 && y < 2 && x < 4) || (b == 2 && y >= 4 && x >= 4) { value(b, y, x) } else { -9999 }
        };
        let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        for (x, y, width, height) in [(0, 0, 6, 5), (1, 1, 4, 4), (3, 0, 2, 5), (5, 4, 1, 1)] {
            for bands in [vec![1, 2, 3], vec![2, 3], vec![3], vec![3, 1], vec![1, 3], vec![2, 2]] {
                let w = crate::Window::new(x, y, width, height);
                let got = r.read_window(w, &crate::WindowOptions { bands: bands.clone(), overview: None }).unwrap();
                let expected: Vec<i16> = bands
                    .iter()
                    .flat_map(|&b| (y..y + height).flat_map(move |yy| (x..x + width).map(move |xx| want(b - 1, yy, xx))))
                    .collect();
                assert_eq!(got.raster.data_i16().unwrap(), &expected[..], "window {w:?}, bands {bands:?}");
            }
        }
        // A NaN fill: the missing band holds NaN read in place ([1, 2]) and rearranged ([2, 1]).
        let path = dir.path().join("nan.zarr");
        std::fs::create_dir_all(&path).unwrap();
        let zarray = r#"{"zarr_format": 2, "shape": [2, 3, 4], "chunks": [1, 3, 4], "dtype": "<f4",
            "compressor": null, "fill_value": "NaN", "order": "C", "filters": null}"#;
        std::fs::write(path.join(".zarray"), zarray).unwrap();
        std::fs::write(path.join("0.0.0"), (0..12).flat_map(|i| (i as f32 * 0.5).to_le_bytes()).collect::<Vec<u8>>()).unwrap();
        let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
        for bands in [vec![1, 2], vec![2, 1]] {
            let got =
                r.read_window(crate::Window::new(0, 0, 4, 3), &crate::WindowOptions { bands: bands.clone(), overview: None }).unwrap();
            let v = got.raster.data_f32().unwrap();
            let (first, second) = v.split_at(12);
            let (stored, missing) = if bands[0] == 1 { (first, second) } else { (second, first) };
            assert!(stored.iter().enumerate().all(|(i, x)| *x == i as f32 * 0.5), "{bands:?}: {v:?}");
            assert!(missing.iter().all(|x| x.is_nan()), "{bands:?}: {v:?}");
        }
    }

    /// A chunk is copied into a region, whole or by ranges of its elements, as one element at a time
    /// would be: for chunks and regions that share no dimension, the last, or all but the first, and
    /// for chunks stored in other orders.
    #[test]
    fn chunks_are_copied_as_one_element_at_a_time_would_be() {
        // (chunk shape, origin, region start, region shape).
        type Case = ([usize; 3], [usize; 3], [usize; 3], [usize; 3]);
        // Rows so far down that their elements' positions in the array are past the address space, as
        // those past 4 billion are in WebAssembly.
        const FAR: usize = usize::MAX / 8;
        let cases: [Case; 8] = [
            ([4, 5, 3], [4, 5, 0], [2, 3, 0], [9, 11, 3]), // the bands last, whole
            ([4, 5, 3], [4, 5, 0], [5, 6, 0], [2, 3, 3]),
            ([4, 5, 3], [4, 5, 0], [2, 3, 1], [9, 11, 2]), // two of the three
            ([4, 5, 2], [4, 5, 2], [2, 3, 0], [9, 11, 4]), // the bands in two chunks
            ([4, 5, 3], [4, 0, 0], [1, 0, 0], [6, 5, 3]),  // whole rows
            ([4, 5, 3], [FAR + 3, 0, 0], [FAR, 0, 0], [6, 5, 3]),
            ([4, 5, 3], [0, 0, 0], [0, 0, 0], [4, 5, 3]), // the chunk itself
            ([4, 5, 3], [4, 5, 3], [4, 5, 3], [4, 5, 3]),
        ];
        let size = 2;
        for (cshape, origin, start, shape) in cases {
            let n = cshape.iter().product::<usize>();
            let bytes: Vec<u8> = (0..n * size).map(|i| (i * 37 % 251) as u8).collect();
            for order in [None, Some([0, 2, 1]), Some([1, 0, 2]), Some([2, 1, 0])] {
                let strides = strides(order.as_ref().map(|o| &o[..]), &cshape);
                let mut want = vec![0xEE; shape.iter().product::<usize>() * size];
                for k in 0..n {
                    let at = unravel(k, &cshape);
                    let to: Vec<usize> = (0..3).map(|d| (origin[d] + at[d]).wrapping_sub(start[d])).collect();
                    if (0..3).all(|d| to[d] < shape[d]) {
                        let from = (0..3).map(|d| at[d] * strides[d]).sum::<usize>() * size;
                        let o = ((to[0] * shape[1] + to[1]) * shape[2] + to[2]) * size;
                        want[o..o + size].copy_from_slice(&bytes[from..from + size]);
                    }
                }
                let what = format!("{cshape:?} at {origin:?} into {shape:?} at {start:?}, order {order:?}");
                let mut got = vec![0xEE; want.len()];
                scatter_strided(&bytes, &strides, &origin, &cshape, &mut got, &start, &shape, size);
                assert_eq!(got, want, "{what}");
                if order.is_some() {
                    continue;
                }
                for range in [1, 4, 7, n] {
                    let mut got = vec![0xEE; want.len()];
                    for first in (0..n).step_by(range) {
                        place_elements(
                            &origin,
                            &cshape,
                            (first, range.min(n - first)),
                            &mut got,
                            &start,
                            &shape,
                            size,
                            &mut |from, dst| {
                                dst.copy_from_slice(&bytes[(first + from) * size..][..dst.len()]);
                            },
                        );
                    }
                    assert_eq!(got, want, "{what}, by ranges of {range}");
                }
            }
        }
    }

    /// A chunk shuffled, then compressed, as netCDF and HDF5 files store theirs: in versions 2 and 3, for
    /// every element size, in a shard too.
    #[test]
    fn shuffled_chunks_are_read() {
        use std::io::Write;
        let values: Vec<u8> = (0..35u8).map(|i| i.wrapping_mul(37)).collect();
        for (data_type, v2_type, size) in [("uint8", "|u1", 1usize), ("int16", "<i2", 2), ("float32", "<f4", 4), ("float64", "<f8", 8)] {
            let number = |v: u8| match size {
                1 => vec![v],
                2 => i16::from(v).to_le_bytes().to_vec(),
                4 => f32::from(v).to_le_bytes().to_vec(),
                _ => f64::from(v).to_le_bytes().to_vec(),
            };
            let plain: Vec<u8> = values.iter().flat_map(|&v| number(v)).collect();
            // Another size than the type's too: 3 leaves bytes after the last whole element.
            for elements in [size, 3] {
                let whole = plain.len() / elements;
                let mut shuffled: Vec<u8> = (0..elements * whole).map(|i| plain[i % whole * elements + i / whole]).collect();
                shuffled.extend(&plain[elements * whole..]);
                let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(4));
                z.write_all(&shuffled).unwrap();
                let chunk = z.finish().unwrap();
                let codecs = format!(
                    r#"{{"name": "bytes", "configuration": {{"endian": "little"}}}},
                    {{"name": "numcodecs.shuffle", "configuration": {{"elementsize": {elements}}}}},
                    {{"name": "numcodecs.zlib", "configuration": {{"level": 4}}}}"#
                );
                let sharded = format!(
                    r#"{{"name": "sharding_indexed", "configuration": {{"chunk_shape": [5, 7], "codecs": [{codecs}],
                    "index_codecs": [{{"name": "bytes", "configuration": {{"endian": "little"}}}}]}}}}"#
                );
                let index = [0, chunk.len() as u64].map(u64::to_le_bytes).concat();
                let v2 = format!(
                    r#"{{"zarr_format": 2, "shape": [5, 7], "chunks": [5, 7], "dtype": "{v2_type}", "fill_value": 0, "order": "C",
                    "filters": [{{"id": "shuffle", "elementsize": {elements}}}], "compressor": {{"id": "zlib", "level": 4}}}}"#
                );
                let v3 = |codecs: &str| {
                    format!(
                        r#"{{"zarr_format": 3, "node_type": "array", "shape": [5, 7], "data_type": "{data_type}", "fill_value": 0,
                        "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": [5, 7]}}}},
                        "chunk_key_encoding": {{"name": "default"}}, "codecs": [{codecs}]}}"#
                    )
                };
                for (document, metadata, key, chunk) in [
                    (".zarray", v2, "0.0", chunk.clone()),
                    ("zarr.json", v3(&codecs), "c/0/0", chunk.clone()),
                    ("zarr.json", v3(&sharded), "c/0/0", [chunk, index].concat()),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    std::fs::create_dir_all(dir.path().join("c/0")).unwrap();
                    std::fs::write(dir.path().join(document), metadata).unwrap();
                    std::fs::write(dir.path().join(key), chunk).unwrap();
                    let array = read_array(&Node::local(dir.path())).unwrap();
                    let read = read_region(&array, &[0, 0], &[5, 7]).unwrap();
                    assert_eq!(read, plain, "{document} {key} {data_type}, elements of {elements} bytes");
                }
            }
        }
        for size in ["0", "-1", r#""4""#] {
            assert!(shuffle(&serde_json::from_str(&format!(r#"{{"elementsize": {size}}}"#)).unwrap(), Some(4)).is_err());
        }
        assert!(matches!(shuffle(&json!({"id": "shuffle"}), Some(4)), Ok(Codec::Shuffle(4))), "numcodecs' default, in version 2");
        let codecs = json!([{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "numcodecs.shuffle", "configuration": {}}]);
        assert!(v3_pipeline(&codecs, 2, None).unwrap_err().to_string().contains("no valid element size"));
        for size in [4, 1 << 40, usize::MAX] {
            assert_eq!(decompress(&Codec::Shuffle(size), vec![1, 2, 3], 3).unwrap(), [1, 2, 3], "elements of {size} bytes");
        }
        for size in [1, 4, 9] {
            assert!(decompress(&Codec::Shuffle(size), vec![0; 9], 8).is_err(), "more than the chunk holds");
        }
        for (codecs, held) in [(vec![Codec::Zlib], 1), (vec![Codec::Shuffle(2)], 1), (vec![Codec::Zlib, Codec::Shuffle(2)], 2)] {
            let p = Pipeline { codecs, ..Default::default() };
            assert_eq!(p.decoding_bytes(&[5, 7], DataType::U16).unwrap(), held * (70 + CODEC_SLACK + 1), "{:?}", p.codecs);
        }
    }

    /// An image stored with its bands last reads as its values, band by band: whole, by window, one
    /// band and two out of order, in one chunk of the bands and in several, uncompressed and Blosc.
    #[test]
    fn an_image_with_its_bands_last_reads_band_by_band() {
        let dir = tempfile::tempdir().unwrap();
        let (rows, cols, bands) = (9usize, 11usize, 3usize);
        let value = |b: usize, r: usize, c: usize| ((b * 1000 + r * 40 + c + 1) * 3) as u16;
        let stores = [
            ("raw", [4usize, 5, 3], false, false),
            ("split", [4, 5, 2], false, false),
            ("blosc", [4, 5, 3], true, false),
            ("south_up", [4, 5, 3], false, true),
        ];
        for (name, chunk, blosc, south_up) in stores {
            let p = dir.path().join(format!("{name}.zarr"));
            let codec = r#", {"name": "blosc", "configuration": {"cname": "lz4", "clevel": 5, "shuffle": "shuffle", "typesize": 2, "blocksize": 0}}"#;
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("zarr.json"),
                format!(
                    r#"{{"zarr_format": 3, "node_type": "array", "shape": [{rows}, {cols}, {bands}], "data_type": "uint16",
                    "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": {chunk:?}}}}},
                    "chunk_key_encoding": {{"name": "default", "configuration": {{"separator": "/"}}}}, "fill_value": 0,
                    "dimension_names": ["y", "x", "band"],{}
                    "codecs": [{{"name": "bytes", "configuration": {{"endian": "little"}}}}{}]}}"#,
                    if south_up {
                        r#" "attributes": {"spatial:transform": [10, 0, 500000, 0, 10, 4000000], "spatial:dimensions": ["y", "x"]},"#
                    } else {
                        ""
                    },
                    if blosc { codec } else { "" }
                ),
            )
            .unwrap();
            let grid: Vec<usize> = [rows, cols, bands].iter().zip(chunk).map(|(n, c)| n.div_ceil(c)).collect();
            let n = chunk.iter().product::<usize>();
            for k in 0..grid.iter().product() {
                let g = unravel(k, &grid);
                let mut elements = Vec::new();
                for e in 0..n {
                    let at: Vec<usize> = unravel(e, &chunk).iter().zip(&g).zip(chunk).map(|((i, g), c)| g * c + i).collect();
                    let inside = at[0] < rows && at[1] < cols && at[2] < bands;
                    elements.push(if inside { value(at[2], at[0], at[1]) } else { 0 });
                }
                let mut bytes: Vec<u8> = elements.iter().flat_map(|v| v.to_le_bytes()).collect();
                if blosc {
                    // One shuffled block, its stream stored (as long as the block).
                    let planes: Vec<u8> = (0..2).flat_map(|b| elements.iter().map(move |v| v.to_le_bytes()[b])).collect();
                    let mut src = vec![2, 1, 1 << 5 | 0x10 | 0x01, 2];
                    for v in [planes.len(), planes.len(), 0, 20, planes.len()] {
                        src.extend((v as u32).to_le_bytes());
                    }
                    src.extend(&planes);
                    bytes = src;
                }
                let file = p.join(format!("c/{}/{}/{}", g[0], g[1], g[2]));
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, bytes).unwrap();
            }
            let mut raster = crate::LazyRaster::open(&p.display().to_string()).unwrap();
            // Read north-up: the last row stored first.
            let stored = |r: usize| if south_up { rows - 1 - r } else { r };
            for (x, y, w, h) in [(0, 0, cols, rows), (3, 2, 6, 5), (4, 7, 1, 1)] {
                for wanted in [vec![1, 2, 3], vec![2], vec![3, 1]] {
                    let options = crate::WindowOptions { bands: wanted.clone(), overview: None };
                    let got = raster.read_window(crate::Window::new(x, y, w, h), &options).unwrap();
                    let mut want = Vec::new();
                    for b in &wanted {
                        for r in y..y + h {
                            want.extend((x..x + w).map(|c| f64::from(value(b - 1, stored(r), c))));
                        }
                    }
                    assert_eq!(got.raster.data.to_f64_vec(), want, "{name}: bands {wanted:?} of {w}x{h} at {x},{y}");
                }
            }
        }
    }

    /// Chunks copied into a region cut into slabs give the region copied as a whole, whatever the
    /// slabs' height, the region's shape and the way the chunk is copied; and a chunk is copied
    /// while a slab it does not reach is held.
    #[test]
    fn chunks_are_copied_into_slabs_as_into_the_whole_region() {
        struct Case {
            array: &'static [usize],
            chunk: &'static [usize],
            start: &'static [usize],
            shape: &'static [usize],
        }
        let case = |array, chunk, start, shape| Case { array, chunk, start, shape };
        // No dimension to three, whole regions and windows inside; one index along the first
        // dimensions (the cut is then along the next); the bands last, and one of several in a chunk.
        let cases = [
            case(&[], &[], &[], &[]),
            case(&[23], &[5], &[0], &[23]),
            case(&[23], &[5], &[3], &[17]),
            case(&[19, 17], &[4, 5], &[0, 0], &[19, 17]),
            case(&[19, 17], &[4, 5], &[6, 2], &[9, 13]),
            case(&[19, 17], &[4, 5], &[6, 2], &[1, 13]),
            case(&[3, 19, 17], &[2, 4, 5], &[1, 3, 4], &[2, 11, 9]),
            case(&[3, 19, 17], &[1, 4, 5], &[1, 3, 4], &[1, 11, 9]),
            case(&[3, 19, 17], &[3, 4, 5], &[1, 3, 4], &[1, 11, 9]),
            case(&[19, 17, 3], &[8, 5, 3], &[2, 1, 0], &[16, 15, 3]),
        ];
        let size = 2;
        for Case { array, chunk: cshape, start, shape } in cases {
            let counts: Vec<usize> = array.iter().zip(cshape).map(|(n, c)| n.div_ceil(*c)).collect();
            let n = cshape.iter().product::<usize>();
            let len = shape.iter().product::<usize>() * size;
            // The chunks that reach the region, as a read decodes no other.
            let reaches = |o: &[usize]| (0..o.len()).all(|d| o[d] < start[d] + shape[d] && o[d] + cshape[d] > start[d]);
            let chunks: Vec<(Vec<usize>, Vec<u8>)> = (0..counts.iter().product())
                .map(|k| {
                    let origin: Vec<usize> = unravel(k, &counts).iter().zip(cshape).map(|(i, c)| i * c).collect();
                    (origin, (0..n * size).map(|i| ((k * 89 + i) % 251) as u8).collect())
                })
                .filter(|(origin, _): &(Vec<usize>, Vec<u8>)| reaches(origin))
                .collect();
            let mut want = vec![0xEE; len];
            for (origin, bytes) in &chunks {
                scatter(bytes, origin, cshape, &mut want, start, shape, size);
            }
            for step in [1, 2, 3, 7, usize::MAX] {
                // Copied whole, or placed by ranges of elements (a scalar has no last dimension to
                // place them along).
                for range in [None, Some(3), Some(16), Some(n)] {
                    if range.is_some() && cshape.is_empty() {
                        continue;
                    }
                    let mut got = vec![0xEE; len];
                    let slabs = Slabs::cut(&mut got, start, shape, |_, _| step);
                    for (origin, bytes) in &chunks {
                        let Some(range) = range else {
                            slabs.copy_into(origin, cshape, None, &mut |o, start, shape| {
                                scatter(bytes, origin, cshape, o, start, shape, size)
                            });
                            continue;
                        };
                        for first in (0..n).step_by(range) {
                            let elements = (first, range.min(n - first));
                            slabs.copy_into(origin, cshape, Some(elements), &mut |o, start, shape| {
                                place_elements(origin, cshape, elements, o, start, shape, size, &mut |from, dst| {
                                    dst.copy_from_slice(&bytes[(first + from) * size..][..dst.len()]);
                                });
                            });
                        }
                    }
                    slabs.finish().unwrap();
                    assert_eq!(got, want, "chunks {cshape:?}, region {start:?} {shape:?}, slabs of {step}, ranges of {range:?}");
                }
            }
        }
        // Rows 0 to 3 held: rows 4 to 7 of a chunk of eight are placed all the same, without a call
        // on the slab held, which this thread would wait for without end.
        let mut out = vec![0u8; 8 * 4];
        let slabs = Slabs::cut(&mut out, &[0, 0], &[8, 4], |_, _| 4);
        let held = slabs.parts[0].lock().unwrap();
        slabs.copy_into(&[0, 0], &[8, 4], Some((16, 16)), &mut |o, start, shape| {
            assert_eq!((start, shape), (&[4, 0][..], &[4, 4][..]));
            o.fill(7);
        });
        drop(held);
        slabs.finish().unwrap();
        assert_eq!(out, [[0u8; 16], [7; 16]].concat());
    }

    /// The output is cut for several threads, a sixteenth of a chunk at a time and no finer than
    /// [`Slabs::MIN_BYTES`]; for one, it is not.
    #[test]
    fn the_output_is_cut_by_the_chunks_copied_into_it() {
        let slabs = |shape: &[usize], chunks: &[usize], copying: usize| {
            let start = vec![0; shape.len()];
            let mut out = vec![0u8; shape.iter().product::<usize>() * 8];
            let slabs = Slabs::new(&mut out, &start, shape, chunks, copying);
            (slabs.dim, slabs.step, slabs.parts.len())
        };
        assert_eq!(slabs(&[1024, 512], &[256, 256], 4), (0, 16, 64));
        assert_eq!(slabs(&[1, 1024, 512], &[4, 256, 256], 4), (1, 16, 64));
        assert_eq!(slabs(&[1024, 512], &[256, 256], 1), (0, 1024, 1));
        // A coordinate in chunks of 8: 800 kB in slabs of 16 KiB, not one an element.
        assert_eq!(slabs(&[100_000], &[8], 4), (0, 2048, 49));
        assert_eq!(slabs(&[], &[], 4), (0, 1, 1));
    }

    /// A window whose region holds more elements than the address space is refused as too large
    /// before any product of its shape is taken (in 32-bit WebAssembly, two bands far apart of a
    /// window `Level::read` accepts span such a region).
    #[test]
    fn a_window_region_past_the_address_space_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.zarr");
        std::fs::create_dir_all(&path).unwrap();
        let side = 1usize << (usize::BITS / 2 + 1);
        let zarray = format!(
            r#"{{"zarr_format": 2, "shape": [2, {side}, {side}], "chunks": [1, 1024, 1024], "dtype": "|u1",
            "compressor": null, "fill_value": 0, "order": "C", "filters": null}}"#
        );
        std::fs::write(path.join(".zarray"), zarray).unwrap();
        let (_, source) = open_node(&Node::local(&path), &[], false).unwrap();
        let w = crate::Window::new(0, 0, side, side);
        let e = source.levels[0].read_group(w, &[1, 2], 1, false, None).unwrap_err().to_string();
        assert!(e.contains("is too large"), "{e}");
    }

    /// Blosc's byte shuffle undone in [`blosc_decompress`]: byte `k` of element `e` is byte
    /// `k * n + e` of the block, for every element size, the bytes past the last whole element
    /// left as they are.
    #[test]
    fn byte_planes_interleave_as_the_definition() {
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        for typesize in [1usize, 2, 3, 4, 5, 8, 16] {
            for nelems in [0, 1, 7, 8, 9, 1000, 4101] {
                for extra in [0, typesize.saturating_sub(1)] {
                    let bsize = nelems * typesize + extra;
                    let block: Vec<u8> = (0..bsize)
                        .map(|_| {
                            s ^= s << 13;
                            s ^= s >> 7;
                            s ^= s << 17;
                            s as u8
                        })
                        .collect();
                    let expected: Vec<u8> = (0..bsize)
                        .map(|i| if i < nelems * typesize { block[(i % typesize) * nelems + i / typesize] } else { 0xA5 })
                        .collect();
                    // Both the plain copy and the one dispatched to AVX2 where the CPU has it.
                    for avx2 in [false, true] {
                        let mut out = vec![0xA5; bsize];
                        if avx2 {
                            interleave_avx2(&block, nelems, 0, &mut out, typesize, nelems);
                        } else {
                            interleave(&block, &mut out, typesize, nelems);
                        }
                        assert_eq!(out, expected, "{typesize} {nelems} {extra} {avx2}");
                        // From the middle of the planes.
                        let (from, count) = (nelems / 3, nelems - nelems / 3 - nelems / 5);
                        let mut part = vec![0xA5; count * typesize];
                        interleave_from(&block, nelems, from, &mut part, typesize, count);
                        assert_eq!(part[..], expected[from * typesize..(from + count) * typesize], "{typesize} {nelems} from {from}");
                    }
                }
            }
        }
    }

    #[test]
    fn preserves_explicit_colors_in_both_store_versions() {
        let r = common::make_raster(2, 2, 2, RasterData::U8(vec![1; 8]), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let colors = ["Alpha", "Undefined"].map(|s| crate::BandMetadata { color_interp: Some(s.into()), ..Default::default() });
        let dir = tempfile::tempdir().unwrap();
        for version in ["ZARR_V2", "ZARR_V3"] {
            let p = dir.path().join(format!("{version}.zarr"));
            write_with(&r, None, &p, None, &[("FORMAT".into(), version.into())], &colors).unwrap();
            let (header, _) = open_node(&Node::local(&p), &[], false).unwrap();
            assert_eq!(header.band_color_interp(1), "Alpha");
            assert_eq!(header.band_color_interp(2), "Undefined");
        }
    }

    /// A Zarr array reads with Undefined bands, as in GDAL 3.13.3, and a GeoTIFF or COG converted
    /// from it, streamed or whole, has its first band Gray and the others Undefined, as GDAL's
    /// `gdal_translate` writes it (GDAL 3.13.3: `Gray` first, for one band and for 3 UInt16
    /// bands). Values are unchanged.
    #[test]
    fn a_converted_zarr_first_band_is_gray() {
        let dir = tempfile::tempdir().unwrap();
        for (bands, tile) in [(1usize, None), (1, Some(16u32)), (3, None), (3, Some(16))] {
            let samples: Vec<u16> = (0..bands * 20 * 20).map(|i| i as u16).collect();
            let r = common::make_raster(20, 20, bands, RasterData::U16(samples.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None)
                .unwrap();
            let store = dir.path().join(format!("{bands}-{tile:?}.zarr"));
            // As GDAL's stores, which have no COLOR_INTERPRETATION unless given.
            let colors = vec![crate::BandMetadata { color_interp: Some("Undefined".into()), ..Default::default() }; bands];
            write_with(&r, None, &store, None, &[("FORMAT".into(), "ZARR_V3".into())], &colors).unwrap();
            let store = store.to_str().unwrap();
            let header = crate::open_raster_by_window(store).unwrap().header();
            assert_eq!((1..=bands).map(|b| header.band_color_interp(b)).collect::<Vec<_>>(), vec!["Undefined"; bands]);
            let expected: Vec<&str> = (0..bands).map(|b| if b == 0 { "Gray" } else { "Undefined" }).collect();
            for (name, driver) in [("GTiff", RasterDriver::GTiff), ("COG", RasterDriver::Cog)] {
                let options = crate::RasterWriteOptions { driver: Some(driver), tile_size: tile, ..Default::default() };
                let streamed = dir.path().join(format!("{bands}-{tile:?}-{name}.tif"));
                crate::open_raster_by_window(store).unwrap().write(streamed.to_str().unwrap(), &options).unwrap();
                let whole = dir.path().join(format!("{bands}-{tile:?}-{name}-whole.tif"));
                crate::write_raster_dataset(&crate::open_raster(store).unwrap(), whole.to_str().unwrap(), &options).unwrap();
                for path in [&streamed, &whole] {
                    let back = crate::open_raster(path.to_str().unwrap()).unwrap();
                    assert_eq!((1..=bands).map(|b| back.band_color_interp(b)).collect::<Vec<_>>(), expected, "{path:?}");
                    assert_eq!(back.raster.data_u16().unwrap(), samples.as_slice(), "{path:?}");
                }
            }
        }
    }

    /// GDAL's `COMPRESS` creation option chooses the codec, its name and value in any case, unless
    /// the compression is given apart; an unknown codec is refused before anything is written.
    #[test]
    fn the_compress_creation_option_chooses_the_codec() {
        let r = common::make_raster(2, 2, 1, RasterData::U8(vec![0, 1, 2, 3]), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let co =
            |format: &str, compress: &str| vec![("format".to_string(), format.to_string()), ("compress".to_string(), compress.to_string())];
        let p = dir.path().join("v2.zarr");
        write_with(&r, None, &p, None, &co("ZARR_V2", "zstd"), &[]).unwrap();
        let meta: Value = serde_json::from_slice(&std::fs::read(p.join("v2/.zarray")).unwrap()).unwrap();
        assert_eq!(meta["compressor"]["id"], json!("zstd"));
        let p = dir.path().join("v3.zarr");
        write_with(&r, None, &p, None, &co("ZARR_V3", "gzip"), &[]).unwrap();
        let meta: Value = serde_json::from_slice(&std::fs::read(p.join("v3/zarr.json")).unwrap()).unwrap();
        assert_eq!(meta["codecs"][1]["name"], json!("gzip"));
        assert_eq!(read(&p).unwrap().raster.data_u8().unwrap(), &[0, 1, 2, 3]);
        // The compression given apart wins, as for GeoTIFF.
        let p = dir.path().join("both.zarr");
        write_with(&r, None, &p, Some("ZSTD"), &co("ZARR_V3", "gzip"), &[]).unwrap();
        let meta: Value = serde_json::from_slice(&std::fs::read(p.join("both/zarr.json")).unwrap()).unwrap();
        assert_eq!(meta["codecs"][1]["name"], json!("zstd"));
        // The last of a repeated option wins, as in the GeoTIFF writer.
        let p = dir.path().join("twice.zarr");
        let twice = [co("ZARR_V2", "NONE"), co("ZARR_V3", "zstd")].concat();
        write_with(&r, None, &p, None, &twice, &[]).unwrap();
        let meta: Value = serde_json::from_slice(&std::fs::read(p.join("twice/zarr.json")).unwrap()).unwrap();
        assert_eq!(meta["codecs"][1]["name"], json!("zstd"));
        let p = dir.path().join("x.zarr");
        let e = write_with(&r, None, &p, None, &co("ZARR_V3", "lzma"), &[]).unwrap_err();
        assert!(e.to_string().contains("'LZMA' is not supported"), "{e}");
        assert!(!p.exists());
    }

    /// `ZLIB_LEVEL`, `GZIP_LEVEL` and `ZSTD_LEVEL` set the level of their codec, written in its
    /// metadata as GDAL 3.13.3 writes it; the levels of other codecs are ignored, and a level out
    /// of range (or not a number) is refused before anything is written, whatever the codec.
    #[test]
    fn level_creation_options_set_the_codec_level() {
        let values: Vec<u8> = (0..64 * 64).map(|i| (i % 7) as u8).collect();
        let r = common::make_raster(64, 64, 1, RasterData::U8(values.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(&r, None, &p, None, &co, &[]).map(|()| p)
        };
        let meta = |p: &Path, file: &str| -> Value {
            let name = p.file_stem().unwrap().to_str().unwrap();
            serde_json::from_slice(&std::fs::read(p.join(name).join(file)).unwrap()).unwrap()
        };
        for (codec, key, level) in [("ZLIB", "ZLIB_LEVEL", 2), ("gzip", "gzip_level", 3), ("ZSTD", "ZSTD_LEVEL", 5)] {
            // Another codec's level is ignored.
            let other = if codec == "ZSTD" { "ZLIB_LEVEL" } else { "ZSTD_LEVEL" };
            let p = write(&format!("v2{key}"), &[("COMPRESS", codec), (key, &format!(" {level}")), (other, "1")]).unwrap();
            assert_eq!(meta(&p, ".zarray")["compressor"], json!({"id": codec.to_ascii_lowercase(), "level": level}));
            assert_eq!(read(&p).unwrap().raster.data_u8().unwrap(), &values[..]);
        }
        let p = write("v3", &[("FORMAT", "ZARR_V3"), ("COMPRESS", "ZSTD"), ("ZSTD_LEVEL", "19"), ("ZLIB_LEVEL", "1")]).unwrap();
        assert_eq!(meta(&p, "zarr.json")["codecs"][1], json!({"name": "zstd", "configuration": {"level": 19, "checksum": false}}));
        assert_eq!(read(&p).unwrap().raster.data_u8().unwrap(), &values[..]);
        let p = write("v3gzip", &[("FORMAT", "ZARR_V3"), ("COMPRESS", "GZIP"), ("GZIP_LEVEL", "9")]).unwrap();
        assert_eq!(meta(&p, "zarr.json")["codecs"][1], json!({"name": "gzip", "configuration": {"level": 9}}));
        // A higher level compresses this raster no worse.
        let size = |p: &Path| std::fs::read(p.join(p.file_stem().unwrap()).join("0.0")).unwrap().len();
        let (fast, best) = (
            write("z1", &[("COMPRESS", "ZLIB"), ("ZLIB_LEVEL", "1")]).unwrap(),
            write("z9", &[("COMPRESS", "ZLIB"), ("ZLIB_LEVEL", "9")]).unwrap(),
        );
        assert!(size(&best) <= size(&fast));
        for (key, value, range) in
            [("ZSTD_LEVEL", "23", "1 to 22"), ("ZSTD_LEVEL", "0", "1 to 22"), ("GZIP_LEVEL", "10", "1 to 9"), ("ZLIB_LEVEL", "x", "1 to 9")]
        {
            let e = write("bad", &[("COMPRESS", "ZSTD"), (key, value)]).unwrap_err();
            assert_eq!(e.to_string(), format!("invalid {key} '{value}' ({range})"));
            assert!(!dir.path().join("bad.zarr").exists());
        }
    }

    /// `SHARD_SIZE` writes Zarr v3 shards of `BLOCKSIZE` chunks that read back as the raster: one
    /// object for each shard holding a chunk, an index at its end that leaves out chunks all of the
    /// fill value and those past the array's edge, and the index's CRC32C.
    #[test]
    fn shard_size_writes_indexed_shards_that_read_back_as_the_raster() {
        let (cols, rows) = (300usize, 200usize);
        // 0 (the nodata, the fill value) in the shard (0, 0) and in the chunks (2, 2) and (3, 2).
        let values: Vec<u16> = (0..rows * cols)
            .map(|i| {
                let (r, c) = (i / cols, i % cols);
                if (r < 128 && c < 128) || (r >= 128 && (128..192).contains(&c)) { 0 } else { (i % 1000 + 1) as u16 }
            })
            .collect();
        let r =
            common::make_raster(cols, rows, 1, RasterData::U16(values.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(&r, Some(0.0), &p, None, &co, &[]).map(|()| p)
        };
        let v3 = [("FORMAT", "ZARR_V3"), ("COMPRESS", "ZSTD"), ("BLOCKSIZE", "64,64")];
        let p = write("sharded", &[v3[0], v3[1], v3[2], ("SHARD_SIZE", "128")]).unwrap();
        assert_eq!(read(&p).unwrap().raster.data_u16().unwrap(), &values[..]);
        let mut lazy = crate::LazyRaster::open(p.to_str().unwrap()).unwrap();
        let got = lazy.read_window(crate::Window::new(100, 120, 90, 70), &crate::WindowOptions::default()).unwrap();
        let want: Vec<u16> = (120..190).flat_map(|y| (100..190).map(move |x| (y, x))).map(|(y, x)| values[y * cols + x]).collect();
        assert_eq!(got.raster.data_u16().unwrap(), &want[..]);

        let array = p.join("sharded");
        let meta: Value = serde_json::from_slice(&std::fs::read(array.join("zarr.json")).unwrap()).unwrap();
        assert_eq!(meta["chunk_grid"]["configuration"]["chunk_shape"], json!([128, 128]));
        let codecs = meta["codecs"].as_array().unwrap();
        assert_eq!(codecs.len(), 1);
        let config = &codecs[0]["configuration"];
        assert_eq!(codecs[0]["name"], "sharding_indexed");
        assert_eq!(config["chunk_shape"], json!([64, 64]));
        assert_eq!(config["codecs"][0]["name"], "bytes");
        assert_eq!(config["codecs"][1]["name"], "zstd");
        assert_eq!(config["index_codecs"], json!([{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "crc32c"}]));
        assert_eq!(config["index_location"], "end");

        // Shards of 2 x 2 chunks, 2 x 3 of them: (0, 0) holds no chunk and is not written.
        let mut files: Vec<String> = Vec::new();
        for y in std::fs::read_dir(array.join("c")).unwrap() {
            let y = y.unwrap();
            for x in std::fs::read_dir(y.path()).unwrap() {
                files.push(format!("{}/{}", y.file_name().to_str().unwrap(), x.unwrap().file_name().to_str().unwrap()));
            }
        }
        files.sort();
        assert_eq!(files, ["0/1", "0/2", "1/0", "1/1", "1/2"]);
        let index = |shard: &str| -> Vec<bool> {
            let b = std::fs::read(array.join("c").join(shard)).unwrap();
            let (index, crc) = b[b.len() - 4 - 64..].split_at(64);
            assert_eq!(crc, encode::crc32c(index).to_le_bytes(), "{shard}");
            index.chunks(16).map(|e| e != [0xFF; 16]).collect()
        };
        assert_eq!(index("0/1"), [true; 4]);
        // The chunks of column 5 are past the array's edge.
        assert_eq!(index("0/2"), [true, false, true, false]);
        // The chunks (2, 2) and (3, 2) hold only the fill value.
        assert_eq!(index("1/1"), [false, true, false, true]);

        // Several bands, overviews and named sizes: each level sharded, read back as the unsharded store.
        let bands: Vec<u16> = (0..3 * rows * cols).map(|i| (i % 997) as u16).collect();
        let r =
            common::make_raster(cols, rows, 3, RasterData::U16(bands.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let co = |shard: Option<&str>| -> Vec<(String, String)> {
            let mut co = vec![("FORMAT", "ZARR_V3"), ("BLOCKSIZE", "1,64,64"), ("OVERVIEW_LEVELS", "2,4")];
            co.extend(shard.map(|s| ("SHARD_SIZE", s)));
            co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let (plain, sharded) = (dir.path().join("plain.zarr"), dir.path().join("bands.zarr"));
        write_with(&r, None, &plain, None, &co(None), &[]).unwrap();
        write_with(&r, None, &sharded, None, &co(Some("band=2,y=128,x=256")), &[]).unwrap();
        let level = |p: &Path| {
            let g = p.join("ovr_2x").join(p.file_stem().unwrap());
            serde_json::from_slice::<Value>(&std::fs::read(g.join("zarr.json")).unwrap()).unwrap()["chunk_grid"].clone()
        };
        // The overview of 150 x 100: shards of 2 bands, 128 rows (past its 100) and 192 columns.
        assert_eq!(level(&sharded)["configuration"]["chunk_shape"], json!([2, 128, 192]));
        assert_eq!(read(&sharded).unwrap().raster.data_u16().unwrap(), &bands[..]);
        let (mut a, mut b) =
            (crate::LazyRaster::open(plain.to_str().unwrap()).unwrap(), crate::LazyRaster::open(sharded.to_str().unwrap()).unwrap());
        for overview in [0, 1] {
            let options = crate::WindowOptions { bands: vec![1, 2, 3], overview: Some(overview) };
            let (w, h) = b.level_size(Some(overview)).unwrap();
            let window = crate::Window::new(0, 0, w, h);
            assert_eq!(
                a.read_window(window, &options).unwrap().raster.data_u16().unwrap(),
                b.read_window(window, &options).unwrap().raster.data_u16().unwrap()
            );
        }

        // Refused before anything is written: Zarr v2, and a size that is not a multiple of the chunk.
        for (name, co, message) in [
            ("v2", vec![("SHARD_SIZE", "512")], "SHARD_SIZE needs FORMAT=ZARR_V3 (Zarr v2 has no sharding)"),
            (
                "odd",
                vec![v3[0], v3[2], ("SHARD_SIZE", "96")],
                "SHARD_SIZE: 96 is not a multiple of the chunk size 64 of its dimension (BLOCKSIZE)",
            ),
            ("bad", vec![v3[0], ("SHARD_SIZE", "z=4")], "invalid SHARD_SIZE 'z=4' (a size, or one for each dimension, as BLOCKSIZE)"),
        ] {
            let r = common::make_raster(cols, rows, 1, RasterData::U16(values.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None)
                .unwrap();
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            assert_eq!(write_with(&r, None, &p, None, &co, &[]).unwrap_err().to_string(), message);
            assert!(!p.exists());
        }
        // A size past the array is the array rounded up to chunks: one shard of 256 by 320.
        let p = write("past", &[v3[0], v3[2], ("SHARD_SIZE", "1000")]).unwrap();
        let meta: Value = serde_json::from_slice(&std::fs::read(p.join("past").join("zarr.json")).unwrap()).unwrap();
        assert_eq!(meta["chunk_grid"]["configuration"]["chunk_shape"], json!([256, 320]));
        assert_eq!(read(&p).unwrap().raster.data_u16().unwrap(), &values[..]);
        // An empty `SHARD_SIZE` or `NONE` writes no shards, in v2 as in v3.
        for (name, co) in [("none_v3", vec![v3[0], v3[2], ("SHARD_SIZE", "none")]), ("empty_v2", vec![("SHARD_SIZE", "")])] {
            let p = write(name, &co).unwrap();
            let meta = std::fs::read_to_string(p.join(name).join(if name.ends_with("v3") { "zarr.json" } else { ".zarray" })).unwrap();
            assert!(!meta.contains("sharding_indexed"), "{name}");
            assert_eq!(read(&p).unwrap().raster.data_u16().unwrap(), &values[..]);
        }
    }

    /// `COMPRESS=BLOSC` (with `BLOSC_CNAME`, `BLOSC_CLEVEL`, `BLOSC_SHUFFLE`, `BLOSC_BLOCKSIZE`), `COMPRESS=LZ4`
    /// and `BLOCKSIZE` write stores that read back as the raster, with the metadata GDAL 3.13.3 writes (the
    /// shuffle of Zarr v2 as numcodecs' number); a bad value is refused before anything is written.
    #[test]
    fn blosc_lz4_and_blocksize_options_write_readable_stores() {
        let values: Vec<u16> = (0..3 * 90 * 70).map(|i| ((i / 3) % 500) as u16).collect();
        let r = common::make_raster(70, 90, 3, RasterData::U16(values.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(&r, None, &p, None, &co, &[]).map(|()| p)
        };
        let meta = |p: &Path, file: &str| -> Value {
            let name = p.file_stem().unwrap().to_str().unwrap();
            serde_json::from_slice(&std::fs::read(p.join(name).join(file)).unwrap()).unwrap()
        };
        let same = |p: &Path| assert_eq!(read(p).unwrap().raster.data_u16().unwrap(), &values[..], "{}", p.display());
        // Windows of band 1 (70 x 90), across chunks and blocks that end inside a row.
        let band_1 = &values[70 * 90..2 * 70 * 90];
        let windows = |p: &Path| {
            let mut lazy = crate::LazyRaster::open(p.to_str().unwrap()).unwrap();
            for (x, y, width, height) in [(0, 0, 70, 90), (5, 7, 33, 40), (69, 89, 1, 1), (0, 30, 70, 11), (0, 40, 64, 40)] {
                let options = crate::WindowOptions { bands: vec![2], overview: None };
                let got = lazy.read_window(crate::Window::new(x, y, width, height), &options).unwrap();
                let want: Vec<u16> = (y..y + height).flat_map(|r| (x..x + width).map(move |c| band_1[r * 70 + c])).collect();
                assert_eq!(got.raster.data_u16().unwrap(), &want[..], "{} window {x} {y} {width} {height}", p.display());
            }
        };
        let blosc = [("COMPRESS", "BLOSC")];
        let p = write("default", &blosc).unwrap();
        assert_eq!(meta(&p, ".zarray")["compressor"], json!({"id": "blosc", "cname": "lz4", "clevel": 5, "shuffle": 1, "blocksize": 0}));
        assert_eq!(meta(&p, ".zarray")["chunks"], json!([1, 90, 70]));
        same(&p);
        for cname in ["blosclz", "lz4", "lz4hc", "zlib", "zstd"] {
            for shuffle in ["NONE", "BYTE", "BIT"] {
                for version in ["ZARR_V2", "ZARR_V3"] {
                    let p = write(
                        &format!("{cname}{shuffle}{version}"),
                        &[
                            ("FORMAT", version),
                            ("COMPRESS", "blosc"),
                            ("BLOSC_CNAME", cname),
                            ("BLOSC_SHUFFLE", shuffle),
                            ("BLOSC_CLEVEL", "3"),
                            ("BLOSC_BLOCKSIZE", "4096"),
                        ],
                    )
                    .unwrap();
                    same(&p);
                    windows(&p);
                }
            }
        }
        // Chunks of 40 x 32 pixels in blocks of 4096 bytes: windows covering some whole.
        for shuffle in ["BYTE", "BIT"] {
            let co = [("COMPRESS", "BLOSC"), ("BLOSC_SHUFFLE", shuffle), ("BLOSC_BLOCKSIZE", "4096"), ("BLOCKSIZE", "1,40,32")];
            let p = write(&format!("chunked{shuffle}"), &co).unwrap();
            same(&p);
            windows(&p);
        }
        let p = write("v2bit", &[("COMPRESS", "BLOSC"), ("BLOSC_CNAME", "zlib"), ("BLOSC_SHUFFLE", "BIT"), ("BLOSC_CLEVEL", "3")]).unwrap();
        assert_eq!(meta(&p, ".zarray")["compressor"], json!({"id": "blosc", "cname": "zlib", "clevel": 3, "shuffle": 2, "blocksize": 0}));
        let p =
            write("v3", &[("FORMAT", "ZARR_V3"), ("COMPRESS", "BLOSC"), ("BLOSC_SHUFFLE", "NONE"), ("BLOSC_BLOCKSIZE", "8192")]).unwrap();
        assert_eq!(
            meta(&p, "zarr.json")["codecs"][1],
            json!({"name": "blosc", "configuration": {"cname": "lz4", "clevel": 5, "shuffle": "noshuffle", "blocksize": 8192}})
        );
        let p = write("v3shuffled", &[("FORMAT", "ZARR_V3"), ("COMPRESS", "BLOSC"), ("BLOSC_SHUFFLE", "BIT")]).unwrap();
        assert_eq!(meta(&p, "zarr.json")["codecs"][1]["configuration"]["typesize"], 2);
        // Blosc chunks shrink this raster.
        let size = |p: &Path| std::fs::read(p.join(p.file_stem().unwrap()).join("0.0.0")).unwrap().len();
        assert!(size(&write("small", &blosc).unwrap()) < 90 * 70 * 2 / 2);
        // LZ4 (Zarr v2): numcodecs' LZ4 chunks, the acceleration recorded.
        let p = write("lz4", &[("COMPRESS", "LZ4"), ("LZ4_ACCELERATION", "4")]).unwrap();
        assert_eq!(meta(&p, ".zarray")["compressor"], json!({"id": "lz4", "acceleration": 4}));
        let chunk = std::fs::read(p.join("lz4").join("0.0.0")).unwrap();
        assert_eq!(u32::from_le_bytes(chunk[..4].try_into().unwrap()) as usize, 90 * 70 * 2);
        same(&p);
        // BLOCKSIZE: [Band, Y, X] with several bands, a 0 the default; its overviews take it too.
        let p = write("chunks", &[("BLOCKSIZE", "2, 40, 0")]).unwrap();
        assert_eq!(meta(&p, ".zarray")["chunks"], json!([2, 40, 70]));
        same(&p);
        let p = write("chunks3", &[("FORMAT", "ZARR_V3"), ("BLOCKSIZE", "3,100,64"), ("OVERVIEW_LEVELS", "2")]).unwrap();
        assert_eq!(meta(&p, "zarr.json")["chunk_grid"]["configuration"]["chunk_shape"], json!([3, 100, 64]));
        same(&p);
        // A 0 is the array's size: on one row, `0,5000000` is a chunk of one row, as in GDAL.
        let row = common::make_raster(40, 1, 1, RasterData::U8(vec![7; 40]), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let p = dir.path().join("row.zarr");
        write_with(&row, None, &p, None, &[("BLOCKSIZE".into(), "0,5000000".into())], &[]).unwrap();
        assert_eq!(meta(&p, ".zarray")["chunks"], json!([1, 5_000_000]));
        assert_eq!(read(&p).unwrap().raster.data_u8().unwrap(), &[7u8; 40][..]);
        // Refused before anything is written.
        for co in [
            vec![("COMPRESS", "BLOSC"), ("BLOSC_CNAME", "snappy")],
            vec![("COMPRESS", "BLOSC"), ("BLOSC_CLEVEL", "10")],
            vec![("COMPRESS", "BLOSC"), ("BLOSC_SHUFFLE", "x")],
            // The levels of the other codecs are checked too.
            vec![("COMPRESS", "BLOSC"), ("ZSTD_LEVEL", "99")],
            vec![("COMPRESS", "LZ4"), ("ZLIB_LEVEL", "x")],
            vec![("COMPRESS", "LZ4"), ("LZ4_ACCELERATION", "0")],
            vec![("COMPRESS", "LZ4"), ("FORMAT", "ZARR_V3")],
            vec![("COMPRESS", "LZMA")],
            vec![("BLOCKSIZE", "100,70")],
            vec![("BLOCKSIZE", "1,100,x")],
        ] {
            assert!(write("bad", &co).is_err(), "{co:?}");
            assert!(!dir.path().join("bad.zarr").exists());
        }
    }

    /// Chunks written at once are bounded by their bytes: a chunk of 1 GiB (the most `BLOCKSIZE` gives) goes alone.
    #[test]
    fn large_chunks_are_written_in_small_batches() {
        assert_eq!(chunks_in_flight(2 << 30, 0, None), 1);
        assert_eq!(chunks_in_flight(512 << 20, 0, None), 2);
        assert_eq!(chunks_in_flight(2 * 128 * 1024, 0, None), 4096);
        assert_eq!(chunks_in_flight(0, 0, None), 1 << 30);
        assert_eq!(chunks_in_flight(usize::MAX, 0, None), 1);
    }

    /// In a process that can use little memory, chunks are written fewer at a time: half what is left
    /// of the usable memory beyond the samples being written, and one at the least. Their files are
    /// the same, with or without shards.
    #[test]
    fn chunks_are_written_in_parallel_only_while_they_fit_in_half_the_usable_memory() {
        let mib = 1usize << 20;
        // Chunks of 64 MiB, 128 MiB with their compressed copies, in a process that can use 1 GiB:
        // a block of 256 MiB leaves 768 MiB, half of it 3 chunks; with no memory left, one.
        assert_eq!(chunks_in_flight(128 * mib, 256 * mib, Some(1 << 30)), 3);
        assert_eq!(chunks_in_flight(128 * mib, 2 << 30, Some(1 << 30)), 1);
        assert_eq!(chunks_in_flight(128 * mib, 0, Some(1 << 30)), 4);
        // Plenty of memory, or an unknown amount: the 1 GiB of the batch.
        assert_eq!(chunks_in_flight(128 * mib, 256 * mib, Some(64 << 30)), 8);
        assert_eq!(chunks_in_flight(128 * mib, 256 * mib, None), 8);
        assert_eq!(chunks_in_flight(128 * mib, usize::MAX, None), 8);

        let values: Vec<u16> = (0..2 * 90 * 70).map(|i| if i % 7 == 0 { 0 } else { (i % 1013) as u16 + 1 }).collect();
        let r = common::make_raster(
            70,
            90,
            2,
            RasterData::U16(values),
            [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
            CrsInfo { epsg: Some(32631), ..Default::default() },
            Some(0.0),
        )
        .unwrap();
        let ds = RasterDataset::with_driver(r, RasterDriver::Zarr, true);
        let dir = tempfile::tempdir().unwrap();
        for (case, (shard, compression)) in [(None, "ZSTD"), (Some("band=2,y=32,x=32"), "ZSTD"), (None, "BLOSC")].into_iter().enumerate() {
            let mut creation_options = vec![("FORMAT".to_string(), "ZARR_V3".to_string()), ("BLOCKSIZE".into(), "1,16,16".into())];
            creation_options.extend(shard.map(|s| ("SHARD_SIZE".to_string(), s.to_string())));
            let options = crate::RasterWriteOptions { compression: Some(compression.into()), creation_options, ..Default::default() };
            let write = |name: &str, usable: Option<u64>| {
                let path = dir.path().join(name);
                std::fs::create_dir(&path).unwrap();
                let path = path.join("a.zarr");
                crate::dataset::fallible::with_usable_memory(usable, || crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options))
                    .unwrap();
                tree(&path)
            };
            let free = write(&format!("free{case}"), Some(64 << 30));
            assert!(free.len() > 10, "{} files", free.len());
            // Some(1): the memory left is nothing, one chunk at a time.
            assert_eq!(write(&format!("small{case}"), Some(1)), free, "case {case}");
        }
    }

    /// The files of a store, by path relative to it, with their bytes.
    fn tree(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, prefix: &str, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = format!("{prefix}{}", e.file_name().to_string_lossy());
                if e.path().is_dir() {
                    walk(&e.path(), &format!("{name}/"), out);
                } else {
                    out.insert(name, std::fs::read(e.path()).unwrap());
                }
            }
        }
        let mut out = Default::default();
        walk(dir, "", &mut out);
        out
    }

    /// A sharded store written block by block, a block of whole shards at a time, in any order, holds
    /// the same files, byte for byte, as the store written whole: its shards, those at the array's
    /// edge and its overviews' included (each level's shards clamped to it). A block written again
    /// replaces its shards, and removes a shard left with only the fill value.
    #[test]
    fn sharded_stores_written_by_blocks_are_the_stores_written_whole() {
        let (cols, rows) = (150, 110);
        for (bands, nodata, layout) in [(1, Some(0.0), None), (3, None, None), (2, Some(7.0), Some("full,half,quarter"))] {
            // A nodata corner, whose chunks (and a shard, with one band) hold only the fill value.
            let values: Vec<u16> = (0..bands * rows * cols)
                .map(|i| if (i % cols) < 70 && (i / cols) % rows < 70 { nodata.unwrap_or(0.0) as u16 } else { (i % 1013) as u16 + 10 })
                .collect();
            let r = common::make_raster(
                cols,
                rows,
                bands,
                RasterData::U16(values.clone()),
                [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                CrsInfo { epsg: Some(32631), ..Default::default() },
                nodata,
            )
            .unwrap();
            let block = if bands == 1 { "16,32" } else { "1,16,32" };
            let shard = if bands == 1 { "64" } else { "band=2,y=64,x=64" };
            let mut options = crate::RasterWriteOptions {
                compression: Some("ZSTD".into()),
                creation_options: [("FORMAT", "ZARR_V3"), ("BLOCKSIZE", block), ("SHARD_SIZE", shard), ("OVERVIEW_LEVELS", "2,4")]
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .to_vec(),
                ..Default::default()
            };
            if let Some(names) = layout {
                options.creation_options.push(("MULTISCALES_LAYOUT".into(), "LEVEL_GROUPS".into()));
                options.creation_options.push(("MULTISCALES_LEVEL_NAMES".into(), names.into()));
            }
            let dir = tempfile::tempdir().unwrap();
            let at = |name: &str| {
                let p = dir.path().join(name).join("a.zarr");
                std::fs::create_dir(p.parent().unwrap()).unwrap();
                p
            };
            let whole = at("whole");
            let ds = RasterDataset::with_driver(r.clone(), RasterDriver::Zarr, nodata.is_some());
            crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();
            let expected = tree(&whole);
            // The corner's first shard holds only the fill value and is not written; the blocks
            // write it first with other values, so writing the corner again must remove it.
            let (corner, edge) = if bands == 1 { ("a/c/0/0", "a/c/1/2") } else { ("a/c/0/0/0", "a/c/0/1/2") };
            let group = if layout.is_some() { "full/" } else { "" };
            let shards = expected.keys().filter(|k| k.contains("/c/")).cloned().collect::<Vec<_>>();
            assert!(!shards.contains(&format!("{group}{corner}")) && shards.contains(&format!("{group}{edge}")), "{shards:?}");

            let blocks = at("blocks");
            let header = RasterDataset::with_driver(
                Raster { data: RasterData::new_filled(DataType::U16, 0, 0.0), ..r.clone() },
                RasterDriver::Zarr,
                nodata.is_some(),
            );
            let writer = ZarrWriter::create(blocks.to_str().unwrap(), &header, &options).unwrap();
            let [sb, sy, sx] = writer.block_shape();
            assert_eq!([sb, sy, sx], [bands.min(2), 64, 64]);
            let part = |b: usize, y: usize, x: usize, nb: usize, ny: usize, nx: usize, values: &[u16]| {
                let mut part = Vec::new();
                for band in b..b + nb {
                    for row in y..y + ny {
                        part.extend_from_slice(&values[(band * rows + row) * cols + x..][..nx]);
                    }
                }
                RasterData::U16(part)
            };
            // First, blocks of other values everywhere, then the raster's own, a shard at a time, last first.
            let other: Vec<u16> = values.iter().map(|v| v + 1).collect();
            writer.write_block([0, 0, 0], [bands, rows, cols], &RasterData::U16(other)).unwrap();
            let mut jobs = Vec::new();
            for b in (0..bands).step_by(sb) {
                for y in (0..rows).step_by(sy) {
                    for x in (0..cols).step_by(sx) {
                        jobs.push((b, y, x));
                    }
                }
            }
            for (b, y, x) in jobs.into_iter().rev() {
                let (nb, ny, nx) = (sb.min(bands - b), sy.min(rows - y), sx.min(cols - x));
                writer.write_block([b, y, x], [nb, ny, nx], &part(b, y, x, nb, ny, nx, &values)).unwrap();
            }
            writer.finish().unwrap();
            assert_eq!(tree(&blocks), expected, "{bands} bands, nodata {nodata:?}, layout {layout:?}");
        }
    }

    /// Blocks written into an existing store give the files, byte for byte, of the store of the raster
    /// they change, for both Zarr versions, shards, a compression, several bands, a nodata value, a ragged
    /// edge, and a chunk that is all of the fill value (which removes the chunk that was there); a store
    /// that cannot be written to is refused.
    #[test]
    fn blocks_written_into_an_existing_store_give_the_store_of_the_changed_raster() {
        let (cols, rows) = (50, 40);
        let crs = CrsInfo { epsg: Some(32631), ..Default::default() };
        for (bands, version, compress, nodata, shard) in [
            (1, "ZARR_V2", "ZSTD", Some(9.0), None),
            (3, "ZARR_V3", "GZIP", None, None),
            (3, "ZARR_V2", "NONE", Some(0.0), None),
            (1, "ZARR_V2", "ZLIB", Some(7.0), None),
            (1, "ZARR_V3", "ZSTD", Some(0.0), Some("32,32")),
            (3, "ZARR_V3", "NONE", None, Some("1,32,32")),
        ] {
            let fill = nodata.unwrap_or(0.0) as u16;
            let old: Vec<u16> = (0..bands * rows * cols).map(|i| (i % 1013) as u16 + 10).collect();
            // The rows and columns from 32 are changed, the chunk of rows 32.. and columns 0..16 is all fill.
            let new: Vec<u16> = old
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let (row, col) = ((i / cols) % rows, i % cols);
                    match (row >= 32, col >= 32) {
                        (false, false) => *v,
                        (true, false) if col < 16 => fill,
                        _ => *v + 1,
                    }
                })
                .collect();
            let raster = |values: &[u16]| {
                let r = common::make_raster(
                    cols,
                    rows,
                    bands,
                    RasterData::U16(values.to_vec()),
                    [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                    crs.clone(),
                    nodata,
                )
                .unwrap();
                RasterDataset::with_driver(r, RasterDriver::Zarr, nodata.is_some())
            };
            let mut options = crate::RasterWriteOptions {
                compression: Some(compress.into()),
                creation_options: vec![
                    ("FORMAT".into(), version.into()),
                    ("BLOCKSIZE".into(), if bands == 1 { "16,16" } else { "1,16,16" }.into()),
                ],
                ..Default::default()
            };
            if let Some(shard) = shard {
                options.creation_options.push(("SHARD_SIZE".into(), shard.into()));
            }
            let dir = tempfile::tempdir().unwrap();
            let [at, expected] = ["at", "expected"].map(|name| {
                let path = dir.path().join(name).join("a.zarr");
                std::fs::create_dir(path.parent().unwrap()).unwrap();
                path
            });
            crate::write_raster_dataset(&raster(&old), at.to_str().unwrap(), &options).unwrap();
            crate::write_raster_dataset(&raster(&new), expected.to_str().unwrap(), &options).unwrap();
            let before = tree(&at);
            assert_ne!(before, tree(&expected));
            let writer = ZarrWriter::open(at.to_str().unwrap()).unwrap();
            let unit = if shard.is_some() { 32 } else { 16 };
            assert_eq!(writer.block_shape()[1..], [unit, unit]);
            // The last rows and the last columns, in two blocks.
            let part = |y: usize, x: usize, ny: usize, nx: usize| {
                let mut part = Vec::new();
                for band in 0..bands {
                    for row in y..y + ny {
                        part.extend_from_slice(&new[(band * rows + row) * cols + x..][..nx]);
                    }
                }
                RasterData::U16(part)
            };
            writer.write_block([0, 32, 0], [bands, rows - 32, 32], &part(32, 0, rows - 32, 32)).unwrap();
            writer.write_block([0, 0, 32], [bands, rows, cols - 32], &part(0, 32, rows, cols - 32)).unwrap();
            assert_eq!(tree(&at), tree(&expected), "{bands} bands, {version}, {compress}, nodata {nodata:?}, shard {shard:?}");
            // A block that is not made of whole chunks (or shards) is refused, the store left as it is.
            let before = tree(&at);
            assert!(writer.write_block([0, 8, 0], [bands, 16, 16], &part(8, 0, 16, 16)).is_err());
            assert_eq!(tree(&at), before);
            // A store that existed is not removed.
            assert!(writer.remove().is_err());
            assert!(at.exists());
        }

        let dir = tempfile::tempdir().unwrap();
        let raster = common::make_raster(
            cols,
            rows,
            1,
            RasterData::U16(vec![5; cols * rows]),
            [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
            crs,
            None,
        )
        .unwrap();
        let ds = RasterDataset::with_driver(raster, RasterDriver::Zarr, false);
        let write = |name: &str, extra: &[(&str, &str)]| {
            let path = dir.path().join(name).join("a.zarr");
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            let options = crate::RasterWriteOptions {
                creation_options: [("BLOCKSIZE", "16,16")].iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            };
            crate::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
            path
        };
        let refused = |path: &Path, why: &str| {
            let e = ZarrWriter::open(path.to_str().unwrap()).err().unwrap().to_string();
            assert!(e.contains(why), "{e}");
        };
        refused(&write("overviews", &[("OVERVIEW_LEVELS", "2")]), "overviews");
        refused(&write("blosc", &[("COMPRESS", "BLOSC")]), "compressed other than");
        refused(&dir.path().join("missing.zarr"), "does not exist");
    }

    /// Bands appended to an existing store (its last chunk, which is not full, written again with them) give the
    /// files of the store written whole, byte for byte, once `finish` wrote the new shape, which readers do not see
    /// before; a store that cannot take bands is refused.
    #[test]
    fn bands_appended_to_an_existing_store_give_the_store_written_whole() {
        let (cols, rows, old, all) = (40, 24, 3, 5);
        let crs = CrsInfo { epsg: Some(32631), ..Default::default() };
        let values: Vec<u16> = (0..all * rows * cols).map(|i| (i % 1013) as u16 + 10).collect();
        for (version, compress, nodata, bands_per_chunk) in [
            ("ZARR_V2", "ZSTD", Some(9.0), 2),
            ("ZARR_V3", "GZIP", None, 2),
            ("ZARR_V2", "NONE", None, 4),
            ("ZARR_V3", "NONE", Some(0.0), 1),
        ] {
            let raster = |bands: usize| {
                let r = common::make_raster(
                    cols,
                    rows,
                    bands,
                    RasterData::U16(values[..bands * rows * cols].to_vec()),
                    [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                    crs.clone(),
                    nodata,
                )
                .unwrap();
                RasterDataset::with_driver(r, RasterDriver::Zarr, nodata.is_some())
            };
            let options = crate::RasterWriteOptions {
                compression: Some(compress.into()),
                creation_options: vec![("FORMAT".into(), version.into()), ("BLOCKSIZE".into(), format!("{bands_per_chunk},16,16"))],
                ..Default::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let [at, whole] = ["at", "whole"].map(|name| {
                let path = dir.path().join(name).join("a.zarr");
                std::fs::create_dir(path.parent().unwrap()).unwrap();
                path
            });
            crate::write_raster_dataset(&raster(old), at.to_str().unwrap(), &options).unwrap();
            crate::write_raster_dataset(&raster(all), whole.to_str().unwrap(), &options).unwrap();
            let writer = ZarrWriter::append(at.to_str().unwrap(), all - old).unwrap();
            // The block of the last chunk of bands: the bands that were there, and the new ones.
            let unit = writer.block_shape()[0];
            let first = old - old % unit;
            writer.write_block([first, 0, 0], [all - first, rows, cols], &RasterData::U16(values[first * rows * cols..].to_vec())).unwrap();
            let name = format!("{version} {compress} {nodata:?} {bands_per_chunk}");
            assert_eq!(locate(&Node::local(&at)).unwrap().0.shape[0], old, "{name}: shape before finish");
            writer.finish().unwrap();
            assert_eq!(tree(&at), tree(&whole), "{name}");
            assert_eq!(locate(&Node::local(&at)).unwrap().0.shape[0], all, "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zarr");
        let raster = common::make_raster(
            cols,
            rows,
            1,
            RasterData::U16(vec![5; cols * rows]),
            [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
            crs,
            None,
        )
        .unwrap();
        let options = crate::RasterWriteOptions { creation_options: vec![("BLOCKSIZE".into(), "16,16".into())], ..Default::default() };
        crate::write_raster_dataset(&RasterDataset::with_driver(raster, RasterDriver::Zarr, false), path.to_str().unwrap(), &options)
            .unwrap();
        let e = |bands| ZarrWriter::append(path.to_str().unwrap(), bands).err().unwrap().to_string();
        assert!(e(1).contains("no band dimension"), "{}", e(1));
        assert!(e(0).contains("no band to append"), "{}", e(0));
    }

    /// A store written block by block, in any order, holds the same files, byte for byte, as the whole
    /// raster written at once, for both Zarr versions, a compression, several bands, a nodata value and
    /// edges that are not a whole chunk; a block that is not made of whole chunks is refused.
    #[test]
    fn a_store_written_block_by_block_is_the_store_written_whole() {
        let (cols, rows) = (70, 50);
        let crs = CrsInfo { epsg: Some(32631), ..Default::default() };
        // The last two: every level in a group of its own, the full resolution alone, then with an
        // overview, which `finish` writes in its group.
        for (bands, version, compress, nodata, level) in [
            (1, "ZARR_V2", "ZSTD", Some(-1.0), None),
            (3, "ZARR_V3", "GZIP", None, None),
            (3, "ZARR_V2", "NONE", Some(0.0), None),
            (1, "ZARR_V3", "ZSTD", None, Some("r10m")),
            (3, "ZARR_V3", "ZSTD", Some(0.0), Some("r10m,r20m")),
        ] {
            let values: Vec<u16> = (0..bands * rows * cols).map(|i| (i % 1013) as u16).collect();
            let r = common::make_raster(
                cols,
                rows,
                bands,
                RasterData::U16(values.clone()),
                [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                crs.clone(),
                nodata,
            )
            .unwrap();
            let ds = RasterDataset::with_driver(r.clone(), RasterDriver::Zarr, nodata.is_some());
            let mut options = crate::RasterWriteOptions {
                compression: Some(compress.into()),
                creation_options: vec![
                    ("FORMAT".into(), version.into()),
                    ("BLOCKSIZE".into(), if bands == 1 { "16,32" } else { "1,16,32" }.into()),
                ],
                ..Default::default()
            };
            if let Some(names) = level {
                options.creation_options.push(("MULTISCALES_LAYOUT".into(), "LEVEL_GROUPS".into()));
                options.creation_options.push(("MULTISCALES_LEVEL_NAMES".into(), names.into()));
                if names.contains(',') {
                    options.creation_options.push(("OVERVIEW_LEVELS".into(), "2".into()));
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let whole = dir.path().join("whole").join("a.zarr");
            std::fs::create_dir(whole.parent().unwrap()).unwrap();
            crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();

            let blocks = dir.path().join("blocks").join("a.zarr");
            std::fs::create_dir(blocks.parent().unwrap()).unwrap();
            let header = RasterDataset::with_driver(
                Raster { data: RasterData::new_filled(DataType::U16, 0, 0.0), ..r.clone() },
                RasterDriver::Zarr,
                nodata.is_some(),
            );
            let writer = ZarrWriter::create(blocks.to_str().unwrap(), &header, &options).unwrap();
            let [cb, cy, cx] = writer.chunk_shape();
            assert_eq!([cy, cx], [16, 32]);
            // Blocks of 2 by 1 chunks, the last ones ragged, written last first, as threads would.
            let mut jobs = Vec::new();
            for b in (0..bands).step_by(cb) {
                for y in (0..rows).step_by(2 * cy) {
                    for x in (0..cols).step_by(cx) {
                        jobs.push((b, y, x));
                    }
                }
            }
            for (b, y, x) in jobs.into_iter().rev() {
                let (nb, ny, nx) = (cb.min(bands - b), (2 * cy).min(rows - y), cx.min(cols - x));
                let mut part = Vec::new();
                for band in b..b + nb {
                    for row in y..y + ny {
                        part.extend_from_slice(&values[(band * rows + row) * cols + x..][..nx]);
                    }
                }
                writer.write_block([b, y, x], [nb, ny, nx], &RasterData::U16(part)).unwrap();
            }
            writer.finish().unwrap();
            assert_eq!(tree(&blocks), tree(&whole), "{version} {compress} {bands} bands {level:?}");
            for name in level.into_iter().flat_map(|names| names.split(',')) {
                assert!(tree(&blocks).keys().any(|k| k.starts_with(&format!("{name}/a/c/"))), "the chunks in the level's group {name}");
            }

            // After a writer's store on this thread, a whole write has its chunks, whatever its options say.
            let again = dir.path().join("again").join("a.zarr");
            std::fs::create_dir(again.parent().unwrap()).unwrap();
            let mut forged = options.clone();
            forged.creation_options.push(("@ZARR_STREAM".into(), "YES".into()));
            crate::write_raster_dataset(&ds, again.to_str().unwrap(), &forged).unwrap();
            assert_eq!(tree(&again), tree(&whole), "a whole write after a writer's store, with an internal-looking option");

            // Only whole chunks: a start inside a chunk, an end inside one that is not the array's last, a block past the edge.
            let one = |n: usize| RasterData::U16(vec![1; n]);
            assert!(writer.write_block([0, 1, 0], [1, 16, 32], &one(16 * 32)).is_err());
            assert!(
                writer.write_block([0, 8, 0], [1, 8, 32], &one(8 * 32)).is_err(),
                "ends on a chunk boundary, but starts inside a chunk"
            );
            assert!(writer.write_block([0, 0, 0], [1, 15, 32], &one(15 * 32)).is_err());
            assert!(writer.write_block([0, 32, 32], [1, 32, 64], &one(32 * 64)).is_err());
            assert!(writer.write_block([0, 0, 0], [1, 16, 32], &RasterData::F32(vec![1.0; 16 * 32])).is_err());
            assert_eq!(tree(&blocks), tree(&whole), "refused blocks write nothing");

            // A path that exists is refused and left as it is; a store that fails is removed.
            assert!(ZarrWriter::create(blocks.to_str().unwrap(), &header, &options).is_err());
            assert_eq!(tree(&blocks), tree(&whole));
            let gone = dir.path().join("gone.zarr");
            let bad = crate::RasterWriteOptions { compression: Some("NOPE".into()), ..options.clone() };
            assert!(ZarrWriter::create(gone.to_str().unwrap(), &header, &bad).is_err());
            assert!(!gone.exists());
            // A count of names that is not the count of levels is refused.
            let mut grouped = options.clone();
            grouped.creation_options.extend(
                [("OVERVIEW_LEVELS", "2,4"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,b")]
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            assert!(ZarrWriter::create(gone.to_str().unwrap(), &header, &grouped).is_err());
            assert!(!gone.exists());
            // A sharded store takes blocks of whole shards, not of chunks alone.
            let mut sharded = options.clone();
            sharded.creation_options.extend([("FORMAT".into(), "ZARR_V3".into()), ("SHARD_SIZE".into(), "32".into())]);
            let shards = ZarrWriter::create(gone.to_str().unwrap(), &header, &sharded).unwrap();
            assert_eq!(shards.block_shape()[1..], [32, 32]);
            let e = shards.write_block([0, 0, 0], [1, 16, 32], &one(16 * 32)).unwrap_err().to_string();
            assert!(e.contains("whole shards of 32"), "{e}");
            shards.remove().unwrap();
            assert!(!gone.exists());
            // A shard past the array is the array rounded up to chunks: a block of the array's extent.
            let mut large = options.clone();
            large.creation_options.extend([("FORMAT".into(), "ZARR_V3".into()), ("SHARD_SIZE".into(), "4096".into())]);
            let shards = ZarrWriter::create(gone.to_str().unwrap(), &header, &large).unwrap();
            assert_eq!(shards.block_shape(), [1, rows, cols]);
            shards.write_block([0, 0, 0], shards.block_shape(), &one(rows * cols)).unwrap();
            shards.remove().unwrap();
            assert!(!gone.exists());
            // `SHARD_SIZE=NONE` is no shards, so a writer of chunks takes it.
            let mut unsharded = options.clone();
            unsharded.creation_options.push(("SHARD_SIZE".into(), "NONE".into()));
            let none = dir.path().join("none.zarr");
            drop(ZarrWriter::create(none.to_str().unwrap(), &header, &unsharded).unwrap());
            // A raster without a column, a row or a band is refused before anything is written.
            for (c, r, b) in [(0, rows, bands), (cols, 0, bands), (cols, rows, 0)] {
                let empty = RasterDataset::with_driver(
                    Raster { cols: c, rows: r, bands: b, ..header.raster.clone() },
                    RasterDriver::Zarr,
                    nodata.is_some(),
                );
                assert!(ZarrWriter::create(gone.to_str().unwrap(), &empty, &options).is_err());
                assert!(!gone.exists());
            }
            writer.remove().unwrap();
            assert!(!blocks.exists());
            // A second removal is refused, and leaves a store made at the path since.
            std::fs::create_dir(&blocks).unwrap();
            assert!(writer.remove().is_err());
            assert!(blocks.exists());
            std::fs::remove_dir(&blocks).unwrap();
            // In memory (`/vsimem/`) too.
            let name = format!("/vsimem/zarr-writer-test-{}/a.zarr", crate::process_id());
            let memory = ZarrWriter::create(&name, &header, &options).unwrap();
            assert!(memfs::exists(Path::new(&name)));
            memory.remove().unwrap();
            assert!(!memfs::exists(Path::new(&name)));
            // A block still being computed when the store is removed does not bring part of it back.
            assert!(writer.write_block([0, 0, 0], [1, 16, 32], &one(16 * 32)).is_err());
            assert!(!blocks.exists());
        }
    }

    /// Overviews written in strips of one chunk row, or of one shard row, at a time (several strips of
    /// each level, each written at its own chunk or shard origin) are those of one strip a level: the
    /// store written whole, byte for byte, for nearest neighbour and averaging, with and without shards.
    #[test]
    fn overviews_written_in_strips_of_a_unit_row_are_those_written_whole() {
        let (cols, rows) = (90, 150);
        let values: Vec<u16> = (0..2 * rows * cols).map(|i| ((i * 7919) % 1009) as u16 + 1).collect();
        let r = common::make_raster(
            cols,
            rows,
            2,
            RasterData::U16(values.clone()),
            [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
            CrsInfo { epsg: Some(32631), ..Default::default() },
            None,
        )
        .unwrap();
        let header = RasterDataset::with_driver(
            Raster { data: RasterData::new_filled(DataType::U16, 0, 0.0), ..r.clone() },
            RasterDriver::Zarr,
            false,
        );
        for (resampling, shard) in [("NEAREST", None), ("AVERAGE", None), ("NEAREST", Some("band=2,y=32,x=32")), ("AVERAGE", Some("32"))] {
            let mut co =
                vec![("FORMAT", "ZARR_V3"), ("BLOCKSIZE", "1,16,16"), ("OVERVIEW_LEVELS", "2,3"), ("OVERVIEW_RESAMPLING", resampling)];
            co.extend(shard.map(|s| ("SHARD_SIZE", s)));
            let options = crate::RasterWriteOptions {
                creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let whole = dir.path().join("whole").join("a.zarr");
            std::fs::create_dir(whole.parent().unwrap()).unwrap();
            let ds = RasterDataset::with_driver(r.clone(), RasterDriver::Zarr, false);
            crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();
            let strips = dir.path().join("strips").join("a.zarr");
            std::fs::create_dir(strips.parent().unwrap()).unwrap();
            let writer = ZarrWriter::create(strips.to_str().unwrap(), &header, &options).unwrap();
            writer.write_block([0, 0, 0], [2, rows, cols], &RasterData::U16(values.clone())).unwrap();
            // One row, rounded up to a chunk row (16) or a shard row (32): 75 and 50 overview rows in
            // several strips, the last ragged.
            writer.finish_reading(None, Some(1)).unwrap();
            let (written, expected) = (tree(&strips), tree(&whole));
            assert!(expected.keys().any(|k| k.starts_with("ovr_3x/a/c/0/1/")), "{:?}", expected.keys());
            assert_eq!(written, expected, "{resampling}, shards {shard:?}");
        }
    }

    /// The half-size overview of a pyramid is each 2 x 2 block's mean of its valid pixels, for one band and
    /// four, whole numbers and floats, with and without nodata among the pixels, and the stores of shards
    /// and of level groups read back the same overviews as the plain one.
    #[test]
    fn pyramids_of_every_combination_hold_the_mean_of_each_block() {
        let (cols, rows) = (70, 50);
        for data_type in [DataType::U16, DataType::F32] {
            for bands in [1usize, 4] {
                for nodata in [None, Some(0.0)] {
                    let n = bands * rows * cols;
                    let hole = |i: usize| nodata.is_some() && (i.is_multiple_of(37) || (i / 2).is_multiple_of(41));
                    let values: Vec<f64> = (0..n).map(|i| if hole(i) { 0.0 } else { 1.0 + ((i * 7919) % 1009) as f64 }).collect();
                    let data = match data_type {
                        DataType::U16 => RasterData::U16(values.iter().map(|&v| v as u16).collect()),
                        _ => RasterData::F32(values.iter().map(|&v| v as f32).collect()),
                    };
                    let r = common::make_raster(cols, rows, bands, data, common::NO_GEOTRANSFORM, CrsInfo::default(), nodata).unwrap();
                    let dir = tempfile::tempdir().unwrap();
                    let mut read = Vec::new();
                    for (shard, groups) in [(None, false), (Some("32"), false), (None, true), (Some("32"), true)] {
                        let block = if bands == 1 { "16,16" } else { "1,16,16" };
                        let mut co = vec![
                            ("FORMAT", "ZARR_V3"),
                            ("BLOCKSIZE", block),
                            ("OVERVIEW_LEVELS", "2,4"),
                            ("OVERVIEW_RESAMPLING", "AVERAGE"),
                        ];
                        co.extend(shard.map(|s| ("SHARD_SIZE", s)));
                        co.extend(groups.then_some(("MULTISCALES_LAYOUT", "LEVEL_GROUPS")));
                        let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
                        let path = dir.path().join(format!("{}-{groups}.zarr", shard.unwrap_or("none")));
                        write_with(&r, nodata, &path, None, &co, &[]).unwrap();
                        let mut store = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
                        let overviews: Vec<Vec<f64>> = (0..2)
                            .map(|overview| {
                                let options = crate::WindowOptions { bands: (1..=bands).collect(), overview: Some(overview) };
                                let (w, h) = store.level_size(Some(overview)).unwrap();
                                store.read_window(crate::Window::new(0, 0, w, h), &options).unwrap().raster.data.to_f64_vec()
                            })
                            .collect();
                        read.push(overviews);
                    }
                    let what = format!("{data_type:?}, {bands} bands, nodata {nodata:?}");
                    assert!(read.iter().all(|o| *o == read[0]), "{what}: shards and level groups read as the plain store");
                    let (ow, oh) = (cols / 2, rows / 2);
                    for b in 0..bands {
                        for y in 0..oh {
                            for x in 0..ow {
                                let block = [(0, 0), (1, 0), (0, 1), (1, 1)]
                                    .map(|(dx, dy)| values[b * rows * cols + (2 * y + dy) * cols + 2 * x + dx]);
                                let valid: Vec<f64> = block.iter().copied().filter(|&v| nodata != Some(v)).collect();
                                let mean = if valid.is_empty() { 0.0 } else { valid.iter().sum::<f64>() / valid.len() as f64 };
                                let got = read[0][0][b * ow * oh + y * ow + x];
                                let want = if data_type == DataType::U16 { (mean + 0.5).floor() } else { mean };
                                assert!(
                                    (got - want).abs() <= if data_type == DataType::U16 { 0.0 } else { 1e-3 },
                                    "{what}: band {b} at ({x}, {y}): {got} against {want}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// An averaged level of more than one chunk row of GDAL's average (here 325 rows of 650) is computed in
    /// those chunk rows whichever the strips it is written in, each strip taking the rows of the chunk rows
    /// it touches: the store written in strips of 1 and of 3 chunk rows is the one written whole, byte for
    /// byte, with and without nodata among the pixels, and with the strips cut across the chunk rows.
    #[test]
    fn averaged_levels_written_in_strips_across_chunk_rows_are_those_written_whole() {
        let (cols, rows, bands) = (1300, 1300, 2);
        for nodata in [None, Some(0.0)] {
            let values: Vec<u16> = (0..bands * rows * cols)
                .map(|i| if nodata.is_some() && i % 1999 < 3 { 0 } else { 1 + ((i * 7919) % 1009) as u16 })
                .collect();
            let r = common::make_raster(
                cols,
                rows,
                bands,
                RasterData::U16(values.clone()),
                [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                CrsInfo { epsg: Some(32631), ..Default::default() },
                nodata,
            )
            .unwrap();
            let header = RasterDataset::with_driver(
                Raster { data: RasterData::new_filled(DataType::U16, 0, 0.0), ..r.clone() },
                RasterDriver::Zarr,
                nodata.is_some(),
            );
            let options = crate::RasterWriteOptions {
                creation_options: [
                    ("FORMAT", "ZARR_V3"),
                    ("BLOCKSIZE", "1,64,64"),
                    ("OVERVIEW_LEVELS", "2,3"),
                    ("OVERVIEW_RESAMPLING", "AVERAGE"),
                ]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
                ..Default::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let whole = dir.path().join("whole").join("a.zarr");
            std::fs::create_dir(whole.parent().unwrap()).unwrap();
            let ds = RasterDataset::with_driver(r.clone(), RasterDriver::Zarr, nodata.is_some());
            crate::write_raster_dataset(&ds, whole.to_str().unwrap(), &options).unwrap();
            let expected = tree(&whole);
            for strip in [1, 3 * 64, 200, 400] {
                let path = dir.path().join(format!("strips{strip}")).join("a.zarr");
                std::fs::create_dir(path.parent().unwrap()).unwrap();
                let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &options).unwrap();
                writer.write_block([0, 0, 0], [bands, rows, cols], &RasterData::U16(values.clone())).unwrap();
                writer.finish_reading(None, Some(strip)).unwrap();
                assert_eq!(tree(&path), expected, "strips of {strip} rows, nodata {nodata:?}");
            }
        }
    }

    /// An averaged level is read from the level above as many chunk rows of its average at once as the
    /// memory allows, not one: a chunk of the level above taller than a chunk row is not decoded for each.
    #[test]
    fn a_chunk_of_the_level_above_taller_than_a_chunk_row_is_read_once() {
        let (cols, rows) = (1100, 4200);
        let values: Vec<u16> = (0..rows * cols).map(|i| 1 + ((i * 7919) % 1009) as u16).collect();
        let r = common::make_raster(
            cols,
            rows,
            1,
            RasterData::U16(values.clone()),
            [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
            CrsInfo { epsg: Some(32631), ..Default::default() },
            None,
        )
        .unwrap();
        let header = RasterDataset::with_driver(
            Raster { data: RasterData::new_filled(DataType::U16, 0, 0.0), ..r.clone() },
            RasterDriver::Zarr,
            false,
        );
        let options = crate::RasterWriteOptions {
            creation_options: [
                ("FORMAT", "ZARR_V3"),
                ("BLOCKSIZE", "4096,1100"),
                ("OVERVIEW_LEVELS", "2"),
                ("OVERVIEW_RESAMPLING", "AVERAGE"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zarr");
        let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &options).unwrap();
        writer.write_block([0, 0, 0], [1, rows, cols], &RasterData::U16(values)).unwrap();
        writer.finish().unwrap();
        let root = path.to_str().unwrap().to_string();
        let reads: Vec<_> = OVERVIEW_READS.lock().unwrap().iter().filter(|(a, _)| a.contains(&root)).map(|(_, r)| r.clone()).collect();
        // The chunks have 4096 rows and a chunk row of the average 1050 of the level above: the level is read
        // three chunk rows at once, not one, so a chunk is decoded by two reads, not by four.
        assert_eq!(reads.len(), 2, "reads of {reads:?}");
        assert_eq!(reads[0].len(), 3 * 1050 + 1, "reads of {reads:?}");
    }

    /// Overviews computed from reads of a row or three of a level at a time (as a level of a large
    /// factor is, to bound what is read of the level above) are those computed from one read of
    /// each strip, for nearest neighbour and averaging, of one band and of two; and a block that is
    /// written again with only the fill value removes the chunk it wrote before.
    #[test]
    fn overviews_computed_from_reads_of_a_few_rows_are_those_of_one_read() {
        let (cols, rows) = (70, 50);
        for (bands, resampling) in [(1, "NEAREST"), (2, "AVERAGE")] {
            let values: Vec<f32> = (0..bands * rows * cols).map(|i| ((i * 7919) % 251) as f32).collect();
            let r = common::make_raster(
                cols,
                rows,
                bands,
                RasterData::F32(values.clone()),
                [500000.0, 10.0, 0.0, 4000000.0, 0.0, -10.0],
                CrsInfo::default(),
                Some(-1.0),
            )
            .unwrap();
            let header =
                RasterDataset::with_driver(Raster { data: RasterData::new_filled(DataType::F32, 0, 0.0), ..r }, RasterDriver::Zarr, true);
            let block = if bands == 1 { "8,16" } else { "1,8,16" };
            let options = crate::RasterWriteOptions {
                creation_options: vec![
                    ("FORMAT".into(), "ZARR_V3".into()),
                    ("BLOCKSIZE".into(), block.into()),
                    ("OVERVIEW_LEVELS".into(), "2,8".into()),
                    ("OVERVIEW_RESAMPLING".into(), resampling.into()),
                ],
                ..Default::default()
            };
            let dir = tempfile::tempdir().unwrap();
            let mut trees = Vec::new();
            for per_read in [None, Some(1), Some(3)] {
                let path = dir.path().join(format!("{per_read:?}")).join("a.zarr");
                std::fs::create_dir(path.parent().unwrap()).unwrap();
                let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &options).unwrap();
                writer.write_block([0, 0, 0], [bands, rows, cols], &RasterData::F32(values.clone())).unwrap();
                writer.finish_reading(per_read, None).unwrap();
                trees.push(tree(&path));
            }
            assert_eq!(trees[1], trees[0], "{resampling}: a row a read");
            assert_eq!(trees[2], trees[0], "{resampling}: three rows a read");
            // A writer dropped before `finish`, or with a block written after it, warns that its overviews
            // read as the fill value (or are stale); one finished or removed does not.
            for (name, end) in [("dropped", 0), ("finished", 1), ("removed", 2), ("written after finishing", 3)] {
                let path = dir.path().join(name).join("a.zarr");
                std::fs::create_dir(path.parent().unwrap()).unwrap();
                let (_, warned) = crate::warnings::capture(|| {
                    let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &options).unwrap();
                    writer.write_block([0, 0, 0], [bands, rows, cols], &RasterData::F32(values.clone())).unwrap();
                    match end {
                        1 => writer.finish().unwrap(),
                        2 => writer.remove().unwrap(),
                        3 => {
                            writer.finish().unwrap();
                            writer.write_block([0, 0, 0], [bands, rows, cols], &RasterData::F32(values.clone())).unwrap();
                        }
                        _ => {}
                    }
                });
                let warns = warned.iter().any(|w| w.contains("ZarrWriter::finish was not called"));
                assert_eq!(warns, end == 0 || end == 3, "{name}: {warned:?}");
            }
        }

        let r =
            common::make_raster(40, 30, 1, RasterData::U16(vec![0; 1200]), common::NO_GEOTRANSFORM, CrsInfo::default(), Some(0.0)).unwrap();
        let header = RasterDataset::with_driver(r, RasterDriver::Zarr, true);
        let dir = tempfile::tempdir().unwrap();
        for (version, name) in [("ZARR_V2", "0.0"), ("ZARR_V3", "c/0/0")] {
            let path = dir.path().join(version).join("a.zarr");
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            let options = crate::RasterWriteOptions {
                creation_options: vec![("FORMAT".into(), version.into()), ("BLOCKSIZE".into(), "16,16".into())],
                ..Default::default()
            };
            let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &options).unwrap();
            let chunk = path.join("a").join(name);
            writer.write_block([0, 0, 0], [1, 16, 16], &RasterData::U16(vec![7; 256])).unwrap();
            assert!(chunk.is_file(), "{version}");
            writer.write_block([0, 0, 0], [1, 16, 16], &RasterData::U16(vec![0; 256])).unwrap();
            assert!(!chunk.exists(), "{version}: the fill-only block removes the chunk");
            writer.write_block([0, 0, 0], [1, 16, 16], &RasterData::U16(vec![0; 256])).unwrap();
        }
    }

    /// A failed creation that made no store warns of none left behind.
    #[test]
    fn a_store_never_created_is_not_reported_as_left_behind() {
        let r = common::make_raster(40, 30, 1, RasterData::U16(vec![0; 1200]), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let header = RasterDataset::with_driver(r, RasterDriver::Zarr, false);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let path = file.join("a.zarr");
        let _ = crate::warnings::take();
        assert!(ZarrWriter::create(path.to_str().unwrap(), &header, &crate::RasterWriteOptions::default()).is_err());
        assert_eq!(crate::warnings::take(), Vec::<String>::new());
    }

    /// A store that cannot be removed (a directory of it is read-only) is an error, not a silent success.
    #[cfg(unix)]
    #[test]
    fn a_store_that_cannot_be_removed_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let r = common::make_raster(40, 30, 1, RasterData::U16(vec![0; 1200]), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let header = RasterDataset::with_driver(r, RasterDriver::Zarr, false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zarr");
        let writer = ZarrWriter::create(path.to_str().unwrap(), &header, &crate::RasterWriteOptions::default()).unwrap();
        let array = path.join("a");
        assert!(array.is_dir());
        std::fs::set_permissions(&array, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::File::create(array.join("probe")).is_ok() {
            // Permissions do not bind this process (root): nothing to check.
            std::fs::set_permissions(&array, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let removed = writer.remove();
        std::fs::set_permissions(&array, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(removed.is_err(), "a store left in place is reported");
        assert!(writer.write_block([0, 0, 0], [1, 30, 40], &RasterData::U16(vec![1; 1200])).is_err(), "and no block is written");
    }

    /// ZLIB and GZIP chunks are standard zlib streams and gzip members (read here by flate2, not
    /// by terrio's reader); a chunk past the array's edge holds the fill value beyond the edge,
    /// and the chunks inside hold the samples in C order.
    #[test]
    fn deflate_chunks_decode_with_a_standard_decoder_and_edges_hold_the_fill() {
        use std::io::Read;
        let (cols, rows) = (300, 260);
        let values: Vec<u16> = (0..cols * rows).map(|i| (i % 1009) as u16).collect();
        let r =
            common::make_raster(cols, rows, 1, RasterData::U16(values.clone()), common::NO_GEOTRANSFORM, CrsInfo::default(), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for codec in ["ZLIB", "GZIP"] {
            let p = dir.path().join(format!("{codec}.zarr"));
            write_with(&r, Some(7.0), &p, Some(codec), &[], &[]).unwrap();
            let chunk = |name: &str| {
                let raw = std::fs::read(p.join(codec).join(name)).unwrap();
                let mut out = Vec::new();
                if codec == "ZLIB" {
                    flate2::read::ZlibDecoder::new(&raw[..]).read_to_end(&mut out).unwrap();
                } else {
                    flate2::read::GzDecoder::new(&raw[..]).read_to_end(&mut out).unwrap();
                }
                out.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect::<Vec<u16>>()
            };
            let inside = chunk("0.0");
            assert_eq!(inside.len(), 256 * 256);
            assert!((0..256).all(|y| inside[y * 256..][..256] == values[y * cols..][..256]), "{codec}");
            // The corner chunk: rows 256..260 and columns 256..300 are the array's, the rest fill.
            let edge = chunk("1.1");
            for y in 0..256 {
                for x in 0..256 {
                    let want = if y < rows - 256 && x < cols - 256 { values[(256 + y) * cols + 256 + x] } else { 7 };
                    assert_eq!(edge[y * 256 + x], want, "{codec} ({y}, {x})");
                }
            }
            assert_eq!(read(&p).unwrap().raster.data_u16().unwrap(), &values[..]);
        }
    }

    /// zlib streams and gzip members (any optional header field) decode as flate2 decodes them, at
    /// every level (stored blocks included); a zlib stream whose Adler-32, or a gzip member whose
    /// CRC-32, size or header CRC-16, does not match its data, a stream decoding to more than its
    /// chunk, or a member cut short is an error; what follows a chunk's first gzip member is left
    /// unread, and empty streams decode to an empty chunk.
    #[test]
    fn deflate_streams_decode_as_flate2_and_checksums_are_checked() {
        use std::io::Write;
        let data: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 27) as u8 ^ (i / 512) as u8).collect();
        for level in [0, 1, 6, 9] {
            let level = flate2::Compression::new(level);
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), level);
            z.write_all(&data).unwrap();
            let z = z.finish().unwrap();
            assert_eq!(decompress(&Codec::Zlib, z.clone(), data.len()).unwrap(), data);
            let mut adler = z.clone();
            *adler.last_mut().unwrap() ^= 1;
            assert!(decompress(&Codec::Zlib, adler, data.len()).is_err());
            let e = decompress(&Codec::Zlib, z, data.len() - 1).unwrap_err().to_string();
            assert!(e.contains("decompressing to more than 199999 bytes"), "{e}");
            // Every optional field but the header's CRC-16, and at level 9 none.
            let mut header = flate2::GzBuilder::new().filename("chunk").comment("c").extra(vec![1, 2, 3]);
            if level.level() == 9 {
                header = flate2::GzBuilder::new();
            }
            let mut g = header.write(Vec::new(), level);
            g.write_all(&data).unwrap();
            let g = g.finish().unwrap();
            assert_eq!(decompress(&Codec::Gzip, g.clone(), data.len()).unwrap(), data);
            let n = g.len();
            for at in [n - 8, n - 1] {
                let mut bad = g.clone();
                bad[at] ^= 1;
                // Read again by flate2, which finds the trailer wrong.
                let e = decompress(&Codec::Gzip, bad, data.len()).unwrap_err().to_string();
                assert!(e.contains("gzip: a chunk: corrupt gzip stream"), "{e}");
            }
            assert!(decompress(&Codec::Gzip, g[..12].to_vec(), data.len()).is_err());
        }
        // A header with a CRC-16 field (FHCRC): the low 16 bits of the CRC-32 of the header before
        // it, checked (flate2 writes none, so the flag and the field are added here); a wrong one
        // is an error.
        let mut g = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        g.write_all(&data).unwrap();
        let g = g.finish().unwrap();
        let mut head = g[..10].to_vec();
        head[3] |= 0x02;
        let crc16 = (zlib_rs::crc32::crc32(0, &head) & 0xffff) as u16;
        let hcrc = |crc: u16| [&head[..], &crc.to_le_bytes(), &g[10..]].concat();
        assert_eq!(decompress(&Codec::Gzip, hcrc(crc16), data.len()).unwrap(), data);
        assert!(decompress(&Codec::Gzip, hcrc(crc16 ^ 1), data.len()).is_err());
        // Empty streams into an empty chunk.
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&[]).unwrap();
        assert_eq!(decompress(&Codec::Zlib, z.finish().unwrap(), 0).unwrap(), Vec::<u8>::new());
        assert_eq!(decompress(&Codec::Zlib, vec![0x78, 0x9c, 0x03, 0, 0, 0, 0, 1], 0).unwrap(), Vec::<u8>::new());
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&[]).unwrap();
        assert_eq!(decompress(&Codec::Gzip, e.finish().unwrap(), 0).unwrap(), Vec::<u8>::new());
        // A chunk of the magic bytes and method alone, or cut inside its header, is an error.
        for n in [3, 4, 9, 11] {
            assert!(decompress(&Codec::Gzip, g[..n].to_vec(), data.len()).is_err(), "{n} bytes");
        }
        // Reserved header flags are an error, as in flate2.
        let mut reserved = g.clone();
        reserved[3] |= 0x20;
        let e = decompress(&Codec::Gzip, reserved, data.len()).unwrap_err().to_string();
        assert!(e.contains("reserved flags"), "{e}");
        // What follows the first member (padding, or a second member) is left unread, as flate2's
        // reader left it, whatever the length of the member and the padding.
        let member = |n: usize| {
            let mut g = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            g.write_all(&data[..n]).unwrap();
            g.finish().unwrap()
        };
        for n in [0, 1, 7, 100, 1000, 65_537, data.len()] {
            let one = member(n);
            for pad in 0..20 {
                let chunk = [one.clone(), vec![0u8; pad]].concat();
                assert_eq!(decompress(&Codec::Gzip, chunk, data.len()).unwrap(), data[..n], "{n} bytes, {pad} after");
            }
            let two = [one.clone(), member(1000)].concat();
            assert_eq!(decompress(&Codec::Gzip, two, data.len()).unwrap(), data[..n], "{n} bytes, then a member");
            // The member's own trailer is checked, not bytes after it.
            let mut bad = one.clone();
            let crc = bad.len() - 8;
            bad[crc] ^= 1;
            assert!(decompress(&Codec::Gzip, [bad.clone(), vec![0xaa; 8]].concat(), data.len()).is_err(), "{n} bytes");
            // Nor when the bytes after it are a valid trailer for the member's data.
            let good = one[one.len() - 8..].to_vec();
            assert!(decompress(&Codec::Gzip, [bad, good.clone()].concat(), data.len()).is_err(), "{n} bytes, valid trailer after");
            // Nor when a valid trailer ends k = 4..8 bytes after the member's own: the decoder reads
            // at most 3 bytes past the member's CRC-32.
            for k in 4..=8 {
                let mut own = good.clone();
                own[..k].iter_mut().for_each(|b| *b ^= 1);
                own[k..].copy_from_slice(&good[..8 - k]);
                let chunk = [&one[..one.len() - 8], &own, &good[8 - k..]].concat();
                assert_eq!(chunk[chunk.len() - 8..], good[..], "{n} bytes, k = {k}");
                assert!(decompress(&Codec::Gzip, chunk, data.len()).is_err(), "{n} bytes, trailer {k} bytes later");
            }
        }
        // A zlib stream cut short of its data: a truncated stream, the output not full.
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&data).unwrap();
        let z = z.finish().unwrap();
        let e = decompress(&Codec::Zlib, z[..z.len() / 2].to_vec(), data.len()).unwrap_err().to_string();
        assert!(e.contains("zlib: a chunk: a truncated stream") && !e.contains("more than"), "{e}");
        // A zlib stream cut inside its Adler-32 when its data fill the chunk: a truncated stream.
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&data).unwrap();
        let mut z = z.finish().unwrap();
        z.truncate(z.len() - 2);
        let e = decompress(&Codec::Zlib, z, data.len()).unwrap_err().to_string();
        assert!(e.contains("zlib: a chunk decompressing to more than 200000 bytes, or a stream cut short"), "{e}");
    }

    #[test]
    fn round_trips_a_store() {
        let data: Vec<f32> = (0..300 * 270).map(|i| i as f32 * 0.5).collect();
        let r = common::make_raster(
            300,
            270,
            1,
            RasterData::F32(data.clone()),
            [-110.0, 0.01, 0.0, 40.0, 0.0, -0.01],
            CrsInfo::from_epsg(4326),
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (i, (compression, format)) in [
            (Some("ZLIB"), None),
            (Some("ZSTD"), None),
            (None, Some("ZARR_V3")),
            (Some("ZSTD"), Some("ZARR_V3")),
            (Some("GZIP"), Some("ZARR_V3")),
        ]
        .into_iter()
        .enumerate()
        {
            let p = dir.path().join(format!("t{i}.zarr"));
            write(&r, Some(-1.0), &p, compression, format).unwrap();
            let node = Node::local(&p);
            let array = read_array(&node.join(&format!("t{i}"))).unwrap();
            assert_eq!(array.attrs["COLOR_INTERPRETATION"], json!("Gray"));
            let ds = read(&p).unwrap();
            assert_eq!(ds.raster.data_f32().unwrap(), &data[..]);
            assert_eq!(ds.nodata(), Some(-1.0));
            assert_eq!(ds.crs().epsg, Some(4326));
            let gt = ds.geo_transform();
            assert!((gt[0] + 110.0).abs() < 1e-9 && (gt[3] - 40.0).abs() < 1e-9, "{gt:?}");
        }
    }

    /// A Zstandard stream of `blocks` RLE blocks of 128 KiB of zeros, built by hand (RFC 8878):
    /// `blocks` x 128 KiB in 4 bytes a block. For the Linux-only tests of memory.
    #[cfg(target_os = "linux")]
    fn zeros_zstd(blocks: usize) -> Vec<u8> {
        // The magic number, a frame header without content size (a 128 KiB window), the blocks.
        let mut out = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x38];
        for k in 0..blocks {
            let header = (128 * 1024) << 3 | 1 << 1 | u32::from(k + 1 == blocks);
            out.extend_from_slice(&header.to_le_bytes()[..3]);
            out.push(0);
        }
        out
    }

    /// The process's peak resident memory, in bytes (`VmHWM`, which only Linux has).
    #[cfg(target_os = "linux")]
    fn peak_memory() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let kb = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).and_then(|v| v.trim().strip_suffix("kB")).unwrap();
        kb.trim().parse::<usize>().unwrap() * 1024
    }

    /// One honest chunk of 32768 x 32768 bytes (1 GiB, the most GDAL's rule allows; 32 KB stored)
    /// is read, by a 1 x 1 window and by a decimated read, holding the chunk once: the codec's
    /// output reserved at once and converted in place, the decimated read picking its pixels from
    /// the chunk rather than allocating the window spanning them. Peak memory under 1.2 GiB (1.05
    /// GiB measured), in a process of its own, as GDAL reads such a chunk in 1.03 GiB; it held the
    /// chunk twice, and at the decimated read a window of 1 GiB besides.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunk_of_1_gib_is_read_holding_it_once() {
        crate::par::alone(600, || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("one.zarr");
            std::fs::create_dir_all(&path).unwrap();
            let zarray = r#"{"zarr_format": 2, "shape": [32768, 32768], "chunks": [32768, 32768], "dtype": "|u1",
                "compressor": {"id": "zstd", "level": 1}, "fill_value": 7, "order": "C", "filters": null}"#;
            std::fs::write(path.join(".zarray"), zarray).unwrap();
            std::fs::write(path.join("0.0"), zeros_zstd(8192)).unwrap();
            let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            let one = r.read_window(crate::Window::new(32000, 5, 1, 1), &crate::WindowOptions::default()).unwrap();
            assert_eq!(one.raster.data.to_f64_vec(), vec![0.0], "the chunk's value, not the fill value");
            let picks: Vec<usize> = (0..64).map(|i| i * 512 + 256).collect();
            let decimated = r.read_sampled(&picks, &picks, &crate::WindowOptions::default()).unwrap().unwrap();
            assert_eq!(decimated.to_f64_vec(), vec![0.0; 64 * 64]);
            let peak = peak_memory();
            eprintln!("peak {peak} bytes");
            peak < (12 << 30) / 10
        });
    }

    /// A window of a cube chunked one band per chunk is decoded into one buffer of its size, each
    /// band into its part, rather than band by band into buffers copied into it (which held the
    /// window twice): 24 bands of 4096 x 4096 bytes (384 MiB) peak under 1.6 times that, in a
    /// process of its own, two threads at most.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cube_chunked_by_band_is_read_holding_the_window_once() {
        crate::par::alone(600, || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bands.zarr");
            std::fs::create_dir_all(&path).unwrap();
            let zarray = r#"{"zarr_format": 2, "shape": [24, 4096, 4096], "chunks": [1, 4096, 4096], "dtype": "|u1",
                "compressor": {"id": "zstd", "level": 1}, "fill_value": 7, "order": "C", "filters": null}"#;
            std::fs::write(path.join(".zarray"), zarray).unwrap();
            // 16 MiB of zeros a band; band 3 (index 2) is missing, so holds the fill value.
            for b in (0..24).filter(|&b| b != 2) {
                std::fs::write(path.join(format!("{b}.0.0")), zeros_zstd(128)).unwrap();
            }
            let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            let before = peak_memory();
            let got = crate::par::with_thread_limit(2, || {
                r.read_window(crate::Window::new(0, 0, 4096, 4096), &crate::WindowOptions::default()).unwrap()
            });
            let v = got.raster.data_u8().unwrap();
            let band = 4096 * 4096;
            assert_eq!(v.len(), 24 * band);
            assert!(v.chunks(band).enumerate().all(|(b, x)| x.iter().all(|&e| e == if b == 2 { 7 } else { 0 })), "values");
            let peak = peak_memory();
            eprintln!("peak {peak} bytes, {before} before the read");
            peak < (24 * band) * 16 / 10 + before
        });
    }

    /// Chunks are decoded in parallel only while their buffers fit in half the memory the process
    /// can use, and one at a time at the least, the memory read from a machine's files as the
    /// usable memory reads them (`/proc/meminfo`, the cgroup's `memory.max`, `/proc/self/limits`),
    /// given here: nothing is read from the machine running the test.
    #[test]
    fn chunks_are_decoded_in_parallel_only_while_they_fit_in_half_the_usable_memory() {
        // A machine of 32 GiB, the process in a cgroup limited to `group` ("max": none), under an
        // address-space limit of `space`.
        let machine = |group: &str, space: &str| {
            let files: std::collections::HashMap<&str, String> = [
                ("/proc/meminfo", "MemTotal:       33554432 kB\n".to_string()),
                ("/proc/self/cgroup", "0::/app.slice/run-1.scope\n".to_string()),
                ("/sys/fs/cgroup/app.slice/run-1.scope/memory.max", format!("{group}\n")),
                ("/sys/fs/cgroup/app.slice/memory.max", "max\n".to_string()),
                (
                    "/proc/self/limits",
                    format!(
                        "Limit                     Soft Limit           Hard Limit           Units     \n\
                         Max address space         {space:<21}unlimited            bytes     \n\
                         Max resident set          unlimited            unlimited            bytes     \n"
                    ),
                ),
            ]
            .into();
            // The groups' paths as the reader joins them, a slash doubled.
            crate::dataset::fallible::usable_memory_from(&|path: &str| files.get(path.replace("//", "/").as_str()).cloned())
        };
        let gib = 1usize << 30;
        let in_2_gib = machine("2147483648", "unlimited");
        assert_eq!(in_2_gib, Some(2 << 30), "the cgroup's limit");
        // Chunks of 1 GiB, the most GDAL's rule allows: one at a time in 2 GiB, as GDAL decodes
        // them, two in 4 GiB, the whole pool of 16 threads (or 8) on the machine's 32 GiB.
        assert_eq!(at_once(gib, 16, in_2_gib), 1);
        assert_eq!(at_once(gib, 16, machine("4294967296", "unlimited")), 2);
        assert_eq!(at_once(gib, 16, machine("max", "unlimited")), 16);
        assert_eq!(at_once(gib, 8, machine("max", "unlimited")), 8);
        // An address-space limit counts too: 3 GiB holds one.
        assert_eq!(at_once(gib, 16, machine("max", "3221225472")), 1);
        // Chunks of 256 MiB in 2 GiB: four, a half of it; past half of it, still one.
        assert_eq!(at_once(256 << 20, 16, in_2_gib), 4);
        assert_eq!(at_once(3 * gib / 2, 16, in_2_gib), 1);
        // Chunks of 16 MiB or less, or the memory unknown: the whole pool.
        assert_eq!(at_once(16 << 20, 16, Some(16 << 20)), 16);
        assert_eq!(at_once((16 << 20) + 1, 16, Some(16 << 20)), 1);
        assert_eq!(at_once(gib, 16, None), 16);
    }

    /// A remote read's requests in flight share one memory budget: band groups read at once, the
    /// chunks of each and the inner runs of each chunk never hold more than half the memory the
    /// process can use between them, and an unknown memory is not taken as unlimited.
    #[test]
    fn remote_requests_share_one_memory_budget() {
        let mib = 1u64 << 20;
        // Unsharded chunks of 16 MiB hold 32 MiB a request: two fit in 128 MiB, which 32 band
        // groups then share, two at once, one request each.
        assert_eq!(requests_within(32 * mib, 0, Some(128 * mib)), 2);
        assert_eq!(split(2, 32), (2, 1));
        // The memory unknown: chunks of 16 MiB 32 at a time, of 256 MiB two, of 1 GiB one.
        assert_eq!(requests_within(32 * mib, 0, None), REMOTE_AT_ONCE);
        assert_eq!(requests_within(512 * mib, 0, None), 2);
        assert_eq!(requests_within(2048 * mib, 0, None), 1);
        // Memory to spare: the limit of 32; too little for one request: one, as GDAL reads.
        assert_eq!(requests_within(mib, 0, Some(64 << 30)), REMOTE_AT_ONCE);
        assert_eq!(requests_within(1 << 30, 0, Some(mib)), 1);
        // The shard index cache is set aside: 64 MiB of the 128 left for requests of 16 MiB.
        assert_eq!(requests_within(16 * mib, 64 * mib, Some(256 * mib)), 4);
        // However a budget is shared, and nested (groups, their chunks, the chunks' runs), the
        // requests in flight are at most the budget.
        for requests in 1..=REMOTE_AT_ONCE {
            for groups in 1..=40 {
                let (g, each) = split(requests, groups);
                assert!(g >= 1 && g <= groups && each >= 1);
                for chunks in 1..=12 {
                    let (c, inner) = split(each, chunks);
                    assert!(c >= 1 && c <= chunks && inner >= 1);
                    assert!(g * c * inner <= requests, "{requests} requests, {groups} groups, {chunks} chunks");
                }
            }
        }
        assert_eq!(split(0, 0), (1, 1));
    }

    /// The value of the element at `idx` (band, row, column, or row and column) of the arrays of
    /// [`chunks_stored_transposed_are_read_in_place`]: a different one for each element, and both
    /// of its bytes differ between neighbours.
    fn value_at(idx: &[usize]) -> u16 {
        let (b, r, c) = if let [b, r, c] = idx { (*b, *r, *c) } else { (0, idx[0], idx[1]) };
        (b * 1000 + r * 40 + c + 1) as u16 * 3
    }

    /// The bytes of the chunk at grid position `grid` of an array of `shape` in chunks of `chunks`
    /// whose elements are UInt16 ([`value_at`], 0 past the array's edge), `big`-endian or not,
    /// stored with the array's dimension `perm[i]` as stored dimension `i`, in C order over those.
    fn stored_chunk(shape: &[usize], chunks: &[usize], grid: &[usize], perm: &[usize], big: bool) -> Vec<u8> {
        let nd = shape.len();
        let n: usize = chunks.iter().product();
        let mut out = Vec::with_capacity(2 * n);
        let mut sidx = vec![0usize; nd];
        for _ in 0..n {
            let mut idx = vec![0usize; nd];
            for (i, &d) in perm.iter().enumerate() {
                idx[d] = grid[d] * chunks[d] + sidx[i];
            }
            let v = if idx.iter().zip(shape).all(|(i, s)| i < s) { value_at(&idx) } else { 0 };
            out.extend_from_slice(&if big { v.to_be_bytes() } else { v.to_le_bytes() });
            for i in (0..nd).rev() {
                sidx[i] += 1;
                if sidx[i] < chunks[perm[i]] {
                    break;
                }
                sidx[i] = 0;
            }
        }
        out
    }

    /// A store without georeferencing spans `(0, 0)` to `(width, height)`, as an ungeoreferenced
    /// GeoTIFF does, and is copied to a GeoTIFF a strip of rows at a time, strips aligned to its
    /// chunk rows, without a geotransform (GDAL 3.13.3's `gdal_translate` writes none); an output
    /// inside the store counts as replacing it.
    #[test]
    fn an_ungeoreferenced_store_is_copied_by_strips_without_a_geotransform() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("plain.zarr");
        std::fs::create_dir_all(&p).unwrap();
        let (cols, rows) = (40usize, 70usize);
        std::fs::write(
            p.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [70, 40], "data_type": "uint16",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [16, 16]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}], "dimension_names": ["y", "x"]}"#,
        )
        .unwrap();
        let value = |y: usize, x: usize| (y * cols + x) as u16;
        for cy in 0..rows.div_ceil(16) {
            std::fs::create_dir_all(p.join(format!("c/{cy}"))).unwrap();
            for cx in 0..cols.div_ceil(16) {
                let chunk: Vec<u8> = (0..16 * 16)
                    .flat_map(|i| {
                        let (y, x) = (cy * 16 + i / 16, cx * 16 + i % 16);
                        (if y < rows && x < cols { value(y, x) } else { 0 }).to_le_bytes()
                    })
                    .collect();
                std::fs::write(p.join(format!("c/{cy}/{cx}")), chunk).unwrap();
            }
        }
        let name = p.to_str().unwrap();
        let expected: Vec<u16> = (0..rows).flat_map(|y| (0..cols).map(move |x| value(y, x))).collect();

        // Named as GDAL names stores, too.
        assert!(crate::open_raster_by_window(&format!("ZARR:\"{name}\"")).is_some_and(|r| r.reads_by_window()));
        let mut r = crate::open_raster_by_window(name).expect("a Zarr store is read by window");
        assert!(r.reads_by_window() && !r.geotransform_present());
        assert_eq!(r.row_alignment(), Some(16));
        let h = r.header();
        assert_eq!((h.raster.x_min, h.raster.y_min, h.raster.cell_size_x, h.raster.cell_size_y), (0.0, 0.0, 1.0, 1.0));
        // Read whole, too.
        let whole = crate::open_raster(name).unwrap();
        assert_eq!(
            (whole.raster.x_min, whole.raster.y_min, whole.raster.y_max(), whole.geotransform_present),
            (0.0, 0.0, rows as f64, Some(false))
        );

        let out = dir.path().join("copy.tif");
        let mut options = crate::RasterWriteOptions { compression: Some("DEFLATE".into()), tile_size: Some(16), ..Default::default() };
        r.keep_unreferenced(&mut options, out.to_str().unwrap());
        r.write(out.to_str().unwrap(), &options).unwrap();
        let copy = crate::open_raster(out.to_str().unwrap()).unwrap();
        assert_eq!(copy.geotransform_present, Some(false));
        assert_eq!(copy.raster.data_u16().unwrap(), expected.as_slice());

        // An output inside the store counts as replacing it.
        assert!(crate::ops::strips::overwrites(&p.join("inside.tif").to_string_lossy(), &r.input_paths().unwrap()));

        // Strips of a sharded store are aligned to the inner chunks it reads alone, not its shards.
        let sharded = dir.path().join("sharded.zarr");
        std::fs::create_dir_all(&sharded).unwrap();
        std::fs::write(
            sharded.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [16, 8], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [8, 8]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "sharding_indexed", "configuration": {"chunk_shape": [2, 8],
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}], "index_location": "end"}}]}"#,
        )
        .unwrap();
        assert_eq!(crate::open_raster_by_window(sharded.to_str().unwrap()).unwrap().row_alignment(), Some(2));

        // A group of two arrays named by the group is left to the whole read, as it was: a copy
        // by strips would write the list of its arrays its whole read does not give. Each of its
        // arrays is copied by strips.
        let group = dir.path().join("group.zarr");
        for array in ["a", "b"] {
            std::fs::create_dir_all(group.join(array)).unwrap();
            std::fs::copy(p.join("zarr.json"), group.join(array).join("zarr.json")).unwrap();
        }
        std::fs::write(group.join("zarr.json"), r#"{"zarr_format": 3, "node_type": "group", "attributes": {}}"#).unwrap();
        assert!(crate::open_raster_by_window(group.to_str().unwrap()).is_none());
        let mut a = crate::open_raster_by_window(group.join("a").to_str().unwrap()).unwrap();
        assert!(a.reads_by_window());
        let out = dir.path().join("a.tif");
        a.write(out.to_str().unwrap(), &Default::default()).unwrap();
        let copy = crate::open_raster(out.to_str().unwrap()).unwrap();
        assert!(!copy.raster.metadata.iter().any(|(k, _)| k.starts_with("SUBDATASET_")), "{:?}", copy.raster.metadata);

        // An array whose chunk shape lacks dimensions is refused when read, not by a panic.
        let ranks = dir.path().join("ranks.zarr");
        std::fs::create_dir_all(&ranks).unwrap();
        std::fs::write(
            ranks.join(".zarray"),
            r#"{"zarr_format": 2, "shape": [2, 2], "chunks": [], "dtype": "<u2", "compressor": null, "fill_value": 0, "order": "C", "filters": null}"#,
        )
        .unwrap();
        let mut r = crate::open_raster_by_window(ranks.to_str().unwrap()).unwrap();
        assert_eq!(r.row_alignment(), None);
        let error = r.write(dir.path().join("ranks.tif").to_str().unwrap(), &Default::default()).unwrap_err();
        assert!(error.to_string().contains("differ in rank"), "{error}");
    }

    /// A window of large uncompressed chunks reads the rows it needs of each, with the values of a
    /// whole read: in one to three dimensions, over chunks side by side, at the array's edge, and
    /// with a missing chunk. A chunk cut short is an error, as for a whole read.
    #[test]
    fn a_window_of_uncompressed_chunks_reads_their_rows() {
        let value = |i: usize| (i * 31 % 65_521) as u16;
        // (array, chunk): 1 MiB chunks.
        let arrays: [(&[usize], &[usize]); 3] =
            [(&[1_100_000], &[524_288]), (&[700, 1500], &[512, 1024]), (&[5, 300, 1100], &[2, 256, 1024])];
        for (array, chunks) in arrays {
            let dir = tempfile::tempdir().unwrap();
            let nd = array.len();
            std::fs::write(
                dir.path().join("zarr.json"),
                format!(
                    r#"{{"zarr_format": 3, "node_type": "array", "shape": {array:?}, "data_type": "uint16",
                    "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": {chunks:?}}}}},
                    "chunk_key_encoding": {{"name": "default", "configuration": {{"separator": "."}}}}, "fill_value": 7,
                    "codecs": [{{"name": "bytes", "configuration": {{"endian": "little"}}}}]}}"#
                ),
            )
            .unwrap();
            let grid: Vec<usize> = array.iter().zip(chunks).map(|(n, c)| n.div_ceil(*c)).collect();
            let place = strides(None, array);
            let file = |g: &[usize]| dir.path().join(format!("c.{}", g.iter().map(usize::to_string).collect::<Vec<_>>().join(".")));
            let last = unravel(grid.iter().product::<usize>() - 1, &grid);
            for k in 0..grid.iter().product() {
                let g = unravel(k, &grid);
                let bytes: Vec<u8> = (0..chunks.iter().product())
                    .flat_map(|e| {
                        let at = unravel(e, chunks);
                        let i = (0..nd).map(|d| (g[d] * chunks[d] + at[d]) * place[d]).sum::<usize>();
                        value(i).to_le_bytes()
                    })
                    .collect();
                // The last chunk is missing.
                if g != last {
                    std::fs::write(file(&g), bytes).unwrap();
                }
            }
            let a = read_array(&Node::local(dir.path())).unwrap();
            let first = vec![0; nd];
            let mut parts = 0;
            // Windows of a tenth and of a third of the array, inside and up to its end, and one
            // element, then a row.
            let mut windows: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
            for part in [10, 3] {
                let shape: Vec<usize> = array.iter().map(|n| n.div_ceil(part)).collect();
                windows.push((array.iter().map(|n| n / 5).collect(), shape.clone()));
                windows.push((array.iter().zip(&shape).map(|(n, s)| n - s).collect(), shape));
            }
            windows.push((array.iter().map(|n| n / 2).collect(), vec![1; nd]));
            let mut row = vec![1; nd];
            row[nd - 1] = array[nd - 1];
            windows.push((array.iter().enumerate().map(|(d, n)| if d + 1 < nd { n / 2 } else { 0 }).collect(), row));
            for (start, shape) in &windows {
                let got = read_region(&a, start, shape).unwrap();
                for (k, got) in got.as_chunks::<2>().0.iter().enumerate() {
                    let at: Vec<usize> = unravel(k, shape).iter().zip(start).map(|(i, s)| i + s).collect();
                    let missing = (0..nd).all(|d| at[d] / chunks[d] == last[d]);
                    let want = if missing { 7 } else { value((0..nd).map(|d| at[d] * place[d]).sum()) };
                    assert_eq!(u16::from_le_bytes(*got), want, "{array:?}: {at:?} of {shape:?} at {start:?}");
                }
                if let Some(part) = part_read(&a, &first, (start, shape)) {
                    parts += 1;
                    assert!(part.bytes <= 1 << 19, "{array:?}: {} bytes", part.bytes);
                }
            }
            assert!(parts > 0, "{array:?}: no window reads a part");
            // A window of the whole first chunk but its last rows reads it whole.
            assert!(part_read(&a, &first, (&first, &chunks.iter().map(|c| c - c / 8).collect::<Vec<_>>())).is_none());
            // Elements that are not in the file as they are placed: the chunk is read whole.
            let row = (vec![0; nd], vec![1; nd]);
            let part = |change: &dyn Fn(&mut Pipeline)| {
                let mut a = read_array(&Node::local(dir.path())).unwrap();
                change(&mut a.pipeline);
                part_read(&a, &first, (&row.0, &row.1)).is_some()
            };
            assert!(part(&|_| ()));
            assert!(!part(&|p| p.codecs.push(Codec::Crc32c)));
            assert!(!part(&|p| p.little_endian = false));
            assert!(!part(&|p| p.order = Some((0..nd).rev().collect())));
            assert!(!part(&|p| p.stored = Some(Stored::Type(DataType::I16))));
            // The first chunk cut to its first quarter.
            let f = std::fs::OpenOptions::new().write(true).open(file(&first)).unwrap();
            f.set_len(1 << 18).unwrap();
            // Opened again: an array keeps the chunks it read as they were.
            let a = read_array(&Node::local(dir.path())).unwrap();
            // An error as for a whole read, also where the rows of the window are still there.
            let one = vec![1; nd];
            for at in [first.clone(), chunks.iter().map(|c| c - 1).collect()] {
                assert!(part_read(&a, &first, (&at, &one)).is_some());
                let e = read_region(&a, &at, &one).unwrap_err().to_string();
                assert!(e.contains("holds 262144 bytes, expected 1048576"), "{e}");
            }
        }
    }

    /// Reads of a part of a large uncompressed chunk keep nothing while they move from chunk to
    /// chunk; those that come back to one, one after another, read it whole and keep it once they
    /// have read as much as it holds, a pixel counted as 64 KiB.
    #[test]
    fn parts_of_one_chunk_read_in_a_row_keep_it() {
        // In a process of its own: see `reads_keep_the_chunks_they_cover_in_part_while_small`.
        crate::par::alone(60, || {
            let _guard = crate::block_cache::tests::cache_test_guard(64 << 20);
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("zarr.json"),
                r#"{"zarr_format": 3, "node_type": "array", "shape": [1024, 2048], "data_type": "uint8",
                "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [1024, 1024]}},
                "chunk_key_encoding": {"name": "default", "configuration": {"separator": "."}}, "fill_value": 0,
                "codecs": [{"name": "bytes"}]}"#,
            )
            .unwrap();
            for x in 0..2u8 {
                std::fs::write(dir.path().join(format!("c.0.{x}")), vec![x + 1; 1 << 20]).unwrap();
            }
            let kept = |a: &Array, x: usize| crate::block_cache::contains(a.cache.0, x, 0);
            // An eighth of the chunk each: 128 of its rows, then the next.
            let read = |a: &Array, i: usize, x: usize| {
                let got = read_region(a, &[i * 128, x * 1024], &[128, 64]).unwrap();
                assert!(got.iter().all(|&v| v as usize == x + 1));
            };
            let a = read_array(&Node::local(dir.path())).unwrap();
            for i in 0..8 {
                read(&a, i, 0);
                read(&a, i, 1);
            }
            assert!(!kept(&a, 0) && !kept(&a, 1), "from chunk to chunk");
            for i in 0..8 {
                read(&a, i, 0);
            }
            assert!(!kept(&a, 0), "as much as it holds");
            read(&a, 0, 0);
            assert!(kept(&a, 0) && !kept(&a, 1), "more");
            for i in 0..17 {
                assert!(!kept(&a, 1), "{i} pixels");
                read_region(&a, &[i * 9, 1024 + i * 31], &[1, 1]).unwrap();
            }
            assert!(kept(&a, 1), "17 pixels");
            // Not kept after all: whole again only after as many bytes of parts.
            let whole = |_: usize| a.reads_whole_chunk(9, 600 << 10, 1 << 20);
            assert_eq!((0..5).map(whole).collect::<Vec<_>>(), [false, true, false, true, false]);
            // A cache the chunk just does not fit in: parts, however many, and none counted.
            drop(a);
            crate::block_cache::set_max_bytes(1 << 20);
            let a = read_array(&Node::local(dir.path())).unwrap();
            for i in 0..20 {
                read(&a, i % 8, 0);
            }
            assert!(!kept(&a, 0));
            assert_eq!(*a.part_run.lock().unwrap(), (None, 0));
            true
        });
    }

    /// The chunks a read's kept chunks evict from the block cache give their buffers to the
    /// reading thread's spares, for its next chunks: small reads, each in a chunk of its own, keep
    /// more chunks than a 64 KiB cache holds, and afterwards the thread has a chunk's buffer to
    /// spare. Without the eviction's buffers it has none: a kept chunk is not recycled.
    #[test]
    fn chunks_evicted_by_kept_chunks_leave_their_buffers_to_the_thread() {
        crate::par::alone(60, || {
            let _guard = crate::block_cache::tests::cache_test_guard(64 << 10);
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("e.zarr");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("zarr.json"),
                r#"{"zarr_format": 3, "node_type": "array", "shape": [512, 512], "data_type": "uint16",
                "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [16, 16]}},
                "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}"#,
            )
            .unwrap();
            for y in 0..32 {
                std::fs::create_dir_all(p.join(format!("c/{y}"))).unwrap();
                for x in 0..32 {
                    std::fs::write(p.join(format!("c/{y}/{x}")), vec![1u8; 16 * 16 * 2]).unwrap();
                }
            }
            crate::set_max_threads(1).unwrap();
            while spare(0).is_some() {}
            let a = read_array(&Node::local(&p)).unwrap();
            // 1,024 chunks of 512 bytes kept in turn: about 0.6 MB, ten times the cache.
            for y in 0..32 {
                for x in 0..32 {
                    read_region(&a, &[y * 16 + 4, x * 16 + 4], &[4, 4]).unwrap();
                }
            }
            let spares: Vec<usize> = std::iter::from_fn(|| spare(0)).map(|b| b.capacity()).collect();
            assert!(spares.iter().any(|&c| c >= 512), "spares {spares:?}");
            true
        });
    }

    /// A read keeps the chunks it covers in part while its elements take at most a quarter of the
    /// cache, and none of those it covers whole; a larger read keeps none.
    #[test]
    fn reads_keep_the_chunks_they_cover_in_part_while_small() {
        // In a process of its own: the cache holds 64 KiB, so a chunk another test of the process
        // reads (the guard serializes only the tests that take it) would evict the kept ones.
        crate::par::alone(60, || {
            let _guard = crate::block_cache::tests::cache_test_guard(64 << 10);
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("k.zarr");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("zarr.json"),
                r#"{"zarr_format": 3, "node_type": "array", "shape": [128, 128], "data_type": "uint16",
                "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [16, 16]}},
                "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}"#,
            )
            .unwrap();
            for y in 0..8 {
                std::fs::create_dir_all(p.join(format!("c/{y}"))).unwrap();
                for x in 0..8 {
                    std::fs::write(p.join(format!("c/{y}/{x}")), vec![1u8; 16 * 16 * 2]).unwrap();
                }
            }
            let kept = |a: &Array, y: usize, x: usize| crate::block_cache::contains(a.cache.0, y * 8 + x, 0);
            // 40 x 40 elements (3200 bytes): its edge chunks kept, its inner ones not.
            let a = read_array(&Node::local(&p)).unwrap();
            read_region(&a, &[10, 10], &[40, 40]).unwrap();
            assert!(kept(&a, 0, 0) && kept(&a, 3, 1));
            assert!(!kept(&a, 1, 1) && !kept(&a, 2, 2));
            // 126 x 126 elements (31752 bytes, more than 16 KiB): none kept (by an array open alone:
            // one open at the same time would share the chunks the first kept).
            drop(a);
            let a = read_array(&Node::local(&p)).unwrap();
            read_region(&a, &[1, 1], &[126, 126]).unwrap();
            assert!((0..64).all(|i| !kept(&a, i / 8, i % 8)));
            true
        });
    }

    /// Under the default 64 MiB cache, an open array keeps at most [`KEPT_PER_ARRAY`] bytes of
    /// chunks, its least recently used dropped first: 16 windows, each covering four chunks of
    /// 512 KiB in part, read 36 such chunks (18 MiB); the first window's are dropped, the last
    /// one's kept. Under a cache of 512 MiB, a quarter of it: all 36 are kept.
    #[test]
    fn an_array_keeps_at_most_its_share_of_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("share.zarr");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [2048, 8192], "data_type": "uint16",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [512, 512]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}, {"name": "gzip", "configuration": {"level": 1}}]}"#,
        )
        .unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &vec![0u8; 512 * 512 * 2]).unwrap();
        let zeros = gz.finish().unwrap();
        for y in 0..4 {
            std::fs::create_dir_all(p.join(format!("c/{y}"))).unwrap();
            for x in 0..16 {
                std::fs::write(p.join(format!("c/{y}/{x}")), &zeros).unwrap();
            }
        }
        // Along chunk rows 0 and 1, then one window over rows 2 and 3: the chunks kept.
        let read = || {
            let a = read_array(&Node::local(&p)).unwrap();
            for x in 0..15 {
                read_region(&a, &[256, x * 512 + 256], &[512, 512]).unwrap();
            }
            read_region(&a, &[1280, 256], &[512, 512]).unwrap();
            (0..4)
                .flat_map(|y| (0..16).map(move |x| (y, x)))
                .filter(|&(y, x)| crate::block_cache::contains(a.cache.0, y * 16 + x, 0))
                .collect::<Vec<_>>()
        };
        let kept = {
            let _guard = crate::block_cache::tests::cache_test_guard(64 << 20);
            read()
        };
        assert!(kept.len() * (512 * 512 * 2 + 64) <= KEPT_PER_ARRAY as usize, "{} chunks kept", kept.len());
        assert!([(0, 0), (0, 1), (1, 0), (1, 1)].iter().all(|c| !kept.contains(c)), "the first window's are dropped");
        assert!([(2, 0), (2, 1), (3, 0), (3, 1)].iter().all(|c| kept.contains(c)), "the last window's are kept");
        let _guard = crate::block_cache::tests::cache_test_guard(512 << 20);
        assert_eq!(read().len(), 36, "a quarter of 512 MiB keeps every chunk covered in part");
        // A read of 12 MiB, over the 4 MiB a 64 MiB cache allows and under 32 MiB, keeps its edges.
        let a = read_array(&Node::local(&p)).unwrap();
        read_region(&a, &[256, 256], &[1536, 4096]).unwrap();
        assert!(crate::block_cache::contains(a.cache.0, 0, 0) && !crate::block_cache::contains(a.cache.0, 16 + 1, 0));
    }

    /// The arrays open at once of one local array share their kept chunks: a chunk one decoded is
    /// placed from memory by the others, whose values are those of a read of their own, a chunk
    /// whose file changed since is read anew, an array with another metadata document keeps its
    /// own, and the chunks are dropped with the last of them.
    #[test]
    fn arrays_open_at_once_share_their_kept_chunks() {
        let _guard = crate::block_cache::tests::cache_test_guard(512 << 20);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shared.zarr");
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        let meta = |fill: u8| {
            format!(
                r#"{{"zarr_format": 3, "node_type": "array", "shape": [8, 16], "data_type": "uint8",
                "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": [8, 8]}}}},
                "chunk_key_encoding": {{"name": "default", "configuration": {{"separator": "/"}}}}, "fill_value": {fill},
                "codecs": [{{"name": "bytes", "configuration": {{"endian": "little"}}}}]}}"#
            )
        };
        std::fs::write(p.join("zarr.json"), meta(0)).unwrap();
        // A chunk file of `v`, stamped as modified `secs` seconds after the epoch's tick below.
        let write = |x: usize, v: u8, secs: u64| {
            let f = std::fs::File::create(p.join(format!("c/0/{x}"))).unwrap();
            std::io::Write::write_all(&mut &f, &[v; 64]).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + secs)).unwrap();
        };
        write(0, 7, 0);
        write(1, 9, 0);
        let node = Node::local(&p);
        let (a, b) = (read_array(&node).unwrap(), read_array(&node).unwrap());
        assert_eq!(a.cache.0, b.cache.0, "one handle for the arrays open of the same document");
        // A window over part of both chunks: the first array keeps them, the second has them.
        let (start, shape) = (&[2usize, 4][..], &[4usize, 8][..]);
        let row = |l: u8, r: u8| [[l; 4], [r; 4]].concat();
        assert_eq!(read_region(&a, start, shape).unwrap(), row(7, 9).repeat(4));
        assert!(crate::block_cache::contains(b.cache.0, 0, 0) && crate::block_cache::contains(b.cache.0, 1, 0));
        assert_eq!(read_region(&b, start, shape).unwrap(), row(7, 9).repeat(4));
        // A chunk rewritten since (modified later) does not match the stamp it was kept with: the
        // second array reads it anew and replaces the shared entry, which the first then places,
        // its stamp being the file's.
        write(1, 5, 10);
        assert_eq!(read_region(&b, start, shape).unwrap(), row(7, 5).repeat(4));
        assert_eq!(read_region(&a, start, shape).unwrap(), row(7, 5).repeat(4));
        // Another metadata document, another handle; the chunks go with the last of the arrays.
        std::fs::write(p.join("zarr.json"), meta(1)).unwrap();
        // (a store keeps the documents it read: a new one reads the changed document)
        let other = read_array(&Node::local(&p)).unwrap();
        assert_ne!(other.cache.0, a.cache.0);
        let id = a.cache.0;
        drop(a);
        assert!(crate::block_cache::contains(id, 0, 0), "kept while an array of the handle is open");
        drop(b);
        assert!(!crate::block_cache::contains(id, 0, 0) && !crate::block_cache::contains(id, 1, 0));
        assert_eq!(read_array(&Node::local(&p)).unwrap().cache.0, other.cache.0);
    }

    /// A shard rewritten with another layout is read by every array open at once through its new
    /// index: an array that kept the old index re-reads it, and never keeps for the others what
    /// the old index decoded from the new file.
    #[test]
    fn a_shard_rewritten_in_another_layout_is_read_through_its_new_index() {
        let _guard = crate::block_cache::tests::cache_test_guard(512 << 20);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shard.zarr");
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        std::fs::write(
            p.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [2, 8], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [2, 8]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "sharding_indexed", "configuration": {"chunk_shape": [1, 8],
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}], "index_location": "end"}}]}"#,
        )
        .unwrap();
        // Two inner chunks of 8 bytes: rows 0 and 1 in the shard's order `first`, then the index.
        let write = |rows: [(u8, u64); 2], secs: u64| {
            let mut shard: Vec<u8> = Vec::new();
            let mut index = [(0u64, 0u64); 2];
            for (value, row) in rows.iter() {
                index[*row as usize] = (shard.len() as u64, 8);
                shard.extend_from_slice(&[*value; 8]);
            }
            for (o, l) in index {
                shard.extend_from_slice(&o.to_le_bytes());
                shard.extend_from_slice(&l.to_le_bytes());
            }
            let f = std::fs::File::create(p.join("c/0/0")).unwrap();
            std::io::Write::write_all(&mut &f, &shard).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + secs)).unwrap();
        };
        write([(1, 0), (2, 1)], 0);
        let node = Node::local(&p);
        let (a, b) = (read_array(&node).unwrap(), read_array(&node).unwrap());
        // Row 0 only: the first array keeps its inner chunk, and the shard's index.
        assert_eq!(read_region(&a, &[0, 2], &[1, 4]).unwrap(), [1u8; 4]);
        // Rewritten with the rows swapped in the file: row 0 is 7s, row 1 is 9s, the same size.
        write([(9, 1), (7, 0)], 10);
        // Row 1, which the first array has not kept, is decoded through the index of the new shard.
        assert_eq!(read_region(&a, &[1, 2], &[1, 4]).unwrap(), [9u8; 4], "the array that kept the old index");
        assert_eq!(read_region(&b, &[0, 2], &[2, 4]).unwrap(), [[7u8; 4], [9; 4]].concat(), "the array that did not");
    }

    /// An array keeps and places the chunks it read whatever the age of their file, as before
    /// arrays shared them; another array places them only from a file changed at least 2 seconds
    /// before it was read and still as it was: a file system's timestamps may not tell a later
    /// change within their tick from it.
    #[test]
    fn a_chunk_modified_just_now_is_kept_by_its_array_only() {
        let _guard = crate::block_cache::tests::cache_test_guard(512 << 20);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fresh.zarr");
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        std::fs::write(
            p.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [8, 16], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [8, 8]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}"#,
        )
        .unwrap();
        std::fs::write(p.join("c/0/0"), [3u8; 64]).unwrap();
        std::fs::write(p.join("c/0/1"), [4u8; 64]).unwrap();
        // The node settles files after 2 seconds, so the files just written are not settled yet.
        let node = Node::local_with_settle(&p, std::time::Duration::from_secs(2));
        let (a, b) = (read_array(&node).unwrap(), read_array(&node).unwrap());
        let window = (&[2usize, 4][..], &[4usize, 8][..]);
        let row = |l: u8, r: u8| [[l; 4], [r; 4]].concat().repeat(4);
        assert_eq!(read_region(&a, window.0, window.1).unwrap(), row(3, 4));
        assert!(crate::block_cache::contains(a.cache.0, 0, 0), "kept by the array that read it, as on a settled file");
        assert_eq!(read_region(&a, window.0, window.1).unwrap(), row(3, 4));
        // Rewritten in the same tick, the same size: the array that read it still has it kept, the
        // other, which cannot tell the file from the one it kept, reads the file.
        std::fs::write(p.join("c/0/0"), [6u8; 64]).unwrap();
        assert_eq!(read_region(&b, window.0, window.1).unwrap(), row(6, 4));
        assert_eq!(node.stamp("c/0/0"), None);
    }

    /// Two directories whose names differ only in bytes that are not UTF-8 are two stores: their
    /// arrays do not share a handle (nor chunks) whatever their names look like in a message.
    #[cfg(unix)]
    #[cfg_attr(target_os = "macos", ignore = "APFS rejects invalid UTF-8 filenames (EILSEQ)")]
    #[test]
    fn directories_named_with_different_invalid_utf8_do_not_share_chunks() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let meta = r#"{"zarr_format": 3, "node_type": "array", "shape": [8, 8], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [8, 8]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}"#;
        let store = |byte: u8| {
            let p = dir.path().join(std::ffi::OsStr::from_bytes(&[b's', byte, b'.', b'z']));
            std::fs::create_dir_all(p.join("c/0")).unwrap();
            std::fs::write(p.join("zarr.json"), meta).unwrap();
            std::fs::write(p.join("c/0/0"), [byte; 64]).unwrap();
            p
        };
        let (p1, p2) = (store(0x80), store(0x81));
        assert_eq!(p1.display().to_string(), p2.display().to_string(), "the names look alike");
        let (a, b) = (read_array(&Node::local(&p1)).unwrap(), read_array(&Node::local(&p2)).unwrap());
        assert_ne!(a.cache.0, b.cache.0, "one handle for two stores");
        assert_eq!(read_region(&a, &[2, 2], &[2, 2]).unwrap(), [0x80u8; 4]);
        assert_eq!(read_region(&b, &[2, 2], &[2, 2]).unwrap(), [0x81u8; 4]);
    }

    /// A dataset per thread over one local array reads what one reader does, the chunks being
    /// decoded and kept by whichever thread comes first.
    #[test]
    fn a_dataset_per_thread_reads_the_values_of_one_reader() {
        let _guard = crate::block_cache::tests::cache_test_guard(512 << 20);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("threads.zarr");
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        std::fs::write(
            p.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [4, 64, 64], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [1, 16, 16]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}]}"#,
        )
        .unwrap();
        for b in 0..4usize {
            for y in 0..4usize {
                std::fs::create_dir_all(p.join(format!("c/{b}/{y}"))).unwrap();
                for x in 0..4usize {
                    let chunk: Vec<u8> = (0..256).map(|i| (b * 61 + y * 17 + x * 5 + i) as u8).collect();
                    std::fs::write(p.join(format!("c/{b}/{y}/{x}")), chunk).unwrap();
                }
            }
        }
        let windows: Vec<[usize; 2]> = (0..12).map(|i| [(i * 5) % 40 + 3, (i * 11) % 40 + 7]).collect();
        let read = |a: &Array, w: &[usize; 2]| read_region(a, &[0, w[0], w[1]], &[4, 20, 20]).unwrap();
        let alone: Vec<Vec<u8>> = {
            let a = read_array(&Node::local(&p)).unwrap();
            windows.iter().map(|w| read(&a, w)).collect()
        };
        crate::block_cache::clear();
        let threads: Vec<Vec<Vec<u8>>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|t| {
                    let (p, windows) = (&p, &windows);
                    s.spawn(move || {
                        let a = read_array(&Node::local(p)).unwrap();
                        windows.iter().skip(t).step_by(4).map(|w| read(&a, w)).collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (t, got) in threads.iter().enumerate() {
            for (k, values) in got.iter().enumerate() {
                assert_eq!(values, &alone[t + 4 * k], "window {}", t + 4 * k);
            }
        }
    }

    /// Chunks stored in Fortran order (v2, little- and big-endian) and transposed (v3: by the
    /// chunk, in shards read by parts and in shards decoded whole), which are read in place rather
    /// than copied into C order, give their elements where they are, across chunks and at the
    /// arrays' edges: read whole, by a window and by a decimated read.
    #[test]
    fn chunks_stored_transposed_are_read_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (shape, rows, cols) = ([2usize, 9, 11], 9, 11);
        let grid_of = |chunks: &[usize]| -> Vec<Vec<usize>> {
            let counts: Vec<usize> = shape.iter().zip(chunks).map(|(s, c)| s.div_ceil(*c)).collect();
            (0..counts.iter().product()).map(|j| unravel(j, &counts)).collect()
        };
        let mut stores = Vec::new();
        // Zarr v2 in Fortran order: two bands, and one.
        for (name, dtype, big) in [("f_le", "<u2", false), ("f_be", ">u2", true)] {
            let p = dir.path().join(format!("{name}.zarr"));
            std::fs::create_dir_all(&p).unwrap();
            let zarray = format!(
                r#"{{"zarr_format": 2, "shape": [2, 9, 11], "chunks": [2, 4, 5], "dtype": "{dtype}",
                "compressor": null, "fill_value": 0, "order": "F", "filters": null}}"#
            );
            std::fs::write(p.join(".zarray"), zarray).unwrap();
            for g in grid_of(&[2, 4, 5]) {
                let key = g.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(".");
                std::fs::write(p.join(key), stored_chunk(&shape, &[2, 4, 5], &g, &[2, 1, 0], big)).unwrap();
            }
            stores.push((p, 2));
        }
        let p = dir.path().join("f_2d.zarr");
        std::fs::create_dir_all(&p).unwrap();
        let zarray = r#"{"zarr_format": 2, "shape": [9, 11], "chunks": [4, 5], "dtype": "<u2",
            "compressor": {"id": "zlib", "level": 1}, "fill_value": 0, "order": "F", "filters": null}"#;
        std::fs::write(p.join(".zarray"), zarray).unwrap();
        for g in grid_of(&[1, 4, 5]).into_iter().filter(|g| g[0] == 0) {
            let chunk = stored_chunk(&[9, 11], &[4, 5], &g[1..], &[1, 0], false);
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut z, &chunk).unwrap();
            std::fs::write(p.join(format!("{}.{}", g[1], g[2])), z.finish().unwrap()).unwrap();
        }
        stores.push((p, 1));
        // Zarr v3 transposed: by the chunk; in shards of 2 x 8 x 10, inner chunks of 1 x 4 x 5,
        // read by parts, or decoded whole under a CRC32C checksum.
        let bytes = r#"{"name": "bytes", "configuration": {"endian": "little"}}"#;
        let transpose = |order: &[usize]| format!(r#"{{"name": "transpose", "configuration": {{"order": {order:?}}}}}"#);
        let v3 = |name: &str, chunks: [usize; 3], codecs: String| {
            let p = dir.path().join(format!("{name}.zarr"));
            std::fs::create_dir_all(&p).unwrap();
            let zarr = format!(
                r#"{{"zarr_format": 3, "node_type": "array", "shape": [2, 9, 11], "data_type": "uint16",
                "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": {chunks:?}}}}},
                "chunk_key_encoding": {{"name": "default", "configuration": {{"separator": "/"}}}}, "fill_value": 0,
                "codecs": [{codecs}]}}"#
            );
            std::fs::write(p.join("zarr.json"), zarr).unwrap();
            p
        };
        let p = v3("t", [2, 4, 5], format!("{}, {bytes}", transpose(&[1, 2, 0])));
        for g in grid_of(&[2, 4, 5]) {
            std::fs::create_dir_all(p.join(format!("c/{}/{}", g[0], g[1]))).unwrap();
            std::fs::write(p.join(format!("c/{}/{}/{}", g[0], g[1], g[2])), stored_chunk(&shape, &[2, 4, 5], &g, &[1, 2, 0], false))
                .unwrap();
        }
        stores.push((p, 2));
        for (name, whole) in [("s_parts", false), ("s_whole", true)] {
            let inner = format!("{}, {bytes}", transpose(&[2, 0, 1]));
            let checksum = if whole { r#", {"name": "crc32c"}"# } else { "" };
            let codecs = format!(
                r#"{{"name": "sharding_indexed", "configuration": {{"chunk_shape": [1, 4, 5], "codecs": [{inner}],
                "index_codecs": [{bytes}, {{"name": "crc32c"}}], "index_location": "end"}}}}{checksum}"#
            );
            let p = v3(name, [2, 8, 10], codecs);
            for g in grid_of(&[2, 8, 10]) {
                // The shard's inner chunks, then its index and the index's (unchecked) checksum.
                let (mut shard, mut index) = (Vec::new(), Vec::new());
                for j in 0..8 {
                    let ig = unravel(j, &[2, 2, 2]);
                    let at: Vec<usize> = (0..3).map(|d| g[d] * [2, 8, 10][d] / [1, 4, 5][d] + ig[d]).collect();
                    let chunk = stored_chunk(&shape, &[1, 4, 5], &at, &[2, 0, 1], false);
                    index.extend_from_slice(&(shard.len() as u64).to_le_bytes());
                    index.extend_from_slice(&(chunk.len() as u64).to_le_bytes());
                    shard.extend_from_slice(&chunk);
                }
                shard.extend_from_slice(&index);
                shard.extend_from_slice(&[0; 4]);
                if whole {
                    shard.extend_from_slice(&[0; 4]);
                }
                std::fs::create_dir_all(p.join(format!("c/{}/{}", g[0], g[1]))).unwrap();
                std::fs::write(p.join(format!("c/{}/{}/{}", g[0], g[1], g[2])), shard).unwrap();
            }
            stores.push((p, 2));
        }
        for (p, bands) in stores {
            let name = p.display().to_string();
            // The elements at rows `rs` and columns `cs` of each band, band by band.
            let picked = |rs: &[usize], cs: &[usize]| -> Vec<f64> {
                let mut out = Vec::new();
                for b in 0..bands {
                    for &r in rs {
                        out.extend(cs.iter().map(|&c| f64::from(value_at(&[b, r, c]))));
                    }
                }
                out
            };
            let all = read(&p).unwrap().raster.data.to_f64_vec();
            assert_eq!(all, picked(&(0..rows).collect::<Vec<_>>(), &(0..cols).collect::<Vec<_>>()), "{name}: read whole");
            let options = crate::WindowOptions { bands: (1..=bands).collect(), overview: None };
            let mut r = crate::LazyRaster::open(&name).unwrap();
            let window = r.read_window(crate::Window::new(3, 2, 6, 5), &options).unwrap();
            assert_eq!(window.raster.data.to_f64_vec(), picked(&[2, 3, 4, 5, 6], &[3, 4, 5, 6, 7, 8]), "{name}: a window");
            // The chunks the window covers in part, kept decoded, give the same elements.
            let again = r.read_window(crate::Window::new(3, 2, 6, 5), &options).unwrap();
            assert_eq!(again.raster.data.to_f64_vec(), window.raster.data.to_f64_vec(), "{name}: a window again");
            let (cs, rs) = ([10, 0, 4, 5, 4], [8, 3, 0]);
            let sampled = r.read_sampled(&cs, &rs, &options).unwrap().unwrap();
            assert_eq!(sampled.to_f64_vec(), picked(&rs, &cs), "{name}: a decimated read");
        }
    }

    /// A chunk of 32768 x 32768 bytes in Fortran order (1 GiB, read under the option, since GDAL's
    /// rule counts it twice) is read in place, by a 1 x 1 window and by a decimated read, holding
    /// the chunk once, as a chunk in C order is held: peak memory under 1.2 GiB, in a process of
    /// its own. It was copied into C order, a second 1 GiB, and the process was killed in a 2 GiB
    /// cgroup.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunk_of_1_gib_in_fortran_order_is_read_holding_it_once() {
        crate::par::alone(600, || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("one.zarr");
            std::fs::create_dir_all(&path).unwrap();
            let zarray = r#"{"zarr_format": 2, "shape": [32768, 32768], "chunks": [32768, 32768], "dtype": "|u1",
                "compressor": {"id": "zstd", "level": 1}, "fill_value": 7, "order": "F", "filters": null}"#;
            std::fs::write(path.join(".zarray"), zarray).unwrap();
            std::fs::write(path.join("0.0"), zeros_zstd(8192)).unwrap();
            let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
            let window = crate::Window::new(32000, 5, 1, 1);
            let e = r.read_window(window, &crate::WindowOptions::default()).map(|_| ()).unwrap_err().to_string();
            assert!(e.contains("tile allocation would require 2147483648 bytes"), "{e}");
            crate::config::push_scope([("TERRIO_ZARR_ALLOW_BIG_TILE_SIZE".to_string(), Some("YES".to_string()))].into());
            let one = r.read_window(window, &crate::WindowOptions::default()).unwrap();
            assert_eq!(one.raster.data.to_f64_vec(), vec![0.0], "the chunk's value, not the fill value");
            let picks: Vec<usize> = (0..64).map(|i| i * 512 + 256).collect();
            let decimated = r.read_sampled(&picks, &picks, &crate::WindowOptions::default()).unwrap().unwrap();
            assert_eq!(decimated.to_f64_vec(), vec![0.0; 64 * 64]);
            crate::config::pop_scope();
            let peak = peak_memory();
            eprintln!("peak {peak} bytes");
            peak < (12 << 30) / 10
        });
    }

    /// A chunk whose decoding allocates more than the memory the process can use is refused before
    /// its buffer is reserved, whatever its order: where the system overcommits memory (a cgroup's
    /// limit, no address-space limit), the reservation succeeds and the process is killed as the
    /// decoder writes it. In a process of its own whose resident-set limit (which the usable memory
    /// counts, and Linux does not enforce) is 64 MiB: chunks of 128 MiB (64 KB of Zstandard)
    /// refused, one of 32 MiB read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunk_decoding_to_more_than_the_usable_memory_is_refused() {
        crate::par::alone(120, || {
            let limit = libc::rlimit { rlim_cur: 64 << 20, rlim_max: libc::RLIM_INFINITY };
            // SAFETY: `limit` is a valid rlimit, read by the call.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_RSS, &limit) }, 0);
            assert_eq!(crate::dataset::fallible::usable_memory(), Some(64 << 20));
            let dir = tempfile::tempdir().unwrap();
            let store = |name: &str, order: &str, rows: usize| {
                let path = dir.path().join(format!("{name}.zarr"));
                std::fs::create_dir_all(&path).unwrap();
                let zarray = format!(
                    r#"{{"zarr_format": 2, "shape": [{rows}, 16384], "chunks": [{rows}, 16384], "dtype": "|u1",
                    "compressor": {{"id": "zstd", "level": 1}}, "fill_value": 7, "order": "{order}", "filters": null}}"#
                );
                std::fs::write(path.join(".zarray"), zarray).unwrap();
                std::fs::write(path.join("0.0"), zeros_zstd(rows / 8)).unwrap();
                let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
                r.read_window(crate::Window::new(16000, 5, 1, 1), &crate::WindowOptions::default()).map(|d| d.raster.data.to_f64_vec())
            };
            for order in ["F", "C"] {
                let e = store(&format!("big-{order}"), order, 8192).unwrap_err().to_string();
                let want = "cannot allocate a Zarr chunk's decoded bytes: 134217793 bytes, more than the 67108864 bytes of memory \
                            the process can use";
                assert!(e.contains(want), "{order}: {e}");
                assert_eq!(store(&format!("small-{order}"), order, 2048).unwrap(), vec![0.0], "{order}");
            }
            true
        });
    }

    /// Sets this process's resident-set limit to `bytes`, its hard limit kept: the memory the
    /// process can use counts that limit, which Linux does not enforce, so nothing is exhausted.
    #[cfg(target_os = "linux")]
    fn limit_resident_set(bytes: u64) {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid rlimit, written by the first call and read by the second.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_RSS, &mut limit) }, 0);
        limit.rlim_cur = bytes;
        // SAFETY: as above.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_RSS, &limit) }, 0, "a resident-set limit of {bytes} bytes");
    }

    /// The readers decode chunks at once as the memory the process can use allows: they ask
    /// [`decoding_at_once`], which measures that memory and applies the rule to it. In a process of
    /// its own, of 4 threads, whose resident-set limit (which the usable memory counts, and Linux
    /// does not enforce) is set in turn: chunks of 64 MiB are decoded one at a time under 128 MiB,
    /// two at a time under 256 MiB, on the whole pool under 512 MiB; chunks of 16 MiB on the whole
    /// pool under each. Fed no measure of the memory (or any constant), the rule decoded stores of
    /// two and four 1 GiB chunks all at once in a 2 GiB cgroup, where the process was killed.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_chunks_decoded_at_once_follow_the_memory_the_process_can_use() {
        crate::par::alone(60, || {
            // SAFETY: in the test's own process, on its one test thread, before its pool starts.
            unsafe { std::env::set_var("RAYON_NUM_THREADS", "4") };
            assert_eq!(crate::par::threads(), 4);
            for (limit, want) in [(128u64 << 20, 1), (256 << 20, 2), (512 << 20, 4)] {
                limit_resident_set(limit);
                assert_eq!(crate::dataset::fallible::usable_memory(), Some(limit));
                assert_eq!(decoding_at_once(64 << 20), want, "chunks of 64 MiB under {limit} bytes");
                assert_eq!(decoding_at_once(16 << 20), 4, "chunks of 16 MiB under {limit} bytes");
            }
            true
        });
    }

    /// A chunk whose elements are converted to the array's type counts their converted copy, a
    /// buffer of its own beside the decoded bytes, against the memory the process can use. In a
    /// process of its own whose resident-set limit is 64 MiB: a chunk of 4096 x 4096 `float16`
    /// elements, read as Float32 (32 MiB decoded, 64 MiB converted), is refused; the same chunk of
    /// `uint16` elements, read as stored (32 MiB decoded), is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_converted_chunk_counts_its_converted_copy_against_the_usable_memory() {
        crate::par::alone(120, || {
            limit_resident_set(64 << 20);
            assert_eq!(crate::dataset::fallible::usable_memory(), Some(64 << 20));
            let dir = tempfile::tempdir().unwrap();
            let read = |dtype: &str| {
                let path = dir.path().join(format!("{}.zarr", &dtype[1..]));
                std::fs::create_dir_all(&path).unwrap();
                let zarray = format!(
                    r#"{{"zarr_format": 2, "shape": [4096, 4096], "chunks": [4096, 4096], "dtype": "{dtype}",
                    "compressor": {{"id": "zstd", "level": 1}}, "fill_value": 7, "order": "C", "filters": null}}"#
                );
                std::fs::write(path.join(".zarray"), zarray).unwrap();
                // 32 MiB of zeros: elements of 0.
                std::fs::write(path.join("0.0"), zeros_zstd(256)).unwrap();
                let mut r = crate::LazyRaster::open(path.to_str().unwrap()).unwrap();
                r.read_window(crate::Window::new(4000, 5, 1, 1), &crate::WindowOptions::default()).map(|d| d.raster.data.to_f64_vec())
            };
            assert_eq!(read("<u2").unwrap(), vec![0.0], "uint16");
            let e = read("<f2").unwrap_err().to_string();
            let want = "cannot allocate a Zarr chunk's decoded bytes: 100663361 bytes, more than the 67108864 bytes of memory the \
                        process can use";
            assert!(e.contains(want), "float16: {e}");
            true
        });
    }

    /// An array's `zarr_format` must be its file's version, as GDAL 3.12.1 requires it (rasterio
    /// 1.5.0 on a v2 store saying 65535: "Invalid value for zarr_format: 65535"; on a v3 store
    /// saying 2: "Unhandled zarr_format value"): other values, and none, are refused at open.
    #[test]
    fn zarr_format_is_the_version_the_file_holds() {
        let dir = tempfile::tempdir().unwrap();
        let v2 = |format: &str| {
            let p = dir.path().join(format!("v2-{}.zarr", format.replace(|c: char| !c.is_alphanumeric(), "_")));
            std::fs::create_dir_all(&p).unwrap();
            let zarray = format!(
                r#"{{{format} "shape": [2, 2], "chunks": [2, 2], "dtype": "|u1", "compressor": null, "fill_value": 7, "order": "C", "filters": null}}"#
            );
            std::fs::write(p.join(".zarray"), zarray).unwrap();
            read(&p).map(|ds| ds.raster.data.to_f64_vec())
        };
        assert_eq!(v2(r#""zarr_format": 2,"#).unwrap(), vec![7.0; 4]);
        assert_eq!(v2(r#""zarr_format": "2","#).unwrap(), vec![7.0; 4]);
        for (format, shown) in [(r#""zarr_format": 65535,"#, "65535"), (r#""zarr_format": 3,"#, "3"), ("", "")] {
            let e = v2(format).unwrap_err().to_string();
            assert_eq!(e, format!("Zarr: Invalid value for zarr_format: {shown}"), "{format}");
        }
        let v3 = |format: &str| {
            let p = dir.path().join(format!("v3-{}.zarr", format.replace(|c: char| !c.is_alphanumeric(), "_")));
            std::fs::create_dir_all(&p).unwrap();
            let zarr = format!(
                r#"{{{format} "node_type": "array", "shape": [2, 2], "data_type": "uint8",
                "chunk_grid": {{"name": "regular", "configuration": {{"chunk_shape": [2, 2]}}}},
                "chunk_key_encoding": {{"name": "default", "configuration": {{"separator": "/"}}}}, "fill_value": 7,
                "codecs": [{{"name": "bytes", "configuration": {{"endian": "little"}}}}]}}"#
            );
            std::fs::write(p.join("zarr.json"), zarr).unwrap();
            read(&p).map(|ds| ds.raster.data.to_f64_vec())
        };
        assert_eq!(v3(r#""zarr_format": 3,"#).unwrap(), vec![7.0; 4]);
        for format in [r#""zarr_format": 2,"#, r#""zarr_format": 65535,"#, ""] {
            assert_eq!(v3(format).unwrap_err().to_string(), "Zarr: Unhandled zarr_format value", "{format}");
        }
    }

    #[test]
    fn zarr_v3_and_stac_data_type_names() {
        // Persisted in Zarr v3 `data_type` and STAC `data_type`: wbraster's names must stay these.
        use DataType::*;
        let names = [
            (U8, "uint8"),
            (I8, "int8"),
            (U16, "uint16"),
            (I16, "int16"),
            (U32, "uint32"),
            (I32, "int32"),
            (U64, "uint64"),
            (I64, "int64"),
            (F32, "float32"),
            (F64, "float64"),
        ];
        for (t, name) in names {
            assert_eq!(t.as_str(), name);
        }
    }

    /// The inner chunks of one run of a local shard, fetched in one read, are decoded several at
    /// once on the pool: a window inside one shard (one chunk of the grid) is decoded as many inner
    /// chunks at once as the pool runs, as unsharded chunks are.
    #[test]
    fn a_runs_inner_chunks_are_decoded_on_the_pool() {
        if crate::par::threads() < 2 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("run.zarr");
        std::fs::create_dir_all(store.join("c/0")).unwrap();
        std::fs::write(
            store.join("zarr.json"),
            r#"{"zarr_format": 3, "node_type": "array", "shape": [8, 8], "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [8, 8]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}}, "fill_value": 0,
            "codecs": [{"name": "sharding_indexed", "configuration": {"chunk_shape": [1, 8],
                "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}], "index_location": "end"}}]}"#,
        )
        .unwrap();
        // Eight rows of eight bytes, back to back: one run; then the index.
        let mut shard: Vec<u8> = (0..64).collect();
        for row in 0..8u64 {
            shard.extend_from_slice(&(row * 8).to_le_bytes());
            shard.extend_from_slice(&8u64.to_le_bytes());
        }
        std::fs::write(store.join("c/0/0"), &shard).unwrap();
        let a = read_array(&Node::local(&store)).unwrap();
        // (rows handed, chunks being handed now, most at once, whether the wait timed out): the
        // first chunk handed waits up to 10 s for a second one to be handed at the same time
        // (tests sharing the pool delay it; one keeping every pool thread busy for 10 s would fail
        // this test).
        let state = std::sync::Mutex::new((Vec::new(), 0usize, 0usize, false));
        let overlap = std::sync::Condvar::new();
        let put = |bytes: &[u8], _: &[usize], origin: &[usize], _: &[usize]| {
            let mut s = state.lock().unwrap();
            s.0.push((origin[0], bytes.to_vec()));
            s.1 += 1;
            s.2 = s.2.max(s.1);
            overlap.notify_all();
            if !s.3 {
                let (mut g, wait) = overlap.wait_timeout_while(s, std::time::Duration::from_secs(10), |s| s.2 < 2).unwrap();
                g.3 |= wait.timed_out();
                s = g;
            }
            s.1 -= 1;
        };
        // On the pool, as a read's chunks are: a call from outside it runs serially while
        // another test's call holds the pool.
        crate::par::install(|| {
            decode_chunk(&a, &[0, 0], false, (crate::par::threads(), false), (None, None), None, &|_, _| true, (&put, None))
        })
        .unwrap();
        let (mut rows, _, most, _) = state.into_inner().unwrap();
        rows.sort();
        assert_eq!(rows, (0..8).map(|r| (r, (r * 8..r * 8 + 8).map(|v| v as u8).collect::<Vec<_>>())).collect::<Vec<_>>());
        assert!(most > 1, "the run's eight inner chunks were decoded one at a time");
    }

    #[test]
    fn sharded_v3_inner_chunk_size_limit_and_overlapping_run_merge() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("sharded_limit.zarr");
        std::fs::create_dir_all(store.join("c/0")).unwrap();
        let meta = r#"{
            "zarr_format": 3,
            "node_type": "array",
            "shape": [4, 4],
            "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [4, 4]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": 0,
            "codecs": [{
                "name": "sharding_indexed",
                "configuration": {
                    "chunk_shape": [2, 2],
                    "codecs": [
                        {"name": "bytes", "configuration": {"endian": "little"}},
                        {"name": "gzip", "configuration": {"level": 1}}
                    ],
                    "index_codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
                    "index_location": "end"
                }
            }]
        }"#;
        std::fs::write(store.join("zarr.json"), meta).unwrap();

        // A shard index claiming an inner chunk larger than MAX_CHUNK_BYTES is refused before fetching.
        let mut bad_shard = Vec::new();
        bad_shard.extend_from_slice(&0u64.to_le_bytes());
        bad_shard.extend_from_slice(&((MAX_CHUNK_BYTES as u64) + 1).to_le_bytes());
        for _ in 1..4 {
            bad_shard.extend_from_slice(&u64::MAX.to_le_bytes());
            bad_shard.extend_from_slice(&u64::MAX.to_le_bytes());
        }
        std::fs::write(store.join("c/0/0"), &bad_shard).unwrap();
        let err = read(&store).unwrap_err();
        assert!(matches!(err, Error::ResourceLimit(_)), "expected ResourceLimit, got: {err:?}");

        // Nested/overlapping inner-chunk entries within one span merge into a single range request.
        {
            use crate::sparse::{ObjectRange, SparseObjects};
            use std::io::Write as _;
            use std::sync::Arc;
            let gzip_bytes = |payload: &[u8]| {
                let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                enc.write_all(payload).unwrap();
                enc.finish().unwrap()
            };
            let inner1 = gzip_bytes(&[11, 12, 13, 14]);
            let inner2 = gzip_bytes(&[21, 22, 23, 24]);
            let inner0_plain = gzip_bytes(&[1, 2, 3, 4]);
            // Embed inner1 (at offset 32) and inner2 (at offset 8500, past MERGE_GAP from inner1)
            // inside a valid gzip FEXTRA header of inner0 (spanning 0..~9000).
            let extra_len: usize = 9000;
            let mut extra = vec![0u8; extra_len];
            extra[20..20 + inner1.len()].copy_from_slice(&inner1);
            extra[8500..8500 + inner2.len()].copy_from_slice(&inner2);
            let mut inner0 = Vec::with_capacity(inner0_plain.len() + extra_len + 2);
            inner0.extend_from_slice(&inner0_plain[..10]);
            inner0[3] |= 0x04; // FEXTRA flag
            inner0.extend_from_slice(&(extra_len as u16).to_le_bytes());
            inner0.extend_from_slice(&extra);
            inner0.extend_from_slice(&inner0_plain[10..]);

            let mut index_bytes = Vec::with_capacity(64);
            let entries: [(u64, u64); 4] =
                [(0, inner0.len() as u64), (12 + 20, inner1.len() as u64), (12 + 8500, inner2.len() as u64), (u64::MAX, u64::MAX)];
            for (o, l) in entries {
                index_bytes.extend_from_slice(&o.to_le_bytes());
                index_bytes.extend_from_slice(&l.to_le_bytes());
            }

            let objects = Arc::new(SparseObjects::new());
            let mut array = loop {
                match ZarrArray::open_objects(objects.clone(), "store.zarr", "") {
                    Ok(a) => break a,
                    Err(_) if objects.has_missing() => {
                        for (key, range) in objects.missing() {
                            let data =
                                if key == "zarr.json" && range == ObjectRange::Whole { Some(meta.as_bytes().to_vec()) } else { None };
                            objects.insert(&key, range, data);
                        }
                    }
                    Err(e) => panic!("unexpected open_objects error: {e}"),
                }
            };
            objects.insert("c/0/0", ObjectRange::Suffix(64), Some(index_bytes));
            let _ = array.read(crate::Window::new(0, 0, 4, 4), &[1]);
            let shard_ranges: Vec<ObjectRange> = objects.missing().into_iter().filter(|(k, _)| k == "c/0/0").map(|(_, r)| r).collect();
            assert_eq!(
                shard_ranges,
                vec![ObjectRange::At(0, inner0.len() as u64)],
                "overlapping inner chunks should merge into one range request"
            );
            objects.insert("c/0/0", ObjectRange::At(0, inner0.len() as u64), Some(inner0));
            let ds = array.read(crate::Window::new(0, 0, 4, 4), &[1]).unwrap();
            let vals = ds.to_f64_vec();
            assert_eq!(vals[0], 1.0);
            assert_eq!(vals[2], 11.0);
            assert_eq!(vals[8], 21.0);
        }
    }

    #[test]
    fn zarr_read_sampled_respects_cancellation() {
        use crate::cancel::{CancelToken, Cancellation};
        let dir = tempfile::tempdir().unwrap();
        let zarr_path = dir.path().join("chunked.zarr");
        let cfg = crate::raster::RasterConfig { cols: 64, rows: 64, bands: 1, data_type: DataType::U8, ..Default::default() };
        let ds = RasterDataset::new(
            crate::raster::Raster::from_data_native(cfg, RasterData::U8((0..64 * 64).map(|i| (i % 251) as u8).collect())).unwrap(),
            false,
        );
        let mut opts = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Zarr), ..Default::default() };
        opts.creation_options.push(("FORMAT".into(), "ZARR_V3".into()));
        opts.creation_options.push(("BLOCKSIZE".into(), "16,16".into()));
        crate::write_raster_dataset(&ds, zarr_path.to_str().unwrap(), &opts).unwrap();

        let mut lazy = crate::LazyRaster::open(zarr_path.to_str().unwrap()).unwrap();
        let token = CancelToken::new();
        token.cancel();
        let cancel = Cancellation::from_token(token);

        let cols = [0, 16, 32, 48];
        let rows = [0, 16, 32, 48];
        let err = lazy.read_sampled_with_cancel(&cols, &rows, &crate::WindowOptions::default(), Some(&cancel));
        assert!(matches!(err, Err(Error::Cancelled)), "expected Cancelled from read_sampled_with_cancel, got: {err:?}");

        let resampled_err = lazy.read_resampled_with_cancel(
            &crate::ResampledReadOptions { size: (8, 8), resampling: crate::ops::Resampling::Nearest, ..Default::default() },
            Some(&cancel),
        );
        assert!(
            matches!(resampled_err, Err(Error::Cancelled)),
            "expected Cancelled from read_resampled_with_cancel, got: {resampled_err:?}"
        );

        // Uncancelled sampled read still succeeds and preserves sparse chunk selection.
        let ok = lazy.read_sampled_with_cancel(&cols, &rows, &crate::WindowOptions::default(), None).unwrap();
        assert!(ok.is_some());
    }

    /// The warning that an overview level is not used, raised while a local store named as a
    /// location is opened, is redacted as the open's errors are.
    #[cfg(unix)]
    #[test]
    fn local_open_warnings_redact_the_store_location() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("ftp:/user:FAKE-TOKEN@h/ms.zarr");
        let write = |p: std::path::PathBuf, v: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v).unwrap();
        };
        let array = |p: &str, w: usize, h: usize| {
            write(
                store.join(p).join(".zarray"),
                &json!({"zarr_format": 2, "shape": [h, w], "chunks": [h, w], "dtype": "<f4", "compressor": null,
                        "fill_value": "NaN", "order": "C", "filters": null})
                .to_string(),
            );
            write(store.join(p).join(".zattrs"), r#"{"_ARRAY_DIMENSIONS": ["y", "x"]}"#);
        };
        write(store.join(".zgroup"), r#"{"zarr_format": 2}"#);
        write(
            store.join(".zattrs"),
            &json!({
                "multiscales": {"layout": [
                    {"asset": "r10m/b04", "spatial:shape": [4, 6], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]},
                    {"asset": "r20m/b04", "derived_from": "r10m/b04", "spatial:shape": [2, 3]}
                ]},
                "proj:code": "EPSG:32633",
                "spatial:dimensions": ["y", "x"]
            })
            .to_string(),
        );
        for g in ["r10m", "r20m"] {
            write(store.join(g).join(".zgroup"), r#"{"zarr_format": 2}"#);
        }
        array("r10m/b04", 6, 4);
        array("r20m/b04", 3, 2);
        // The group that alone could place the level is not JSON.
        write(store.join("r20m/.zattrs"), "{");
        let node = Node::local(&store).join("r10m/b04");
        let base = Node::local(&store);
        let redaction =
            LocalRedaction::new(&base, Some((&node, "/r10m/b04")), Path::new("ftp://user:FAKE-TOKEN@h/ms.zarr")).map(std::sync::Arc::new);
        let ((header, source), warnings) =
            crate::warnings::capture(|| redacting_warnings(&redaction, || open_node(&node, &[], true).unwrap()));
        assert_eq!(source.levels.len(), 1, "the level is not used");
        assert_eq!((header.raster.cols, header.raster.rows), (6, 4));
        let w = warnings.iter().find(|w| w.contains("overview level")).unwrap_or_else(|| panic!("{warnings:?}"));
        assert!(w.contains("ftp://h/ms.zarr"), "expected the redacted location: {w}");
        assert!(!w.contains("FAKE-TOKEN") && !w.contains("user:"), "leaked credentials: {w}");
    }

    #[cfg(unix)]
    #[test]
    fn local_error_redacts_complete_node_path_when_root_is_an_ancestor_group() {
        let dir = tempfile::tempdir().unwrap();
        let ancestor = dir.path().join("ftp:");
        std::fs::create_dir_all(&ancestor).unwrap();
        std::fs::write(ancestor.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        let node = Node::local(&ancestor).join("user:FAKE-TOKEN@127.0.0.1/missing.zarr");
        let redaction =
            LocalRedaction::new(&node, None, Path::new("ftp://user:FAKE-TOKEN@127.0.0.1/missing.zarr")).map(std::sync::Arc::new);
        let err = read_node(&node, &[]).unwrap_err();
        let redacted = redact_local_error(&redaction, err);
        let msg = redacted.to_string();
        assert!(msg.contains("ftp://127.0.0.1/missing.zarr"), "expected redacted location: {msg}");
        assert!(!msg.contains("FAKE-TOKEN") && !msg.contains("user:"), "leaked credentials: {msg}");

        // Also cover Store::json errors that format the node-relative key separately from store.name.
        let bad_leaf = ancestor.join("user:FAKE-TOKEN@127.0.0.1/missing.zarr");
        std::fs::create_dir_all(&bad_leaf).unwrap();
        std::fs::write(bad_leaf.join(".zarray"), "{not json").unwrap();
        let err = read_node(&node, &[]).unwrap_err();
        let redacted = redact_local_error(&redaction, err);
        let msg = redacted.to_string();
        assert!(msg.contains("ftp://127.0.0.1/missing.zarr"), "expected redacted location: {msg}");
        assert!(!msg.contains("FAKE-TOKEN") && !msg.contains("user:"), "leaked credentials: {msg}");

        // Replacing `full` must not re-match `key` ("a.zarr") inside the inserted `shown` string.
        let host_group = dir.path().join("host_only/ftp:/user:FAKE-TOKEN@h");
        std::fs::create_dir_all(&host_group).unwrap();
        std::fs::write(host_group.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        let leaf_node = Node::local(&host_group).join("a.zarr");
        let leaf_redaction = LocalRedaction::new(&leaf_node, None, Path::new("ftp://user:FAKE-TOKEN@h/a.zarr")).map(std::sync::Arc::new);
        let err = read_node(&leaf_node, &[]).unwrap_err();
        let redacted = redact_local_error(&leaf_redaction, err);
        let msg = redacted.to_string();
        assert!(msg.starts_with("Zarr: ftp://h/a.zarr:"), "unexpected double replacement: {msg}");
        assert!(!msg.contains("FAKE-TOKEN") && !msg.contains("user:"), "leaked credentials: {msg}");

        // For `ZARR:"<store>":/arr`, redacting the store prefix preserves the `/arr` suffix and
        // also redacts chunk-read errors on a lazy `ZarrSource`.
        let store_dir = dir.path().join("zarr_child/ftp:/user:FAKE-TOKEN@h/a.zarr");
        let arr_dir = store_dir.join("arr");
        std::fs::create_dir_all(&arr_dir).unwrap();
        std::fs::write(store_dir.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        std::fs::write(
            arr_dir.join(".zarray"),
            r#"{"zarr_format":2,"shape":[2,2],"chunks":[2,2],"dtype":"<f4","compressor":{"id":"gzip","level":1},"fill_value":0.0,"order":"C","filters":null}"#,
        )
        .unwrap();
        std::fs::write(arr_dir.join("0.0"), b"not valid gzip").unwrap();
        let base_node = Node::local(&store_dir);
        let child_node = base_node.join("arr");
        let store_redaction = LocalRedaction::new(&base_node, Some((&child_node, "/arr")), Path::new("ftp://user:FAKE-TOKEN@h/a.zarr"))
            .map(std::sync::Arc::new);
        let (header, mut source) = open_node(&child_node, &[], true).unwrap();
        source.redaction = store_redaction;
        let lazy_err = crate::cog::WindowSource::read(&mut source, 0, crate::Window::full(header.raster.cols, header.raster.rows), &[1])
            .unwrap_err()
            .to_string();
        assert!(lazy_err.contains("ftp://h/a.zarr/arr/0.0"), "expected preserved array and chunk suffix: {lazy_err}");
        assert!(!lazy_err.contains("FAKE-TOKEN") && !lazy_err.contains("user:"), "leaked credentials: {lazy_err}");

        // Parent-relative selectors (`../missing`) that normalize above the base store node must
        // preserve the normalized selected target (`ftp://h/missing`) without leaking credentials.
        let parent_root = dir.path().join("zarr_parent/ftp:");
        let parent_host = parent_root.join("user:FAKE-TOKEN@h");
        let parent_store = parent_host.join("root.zarr");
        std::fs::create_dir_all(&parent_store).unwrap();
        std::fs::write(parent_root.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        std::fs::write(parent_host.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        std::fs::write(parent_store.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        let parent_base = Node::local(&parent_store);
        let escaped = parent_base.join("../missing");
        let parent_redaction =
            LocalRedaction::new(&parent_base, Some((&escaped, "/../missing")), Path::new("ftp://user:FAKE-TOKEN@h/root.zarr"))
                .map(std::sync::Arc::new);
        let escaped_err = redact_local_error(&parent_redaction, read_node(&escaped, &[]).unwrap_err()).to_string();
        assert!(escaped_err.contains("ftp://h/missing"), "expected normalized target: {escaped_err}");
        assert!(!escaped_err.contains("FAKE-TOKEN") && !escaped_err.contains("user:"), "leaked credentials: {escaped_err}");

        // Selecting `/..` when the parent group is the store root must override the base store
        // mapping so diagnostics name `ftp://h` instead of `ftp://h/root.zarr`.
        let root_host = dir.path().join("zarr_parent_root/ftp:/user:FAKE-TOKEN@h");
        let root_store = root_host.join("root.zarr");
        std::fs::create_dir_all(&root_store).unwrap();
        std::fs::write(root_host.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        std::fs::write(root_store.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
        let root_base = Node::local(&root_store);
        let root_escaped = root_base.join("..");
        let root_redaction = LocalRedaction::new(&root_base, Some((&root_escaped, "/..")), Path::new("ftp://user:FAKE-TOKEN@h/root.zarr"))
            .map(std::sync::Arc::new);
        let root_err = redact_local_error(&root_redaction, read_node(&root_escaped, &[]).unwrap_err()).to_string();
        assert!(root_err.contains("ftp://h:") && !root_err.contains("root.zarr"), "expected store-root target: {root_err}");
        assert!(!root_err.contains("FAKE-TOKEN") && !root_err.contains("user:"), "leaked credentials: {root_err}");

        // Signed-query ancestor stores (normalized paths containing `?` or `#` without `://` or `@`)
        // must also be redacted when Store::json formats the store name and relative key separately,
        // and parent-relative selectors normalize against the original path before query redaction.
        {
            let query_root = dir.path().join("zarr_query/ftp:/h/root.zarr?sig=FAKE-SIG");
            let query_child = query_root.join("child");
            std::fs::create_dir_all(&query_child).unwrap();
            std::fs::write(query_root.join(".zgroup"), r#"{"zarr_format": 2}"#).unwrap();
            std::fs::write(query_child.join(".zarray"), "{not json").unwrap();
            let query_node = Node::local(&query_child);
            let query_redaction =
                LocalRedaction::new(&query_node, None, Path::new("ftp://h/root.zarr?sig=FAKE-SIG/child")).map(std::sync::Arc::new);
            let query_err = redact_local_error(&query_redaction, read_node(&query_node, &[]).unwrap_err()).to_string();
            assert!(query_err.contains("ftp://h/root.zarr"), "expected redacted store location: {query_err}");
            assert!(!query_err.contains("FAKE-SIG") && !query_err.contains("sig="), "leaked signed query: {query_err}");

            let query_escaped = query_node.join("../missing");
            let query_esc_redaction =
                LocalRedaction::new(&query_node, Some((&query_escaped, "/../missing")), Path::new("ftp://h/root.zarr?sig=FAKE-SIG/child"))
                    .map(std::sync::Arc::new);
            let query_esc_err = redact_local_error(&query_esc_redaction, read_node(&query_escaped, &[]).unwrap_err()).to_string();
            assert!(query_esc_err.contains("ftp://h/root.zarr") && !query_esc_err.contains("ftp://h/missing"), "{query_esc_err}");
            assert!(!query_esc_err.contains("FAKE-SIG") && !query_esc_err.contains("sig="), "leaked signed query: {query_esc_err}");
        }
    }

    /// `DIMENSION_NAMES` names the array's dimensions and its coordinate arrays, in v2 and v3, with GeoZarr's
    /// `spatial:dimensions` too, and the store reads as the one written with GDAL's names; wrong names are refused.
    #[test]
    fn dimension_names_name_the_dimensions_and_coordinate_arrays() {
        let (cols, rows) = (16usize, 12usize);
        let values: Vec<u16> = (0..3 * rows * cols).map(|i| i as u16).collect();
        let gt = [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0];
        let r = common::make_raster(cols, rows, 3, RasterData::U16(values.clone()), gt, CrsInfo::from_epsg(32632), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(&r, None, &p, None, &co, &[]).map(|()| p)
        };
        for format in ["ZARR_V2", "ZARR_V3"] {
            let co = [("FORMAT", format), ("GEOREFERENCING_CONVENTION", "SPATIAL_PROJ"), ("DIMENSION_NAMES", "time, lat ,lon")];
            let p = write(&format!("t{format}"), &co).unwrap();
            let array = p.join(format!("t{format}"));
            let dims = if format == "ZARR_V2" {
                serde_json::from_slice::<Value>(&std::fs::read(array.join(".zattrs")).unwrap()).unwrap()["_ARRAY_DIMENSIONS"].clone()
            } else {
                serde_json::from_slice::<Value>(&std::fs::read(array.join("zarr.json")).unwrap()).unwrap()["dimension_names"].clone()
            };
            assert_eq!(dims, json!(["time", "lat", "lon"]), "{format}");
            assert!(p.join("lat").exists() && p.join("lon").exists() && !p.join("X").exists(), "{format}");
            let gdal = write(&format!("g{format}"), &co[..2]).unwrap();
            let (a, b) = (read(&p).unwrap().raster, read(&gdal).unwrap().raster);
            assert_eq!(a.data.as_u16_slice(), Some(&values[..]), "{format}");
            assert_eq!(b.data.as_u16_slice(), Some(&values[..]), "{format}");
            assert_eq!(crate::geo_transform(&a), crate::geo_transform(&b), "{format}");
            assert_eq!(a.crs.epsg, Some(32632), "{format}");
        }
        for wrong in
            ["lat,lon", "time,lat,LAT", "time,,lon", "time,a/b,lon", "time,y,TDims", "time,zarr.json,x", "time,a#b,x", "time,con,x"]
                .into_iter()
                .chain([
                    "time,C:y,x",
                    "time,spatial_ref,x",
                    "time,y,ovr_2x",
                    "LAT,lat,lon",
                    ",lat,lon",
                    "time,x,y",
                    "time,lon,lat",
                    "latitude,y,x",
                    "LON,lat,x",
                    "TDims,y,x",
                    "spatial_ref,y,x",
                ])
        {
            let err = write("tdims", &[("DIMENSION_NAMES", wrong)]).unwrap_err().to_string();
            assert!(err.starts_with("DIMENSION_NAMES"), "{wrong}: {err}");
        }
        // The bands' name is no directory: one a directory could not take is kept.
        let p = write("band", &[("DIMENSION_NAMES", "a#b,lat,lon")]).unwrap();
        let attrs: Value = serde_json::from_slice(&std::fs::read(p.join("band").join(".zattrs")).unwrap()).unwrap();
        assert_eq!(attrs["_ARRAY_DIMENSIONS"], json!(["a#b", "lat", "lon"]));
    }

    /// A store named like one of GDAL's default coordinate arrays (`X`, `Y`, or `x`, `y` with the CF convention) is refused before anything is written, not left with the coordinate array over the raster.
    #[test]
    fn default_dimension_names_refuse_a_store_named_like_a_coordinate_array() {
        let gt = [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0];
        let make = |bands: usize| {
            let data = RasterData::U16((0..bands * 6 * 8).map(|i| i as u16).collect());
            common::make_raster(8, 6, bands, data, gt, CrsInfo::from_epsg(32632), None).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let write = |r: &Raster, name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(r, None, &p, None, &co, &[]).map(|()| p)
        };
        let cf = [("GEOREFERENCING_CONVENTION", "CF")];
        let (one, three) = (make(1), make(3));
        for (name, co) in [("X", &[][..]), ("x", &cf[..]), ("Y", &[][..]), ("y", &cf[..]), ("spatial_ref", &cf[..])] {
            let err = write(&one, name, co).unwrap_err().to_string();
            assert!(err.contains("rename the store"), "{name} {co:?}: {err}");
            assert!(!dir.path().join(format!("{name}.zarr")).exists(), "{name} {co:?}: left a store behind");
        }
        // `x` beside `X` is one directory where names ignore case (macOS and Windows volumes).
        let folds = cfg!(any(target_os = "macos", windows));
        for (r, name, co) in [(&three, "x", &[][..]), (&one, "X", &cf[..])] {
            assert_eq!(write(r, name, co).is_err(), folds, "{name} {co:?}");
        }
        // Names that do not collide are written as before: `Band` (xarray opens it).
        for (r, name, co) in [(&one, "dem", &[][..]), (&three, "Band", &[][..]), (&one, "spatial_ref", &[][..]), (&one, "ovr_2x", &[][..])]
        {
            let p = write(r, name, co).unwrap();
            assert_eq!(read(&p).unwrap().raster.data.as_u16_slice().unwrap().len(), r.data.as_u16_slice().unwrap().len(), "{name}");
        }
    }

    /// `MULTISCALES_LAYOUT=LEVEL_GROUPS` writes every level, the full resolution first, in a group
    /// of its own (`0`, `1`... or `MULTISCALES_LEVEL_NAMES`) under the multiscales group, each
    /// layout entry with its position, as the convention's examples lay them out: opened at the
    /// root, the store reads as the one GDAL's layout writes, its overviews included.
    #[test]
    fn level_groups_write_every_multiscales_level_in_a_group_of_its_own() {
        let (cols, rows) = (64usize, 48usize);
        let values: Vec<f32> = (0..rows * cols).map(|i| (i % 97) as f32).collect();
        let gt = [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0];
        let r = common::make_raster(cols, rows, 1, RasterData::F32(values.clone()), gt, CrsInfo::from_epsg(32632), None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, co: &[(&str, &str)]| {
            let p = dir.path().join(format!("{name}.zarr"));
            let co: Vec<(String, String)> = co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            write_with(&r, None, &p, None, &co, &[]).map(|()| p)
        };
        let geozarr = [("FORMAT", "ZARR_V3"), ("GEOREFERENCING_CONVENTION", "SPATIAL_PROJ"), ("OVERVIEW_LEVELS", "2,4")];
        let gdal = write("gdal", &geozarr).unwrap();
        let p = write("dem", &[geozarr[0], geozarr[1], geozarr[2], ("MULTISCALES_LAYOUT", "level_groups")]).unwrap();
        for level in ["0", "1", "2"] {
            for array in ["dem", "X", "Y"] {
                assert!(p.join(level).join(array).join("zarr.json").exists(), "{level}/{array}");
            }
        }
        assert!(!p.join("dem").exists(), "no array in the root group");
        let root: Value = serde_json::from_slice(&std::fs::read(p.join("zarr.json")).unwrap()).unwrap();
        let attrs = &root["attributes"];
        assert_eq!(attrs["spatial:dimensions"], json!(["Y", "X"]));
        assert_eq!(attrs["proj:code"], "EPSG:32632");
        let layout = attrs["multiscales"]["layout"].as_array().unwrap();
        assert_eq!(layout.iter().map(|l| l["asset"].as_str().unwrap()).collect::<Vec<_>>(), ["0", "1", "2"]);
        assert_eq!(layout[0]["transform"], json!({"scale": [1.0, 1.0], "translation": [0.0, 0.0]}));
        assert!(layout[0].get("derived_from").is_none());
        assert_eq!(layout[0]["spatial:shape"], json!([48, 64]));
        assert_eq!(layout[0]["spatial:transform"], json!([10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]));
        assert_eq!(layout[1]["derived_from"], "0");
        assert_eq!(layout[1]["transform"]["scale"], json!([2.0, 2.0]));
        assert_eq!(layout[1]["spatial:shape"], json!([24, 32]));
        assert_eq!(layout[1]["spatial:transform"], json!([20.0, 0.0, 500000.0, 0.0, -20.0, 5000000.0]));
        assert_eq!(layout[2]["derived_from"], "1");
        assert_eq!(layout[2]["transform"]["scale"], json!([2.0, 2.0]));
        assert_eq!(layout[2]["spatial:transform"], json!([40.0, 0.0, 500000.0, 0.0, -40.0, 5000000.0]));

        // Opened at the root as the store of GDAL's layout: size, georeferencing, values, overviews.
        let same = |p: &Path| {
            let (mut a, mut b) =
                (crate::LazyRaster::open(gdal.to_str().unwrap()).unwrap(), crate::LazyRaster::open(p.to_str().unwrap()).unwrap());
            assert_eq!((b.width(), b.height()), (cols, rows));
            assert_eq!(b.geo_transform(), a.geo_transform());
            assert_eq!(b.overviews(), a.overviews());
            assert_eq!(b.overviews(), [(32, 24), (16, 12)]);
            assert_eq!(read(p).unwrap().raster.crs.epsg, Some(32632));
            for overview in [None, Some(0), Some(1)] {
                let options = crate::WindowOptions { bands: vec![1], overview };
                let (w, h) = b.level_size(overview).unwrap();
                let window = crate::Window::new(0, 0, w, h);
                let (x, y) = (a.read_window(window, &options).unwrap(), b.read_window(window, &options).unwrap());
                assert_eq!(x.raster.data_f32().unwrap(), y.raster.data_f32().unwrap(), "{overview:?}");
                assert_eq!(
                    (x.raster.x_min, x.raster.y_min, x.raster.cell_size_x),
                    (y.raster.x_min, y.raster.y_min, y.raster.cell_size_x),
                    "{overview:?}"
                );
            }
        };
        same(&p);

        // Zarr v2 with names of its own, in the consolidated metadata.
        let named = write(
            "named",
            &[
                ("GEOREFERENCING_CONVENTION", "SPATIAL_PROJ"),
                ("OVERVIEW_LEVELS", "2,4"),
                ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"),
                ("MULTISCALES_LEVEL_NAMES", "r10m, r20m,r40m"),
            ],
        )
        .unwrap();
        let consolidated: Value = serde_json::from_slice(&std::fs::read(named.join(".zmetadata")).unwrap()).unwrap();
        for key in ["r10m/.zgroup", "r10m/named/.zarray", "r20m/named/.zarray", "r40m/Y/.zarray"] {
            assert!(consolidated["metadata"].get(key).is_some(), "{key}");
        }
        let root: Value = serde_json::from_slice(&std::fs::read(named.join(".zattrs")).unwrap()).unwrap();
        assert_eq!(root["multiscales"]["layout"][2]["derived_from"], "r20m");
        same(&named);

        // Without overviews: the full resolution alone in its group, under a layout of one level.
        let one = write("one", &[("FORMAT", "ZARR_V3"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS")]).unwrap();
        assert!(one.join("0/one/zarr.json").exists());
        assert_eq!(read(&one).unwrap().raster.data_f32().unwrap(), &values[..]);
        assert!(crate::LazyRaster::open(one.to_str().unwrap()).unwrap().overviews().is_empty());

        // Refused before anything is written.
        for (name, co, message) in [
            ("layout", vec![("MULTISCALES_LAYOUT", "PYRAMID")], "Zarr multiscales layout 'PYRAMID' is not supported (GDAL, LEVEL_GROUPS)"),
            ("gdal_names", vec![("MULTISCALES_LEVEL_NAMES", "a")], "MULTISCALES_LEVEL_NAMES needs MULTISCALES_LAYOUT=LEVEL_GROUPS"),
            (
                "count",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a")],
                "MULTISCALES_LEVEL_NAMES 'a' has 1 name, 2 expected (the full resolution and each of OVERVIEW_LEVELS)",
            ),
            (
                "repeated",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,a")],
                "MULTISCALES_LEVEL_NAMES 'a,a': 'a' repeats another name, its case aside",
            ),
            (
                "parent",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,../b")],
                "MULTISCALES_LEVEL_NAMES 'a,../b': '../b' has a path separator in it",
            ),
            (
                "case",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "R10m,r10m")],
                "MULTISCALES_LEVEL_NAMES 'R10m,r10m': 'r10m' repeats another name, its case aside",
            ),
            (
                "unicode",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "Ré,ré")],
                "MULTISCALES_LEVEL_NAMES 'Ré,ré': 'ré' repeats another name, its case aside",
            ),
            (
                "sigma",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "Σ,ς")],
                "MULTISCALES_LEVEL_NAMES 'Σ,ς': 'ς' repeats another name, its case aside",
            ),
            (
                "url",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,r#0")],
                "MULTISCALES_LEVEL_NAMES 'a,r#0': 'r#0' has '#' or '%' in it, which a URL of the store reads otherwise",
            ),
            (
                "escape",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,r%200")],
                "MULTISCALES_LEVEL_NAMES 'a,r%200': 'r%200' has '#' or '%' in it, which a URL of the store reads otherwise",
            ),
            (
                "windows",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,b:c")],
                "MULTISCALES_LEVEL_NAMES 'a,b:c': 'b:c' has a character Windows refuses in it",
            ),
            (
                "device",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,com1.x")],
                "MULTISCALES_LEVEL_NAMES 'a,com1.x': 'com1.x' is a Windows device name",
            ),
            (
                "superscript",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,LPT²")],
                "MULTISCALES_LEVEL_NAMES 'a,LPT²': 'LPT²' is a Windows device name",
            ),
            (
                "console",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,conin$")],
                "MULTISCALES_LEVEL_NAMES 'a,conin$': 'conin$' is a Windows device name",
            ),
            (
                "trailing",
                vec![("OVERVIEW_LEVELS", "2"), ("MULTISCALES_LAYOUT", "LEVEL_GROUPS"), ("MULTISCALES_LEVEL_NAMES", "a,b.")],
                "MULTISCALES_LEVEL_NAMES 'a,b.': 'b.' ends with '.', which Windows leaves out",
            ),
        ] {
            assert_eq!(write(name, &co).unwrap_err().to_string(), message);
            assert!(!dir.path().join(format!("{name}.zarr")).exists());
        }
    }

    #[test]
    fn custom_wkt2_geographic_crs_preserves_geozarr_projjson_and_cf_axes() {
        let dir = tempfile::tempdir().unwrap();
        let wkt2 = concat!(
            r#"GEOGCRS["Custom Sphere","#,
            r#"DATUM["Custom Sphere Datum",ELLIPSOID["Sphere",6371000,0,LENGTHUNIT["metre",1]]],"#,
            r#"PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],"#,
            r#"CS[ellipsoidal,2],"#,
            r#"AXIS["geodetic latitude (Lat)",north,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],"#,
            r#"AXIS["geodetic longitude (Lon)",east,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]]]"#,
        );
        let cfg = crate::raster::RasterConfig {
            cols: 4,
            rows: 4,
            bands: 1,
            data_type: DataType::F32,
            crs: crate::raster::CrsInfo { epsg: None, wkt: Some(wkt2.into()), proj4: None },
            ..Default::default()
        };
        let ds = RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::F32(vec![1.0; 16])).unwrap(), false);

        let sp_path = dir.path().join("sp.zarr");
        let mut sp_opts = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Zarr), ..Default::default() };
        sp_opts.creation_options.push(("FORMAT".into(), "ZARR_V3".into()));
        sp_opts.creation_options.push(("GEOREFERENCING_CONVENTION".into(), "SPATIAL_PROJ".into()));
        crate::write_raster_dataset(&ds, sp_path.to_str().unwrap(), &sp_opts).unwrap();
        let sp_meta: Value = serde_json::from_str(&std::fs::read_to_string(sp_path.join("sp/zarr.json")).unwrap()).unwrap();
        assert!(sp_meta["attributes"].get("proj:projjson").is_some(), "expected proj:projjson in {sp_meta}");

        let cf_path = dir.path().join("cf.zarr");
        let mut cf_opts = crate::RasterWriteOptions { driver: Some(crate::formats::RasterDriver::Zarr), ..Default::default() };
        cf_opts.creation_options.push(("FORMAT".into(), "ZARR_V3".into()));
        cf_opts.creation_options.push(("GEOREFERENCING_CONVENTION".into(), "CF".into()));
        crate::write_raster_dataset(&ds, cf_path.to_str().unwrap(), &cf_opts).unwrap();
        let x_meta: Value = serde_json::from_str(&std::fs::read_to_string(cf_path.join("x/zarr.json")).unwrap()).unwrap();
        assert_eq!(x_meta["attributes"]["standard_name"], "longitude", "{x_meta}");
        assert_eq!(x_meta["attributes"]["units"], "degrees_east", "{x_meta}");
    }

    #[test]
    fn zarr_parse_name_and_unquoted_array_selector_work() {
        assert_eq!(parse_name("ZARR:store.zarr:/temp"), Some(("store.zarr".into(), Some("/temp".into()))));
        assert_eq!(parse_name("ZARR:\"store.zarr\":/temp"), Some(("store.zarr".into(), Some("/temp".into()))));

        let dir = tempfile::tempdir().unwrap();
        let zpath = dir.path().join("cube.zarr");
        let cfg = crate::raster::RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::F32, ..Default::default() };
        let ds =
            RasterDataset::new(crate::raster::Raster::from_data_native(cfg, RasterData::F32(vec![1.0, 2.0, 3.0, 4.0])).unwrap(), false);
        crate::write_raster_dataset(&ds, zpath.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();

        let sel = format!("ZARR:{}:/cube", zpath.display());
        let md = crate::multidim::open(&sel).unwrap();
        assert!(md.array("array").is_ok());
        assert_eq!(crate::multidim::local_source_path(&sel), Some(zpath));
        let lazy = open_lazy(&sel).unwrap().unwrap();
        assert_eq!((lazy.width(), lazy.height()), (2, 2));

        #[cfg(unix)]
        {
            let colon_dir = dir.path().join("run:");
            std::fs::create_dir_all(&colon_dir).unwrap();
            let colon_zpath = colon_dir.join("cube.zarr");
            crate::write_raster_dataset(&ds, colon_zpath.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
            let whole_sel = format!("ZARR:{}", colon_zpath.display());
            assert_eq!(parse_name(&whole_sel), Some((colon_zpath.to_str().unwrap().into(), None)));
            assert_eq!(crate::multidim::local_source_path(&whole_sel), Some(colon_zpath));
            let colon_md = crate::multidim::open(&whole_sel).unwrap();
            assert!(colon_md.array("/cube").is_ok());
        }
    }

    #[test]
    fn exact_64bit_integer_fill_values_round_trip_v2_and_v3() {
        #[derive(Clone, Copy)]
        enum Case {
            Signed { nodata: i64, adjacent: i64 },
            Unsigned { nodata: u64, adjacent: u64 },
        }

        let cases = [
            Case::Signed { nodata: -9_223_372_036_854_775_806, adjacent: i64::MIN },
            Case::Signed { nodata: -((1i64 << 53) + 1), adjacent: -(1i64 << 53) },
            Case::Signed { nodata: (1i64 << 53) + 1, adjacent: 1i64 << 53 },
            Case::Unsigned { nodata: 18_446_744_073_709_551_614, adjacent: u64::MAX },
            Case::Unsigned { nodata: u64::MAX, adjacent: u64::MAX - 1 },
            Case::Unsigned { nodata: (1u64 << 53) + 1, adjacent: 1u64 << 53 },
        ];

        let dir = tempfile::tempdir().unwrap();
        for (idx, case) in cases.into_iter().enumerate() {
            let (dt, exact_i128, fill_json_expected, data, expected_miss) = match case {
                Case::Signed { nodata, adjacent } => {
                    assert_eq!(nodata as f64, adjacent as f64);
                    (
                        DataType::I64,
                        i128::from(nodata),
                        json!(nodata),
                        RasterData::I64(vec![nodata, adjacent, nodata, 10]),
                        RasterData::I64(vec![nodata, adjacent, nodata, nodata]),
                    )
                }
                Case::Unsigned { nodata, adjacent } => {
                    assert_eq!(nodata as f64, adjacent as f64);
                    (
                        DataType::U64,
                        i128::from(nodata),
                        json!(nodata),
                        RasterData::U64(vec![nodata, adjacent, nodata, 10]),
                        RasterData::U64(vec![nodata, adjacent, nodata, nodata]),
                    )
                }
            };
            let cfg = crate::raster::RasterConfig { cols: 4, rows: 1, bands: 1, data_type: dt, ..Default::default() };
            let mut ds = RasterDataset::with_driver(
                crate::raster::Raster::from_data_native(cfg.clone(), data.clone()).unwrap(),
                crate::formats::RasterDriver::Zarr,
                true,
            );
            ds.set_integer_nodata(Some(exact_i128));

            for (ver, fmt) in [("v2", "ZARR_V2"), ("v3", "ZARR_V3")] {
                let v3 = ver == "v3";
                let opts = crate::RasterWriteOptions {
                    driver: Some(crate::formats::RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), fmt.into()), ("BLOCKSIZE".into(), "1,2".into())],
                    ..Default::default()
                };

                // 1. write_raster_dataset + skips_fill chunk omission + reopen checks.
                let ds_path = dir.path().join(format!("ds_{idx}_{ver}.zarr"));
                crate::write_raster_dataset(&ds, ds_path.to_str().unwrap(), &opts).unwrap();
                let name = format!("ds_{idx}_{ver}");
                let meta: Value = serde_json::from_slice(
                    &std::fs::read(if v3 { ds_path.join(&name).join("zarr.json") } else { ds_path.join(&name).join(".zarray") }).unwrap(),
                )
                .unwrap();
                assert_eq!(meta["fill_value"], fill_json_expected, "{ver} case {idx} fill_value");

                let reopened_ds = crate::open_raster(ds_path.to_str().unwrap()).unwrap();
                assert_eq!(reopened_ds.integer_nodata(), Some(exact_i128));
                assert_eq!(reopened_ds.band_integer_nodata(1), Some(exact_i128));

                let mut lazy = crate::open_raster_lazy(ds_path.to_str().unwrap()).unwrap();
                assert_eq!(lazy.band_integer_nodata(1, None), Some(exact_i128));
                assert_eq!(lazy.read_band_mask(1, crate::Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
                let ropts = crate::ResampledReadOptions { size: (4, 1), ..Default::default() };
                assert_eq!(lazy.read_resampled_masks(&ropts).unwrap(), [0, 255, 0, 255]);
                let fvals = lazy.read_window_f64(crate::Window::full(4, 1), &crate::FloatReadOptions::default()).unwrap();
                assert!(fvals[0].is_nan() && !fvals[1].is_nan() && fvals[2].is_nan() && fvals[3] == 10.0);

                // 2. LazyRaster::write round trip.
                let lazy_path = dir.path().join(format!("lazy_{idx}_{ver}.zarr"));
                lazy.write(lazy_path.to_str().unwrap(), &opts).unwrap();
                let mut reopened_lazy = crate::open_raster_lazy(lazy_path.to_str().unwrap()).unwrap();
                assert_eq!(reopened_lazy.band_integer_nodata(1, None), Some(exact_i128));
                assert_eq!(reopened_lazy.read_band_mask(1, crate::Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);

                // 3. ZarrWriter::create + write_block (first chunk present, second chunk all-nodata omitted) + missing chunk synthesis.
                let zw_path = dir.path().join(format!("zw_{idx}_{ver}.zarr"));
                let zw = ZarrWriter::create(zw_path.to_str().unwrap(), &ds, &opts).unwrap();
                let block0 = match &data {
                    RasterData::I64(v) => RasterData::I64(v[..2].to_vec()),
                    RasterData::U64(v) => RasterData::U64(v[..2].to_vec()),
                    _ => unreachable!(),
                };
                let block1 = match &expected_miss {
                    RasterData::I64(v) => RasterData::I64(v[2..].to_vec()),
                    RasterData::U64(v) => RasterData::U64(v[2..].to_vec()),
                    _ => unreachable!(),
                };
                zw.write_block([0, 0, 0], [1, 1, 2], &block0).unwrap();
                zw.write_block([0, 0, 2], [1, 1, 2], &block1).unwrap();
                zw.finish().unwrap();
                let omitted_chunk =
                    if v3 { zw_path.join(format!("zw_{idx}_{ver}/c/0/1")) } else { zw_path.join(format!("zw_{idx}_{ver}/0.1")) };
                assert!(!omitted_chunk.exists(), "{ver} case {idx}: all-nodata chunk should be omitted");
                let miss_ds = crate::open_raster(zw_path.to_str().unwrap()).unwrap();
                match (&miss_ds.raster.data, &expected_miss) {
                    (RasterData::I64(a), RasterData::I64(b)) => assert_eq!(a, b),
                    (RasterData::U64(a), RasterData::U64(b)) => assert_eq!(a, b),
                    _ => panic!("unexpected data type"),
                }

                // Adjacent-valid chunk must NOT be omitted by skips_fill!
                let adj_path = dir.path().join(format!("adj_{idx}_{ver}.zarr"));
                let adj_data = match case {
                    Case::Signed { adjacent, .. } => RasterData::I64(vec![adjacent, adjacent, adjacent, adjacent]),
                    Case::Unsigned { adjacent, .. } => RasterData::U64(vec![adjacent, adjacent, adjacent, adjacent]),
                };
                let mut adj_ds = RasterDataset::with_driver(
                    crate::raster::Raster::from_data_native(cfg.clone(), adj_data).unwrap(),
                    crate::formats::RasterDriver::Zarr,
                    true,
                );
                adj_ds.set_integer_nodata(Some(exact_i128));
                crate::write_raster_dataset(&adj_ds, adj_path.to_str().unwrap(), &opts).unwrap();
                let adj_chunk =
                    if v3 { adj_path.join(format!("adj_{idx}_{ver}/c/0/0")) } else { adj_path.join(format!("adj_{idx}_{ver}/0.0")) };
                assert!(adj_chunk.exists(), "{ver} case {idx}: adjacent-valid chunk must be written");
                let mut adj_lazy = crate::open_raster_lazy(adj_path.to_str().unwrap()).unwrap();
                assert_eq!(adj_lazy.read_band_mask(1, crate::Window::full(4, 1), None).unwrap(), [255, 255, 255, 255]);

                // 4. ZarrWriter::open & ZarrWriter::append on 2-band store with exact 64-bit integer fill.
                let cfg_2b = crate::raster::RasterConfig { cols: 2, rows: 1, bands: 2, data_type: dt, ..Default::default() };
                let data_2b = match case {
                    Case::Signed { nodata, adjacent } => RasterData::I64(vec![nodata, adjacent, adjacent, nodata]),
                    Case::Unsigned { nodata, adjacent } => RasterData::U64(vec![nodata, adjacent, adjacent, nodata]),
                };
                let mut ds_2b = RasterDataset::with_driver(
                    crate::raster::Raster::from_data_native(cfg_2b, data_2b).unwrap(),
                    crate::formats::RasterDriver::Zarr,
                    true,
                );
                ds_2b.set_integer_nodata(Some(exact_i128));
                let append_path = dir.path().join(format!("append_{idx}_{ver}.zarr"));
                let opts_2b = crate::RasterWriteOptions {
                    driver: Some(crate::formats::RasterDriver::Zarr),
                    creation_options: vec![("FORMAT".into(), fmt.into()), ("BLOCKSIZE".into(), "1,1,2".into())],
                    ..Default::default()
                };
                crate::write_raster_dataset(&ds_2b, append_path.to_str().unwrap(), &opts_2b).unwrap();
                let zw_open = ZarrWriter::open(append_path.to_str().unwrap()).unwrap();
                assert_eq!(zw_open.integer_fill, Some(exact_i128));
                drop(zw_open);
                let zw_app = ZarrWriter::append(append_path.to_str().unwrap(), 1).unwrap();
                let b3_data = match case {
                    Case::Signed { nodata, adjacent } => RasterData::I64(vec![nodata, adjacent]),
                    Case::Unsigned { nodata, adjacent } => RasterData::U64(vec![nodata, adjacent]),
                };
                zw_app.write_block([2, 0, 0], [1, 1, 2], &b3_data).unwrap();
                zw_app.finish().unwrap();
                let mut reopened_3b = crate::open_raster_lazy(append_path.to_str().unwrap()).unwrap();
                assert_eq!(reopened_3b.read_band_mask(3, crate::Window::full(2, 1), None).unwrap(), [0, 255]);

                // 5. memory::write_raster_bytes round trip.
                let zipped = crate::memory::write_raster_bytes(&ds, "mem.zarr", &opts).unwrap();
                let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zipped)).unwrap();
                let mut files = Vec::with_capacity(zip.len());
                for i in 0..zip.len() {
                    let mut entry = zip.by_index(i).unwrap();
                    let name = entry.name().unwrap().to_string();
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
                    files.push((name, bytes));
                }
                let mem_meta_key = if v3 { "mem.zarr/mem/zarr.json" } else { "mem.zarr/mem/.zarray" };
                let (_, mem_meta_bytes) = files.iter().find(|(n, _)| n == mem_meta_key).unwrap();
                let mem_meta: Value = serde_json::from_slice(mem_meta_bytes).unwrap();
                assert_eq!(mem_meta["fill_value"], fill_json_expected, "{ver} case {idx} memory fill_value");
                let mem_ds = crate::memory::open_zarr_store(files).unwrap();
                assert_eq!(mem_ds.integer_nodata(), Some(exact_i128));
                let mut mem_lazy = crate::LazyRaster::from(mem_ds);
                assert_eq!(mem_lazy.read_band_mask(1, crate::Window::full(4, 1), None).unwrap(), [0, 255, 0, 255]);
            }

            // 6. Zarr v3 sharded missing inner chunk & adjacent inner chunk preservation.
            let shard_opts = crate::RasterWriteOptions {
                driver: Some(crate::formats::RasterDriver::Zarr),
                creation_options: vec![
                    ("FORMAT".into(), "ZARR_V3".into()),
                    ("BLOCKSIZE".into(), "1,2".into()),
                    ("SHARD_SIZE".into(), "1,4".into()),
                ],
                ..Default::default()
            };
            let shard_path = dir.path().join(format!("shard_{idx}.zarr"));
            let mut ds_miss = ds.clone();
            ds_miss.raster.data = expected_miss.clone();
            crate::write_raster_dataset(&ds_miss, shard_path.to_str().unwrap(), &shard_opts).unwrap();
            let shard_reopen = crate::open_raster(shard_path.to_str().unwrap()).unwrap();
            match (&shard_reopen.raster.data, &expected_miss) {
                (RasterData::I64(a), RasterData::I64(b)) => assert_eq!(a, b),
                (RasterData::U64(a), RasterData::U64(b)) => assert_eq!(a, b),
                _ => panic!("unexpected shard data type"),
            }
        }

        // 7. String-encoded integer fill_value & out-of-range fallback in parse_fill_for.
        assert_eq!(parse_fill_for(&json!("-9223372036854775806"), DataType::I64).1, Some(-9_223_372_036_854_775_806));
        assert_eq!(parse_fill_for(&json!("18446744073709551614"), DataType::U64).1, Some(18_446_744_073_709_551_614));
        assert_eq!(parse_fill_for(&json!(18_446_744_073_709_551_614_u64), DataType::I64).1, None);
        assert_eq!(parse_fill_for(&json!(-1_i64), DataType::U64).1, None);
    }
}
