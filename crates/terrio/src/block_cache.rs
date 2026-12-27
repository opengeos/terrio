// Written to match the behavior of:
//   GDAL v3.13.3:
//     gcore/gdalrasterblock.cpp (GDAL_CACHEMAX, GDALSetCacheMax64, GDALGetCacheMax64)
//     frmts/gtiff/gtiffdataset_read.cpp (MultiThreadedRead's bSkipBlockCache)
// No code is translated from these sources.

//! A process-wide cache of the decoded chunks (tiles or strips) of GeoTIFFs and COGs read lazily
//! (and of GRIB bands and Zarr chunks, below), as GDAL's raster block cache (`GDAL_CACHEMAX`) keeps
//! the blocks it decodes.
//!
//! Without it, every [`crate::LazyRaster::read_window`] decodes its chunks again, whatever
//! was read before: reading one pixel of a file with one-row LZW strips costs a strip's
//! decompression on each read. With it, a chunk decoded by one window read is placed from memory by
//! the next one that needs it. What is cached is the decoded samples of the chunks of lazy
//! GeoTIFF reads, whether the TIFF is a local file, bytes in memory, a member of a zip archive or a
//! remote object (HTTP, S3), including external `.ovr` overviews and packed validity chunks from
//! internal mask images. It also holds the bands of lazy GRIB reads, whole or, larger than a
//! read's share of the cache, the rows the read needed and
//! those nearest them; a read that needed no row of a band keeps none. Rasters read whole (other
//! formats, [`crate::open_raster`]) and the other lazy drivers are not cached. Nor are the chunks
//! of a GeoTIFF read of more than one chunk of a whole image (the full resolution or an overview)
//! in all its samples in order, or in any of them when each is stored in its own plane, as GDAL
//! 3.13.3's multi-threaded read of a whole image skips its block cache (`GDAL_NUM_THREADS` above 1,
//! for the codecs it decodes in threads; a single-threaded GDAL read keeps them, terrio keeps none
//! whatever its thread count and codec): its output holds every chunk, and keeping them too would
//! double the read's memory. A multi-chunk whole-mask read likewise keeps no newly decoded chunks,
//! and nor does a GeoTIFF or COG written from a GeoTIFF read in place ([`crate::LazyRaster::write`],
//! `convert`) when it reads its strips as whole rows of the source's blocks, which reads each chunk
//! once. A copy whose row of blocks is too large to bound a strip (a very wide image), or of a
//! source read through another driver (a VRT), keeps its chunks, as does a copied mask, whose
//! blocks need not line up with the strips.
//! An 8-bit CMYK image, which GDAL reads through its RGBA bands, keeps its chunks.
//!
//! An open Zarr array (each
//! level of a multiscale store is one) keeps at most 16 MiB of decoded chunks, or a quarter of the
//! cache when that is more (above 64 MiB), its least recently used dropped first: the chunks (or
//! inner chunks of a shard) a window read covers only in part (along its edges, which an adjacent
//! tile of a grid shares, or along a band dimension), and none of those it covers whole, even when a
//! later window overlapping it reads them again. Of an uncompressed chunk of 1 MiB or more on the
//! disk, a window reads only the rows it needs, and the chunk is kept once reads that come back to it
//! in a row have read as much as it holds. A read whose decoded values take more than a
//! quarter of that share (or of the cache, when smaller) keeps none (a decimated read: the values of
//! the window it samples). The arrays open at once on one local array share that budget and
//! the chunks kept in it (a dataset per thread decodes each chunk once between them): a
//! chunk another array kept is placed only while its file is as it was and was settled (changed at
//! least 2 seconds before it was read), and an array always places the chunks it kept itself. Arrays
//! of other stores keep their own.
//!
//! The cache holds at most [`max_bytes`] bytes of decoded samples (and a small fixed overhead per
//! chunk), dropping the least recently used chunks first. A chunk larger than the cache is not
//! kept. The size is read once, at first use, from the process environment (the GDAL equivalent is
//! read when the terrio variable is not set, or cannot be read). Options set for a thread
//! ([`crate::config::push_scope`], Python's `terrio.Env`) do not change it; use [`set_max_bytes`]:
//!
//! | Variable | GDAL equivalent | Default |
//! |---|---|---|
//! | `TERRIO_CACHEMAX` (bytes, with optional `K`, `M` or `G` suffixes; 0 turns the cache off) | `GDAL_CACHEMAX` | 64 MiB |
//!
//! `GDAL_CACHEMAX` is read as GDAL reads it: a plain integer below 100,000 is a number of
//! megabytes, any other plain integer a number of bytes, and a suffixed value (`512MB`) has its unit.
//! A percentage of the memory (`5%`) is not supported: it is ignored, as is any value that cannot be
//! read, and the default is used. [`set_max_bytes`] (GDAL's `GDALSetCacheMax64`) changes the size
//! at run time, and [`clear`] empties the cache.
//!
//! The chunks are keyed by the open reader that decoded them, not by the file's path: a reader
//! drops its chunks when it is closed, and a file that is replaced (written anew and renamed over
//! the original) while a reader holds it keeps being read as it was, as GDAL does, while a reader
//! opened after the replacement never sees a chunk of the old file.
//!
//! The bands of a local GRIB file are keyed by the version of the file their readers read, so that
//! the readers open at once of one version (a dataset and the readers Python opens to read it from
//! several threads, or the same file opened twice) read the rows of a band that one of them decoded
//! from the cache, rather than decode the band again: on Unix, the version is the file's device,
//! inode, size and modification and change times, and how its values are decoded
//! (`GRIB_NORMALIZE_UNITS`); elsewhere each reader keeps its own. A reader opened less than 2
//! seconds after the file's last change keeps its own too: a second change within the same tick of
//! the file's timestamps would leave its version as it was. A version's bands are dropped when its
//! last reader is closed. A file replaced since is another version, whose readers never see them,
//! and so is a file changed in place after its readers were opened, whose times then show the
//! change (unless they come from a network file system's server whose clock is more than those 2
//! seconds behind the reader's): close the readers of a file before changing it in place, as they
//! read it as it is when they read. The bands of a remote GRIB file are shared likewise by its open
//! readers whose requests carry the same credentials, headers and TLS settings (as the process-wide
//! cache of remote files keys a file, [`crate::http`]), of the same length and validator (the
//! `ETag`, else the `Last-Modified` date, its open saw), opened since the same
//! [`crate::http::clear_cache`] (a reader whose open overlapped one keeps its own bands). A reader
//! keeps its own bands from then on if, at open or later, a response it fetched came from another
//! origin than the file's, or a request it made carried other credentials, headers or TLS settings
//! than its open's (path-specific options are read anew for each band fetched), or if it reads
//! under a STAC asset read policy. It shares none of the bands it fetched in that state. A band
//! read once the file's validator changed on its server fails with an error saying so. A
//! read of shared bands runs the consent check that a read of the file's cached bytes runs. A
//! reader that misses a band another reader sharing it is decoding to keep whole waits for it (30
//! seconds at most in all for one read), then reads it from the cache, rather than decode it too;
//! one on a thread of a rayon pool (which could hold, further up its stack, the very decode it
//! would wait for) decodes it itself, as does a reader that finds it evicted. A band that a read
//! keeps only in part (larger than its share of the cache) is neither claimed nor waited for: each
//! reader that needs rows the cache does not hold decodes it.
//!
//! ```no_run
//! use terrio::{Window, WindowOptions};
//!
//! // Keep up to 256 MiB of decoded chunks.
//! terrio::block_cache::set_max_bytes(256 << 20);
//! let mut r = terrio::open_raster_lazy("big.tif")?;
//! let opts = WindowOptions { bands: vec![1], overview: None };
//! // The second read of the same pixels decodes no chunk.
//! let first = r.read_window(Window::new(0, 0, 64, 64), &opts)?;
//! let again = r.read_window(Window::new(0, 0, 64, 64), &opts)?;
//! assert_eq!(first.raster.data.to_f64_vec(), again.raster.data.to_f64_vec());
//! // Memory can be given back at any time.
//! terrio::block_cache::clear();
//! # Ok::<(), terrio::Error>(())
//! ```

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tiff::decoder::DecodingResult;

/// Sentinel for [`MAX_BYTES`] before the cache size has been initialized from the environment or
/// [`set_max_bytes`]. A caller that explicitly configures `u64::MAX` falls back to reading under
/// the lock.
const MAX_UNSET: u64 = u64::MAX;

/// Lock-free mirror of [`Cache::max`], updated under [`CACHE`] whenever `max` is initialized or
/// changed. Avoids taking the global cache mutex on every `max_bytes()` check.
static MAX_BYTES: AtomicU64 = AtomicU64::new(MAX_UNSET);

/// Monotonic generation incremented by [`clear`] so per-reader caches can drop entries without
/// acquiring the global cache lock.
static CLEAR_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Returns the current [`clear`] generation.
pub(crate) fn clear_epoch() -> u64 {
    CLEAR_EPOCH.load(Ordering::Acquire)
}

/// The default size of the cache: 64 MiB.
const DEFAULT_MAX_BYTES: u64 = 64 << 20;

/// The bytes counted for each chunk besides its samples: its entry's own memory, so that a file of
/// tiny chunks cannot make the cache take far more than its size.
const ENTRY_OVERHEAD: u64 = 64;

/// GDAL's `CPLParseMemorySize` threshold: a plain number below it is megabytes, else bytes.
const GDAL_MEGABYTES_BELOW: f64 = 100_000.0;

/// A number with an optional `K`, `M` or `G` (and an optional `B`) unit: its value and the bytes of
/// its unit, 1 when there is none.
fn parse_number_and_unit(v: &str) -> Option<(f64, u64)> {
    let v = v.trim();
    let digits = v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len());
    let value: f64 = v[..digits].parse().ok()?;
    let unit = v[digits..].trim().to_ascii_uppercase();
    let factor = match unit.trim_end_matches('B') {
        "" => 1u64,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        _ => return None,
    };
    Some((value, factor))
}

/// `bytes` as a size, when it is a finite number that fits.
fn to_size(bytes: f64) -> Option<u64> {
    (bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64).then_some(bytes as u64)
}

/// A `TERRIO_CACHEMAX` value: bytes, with optional `K`, `M` or `G` suffixes.
pub(crate) fn parse_byte_size(v: &str) -> Option<u64> {
    let (value, factor) = parse_number_and_unit(v)?;
    to_size(value * factor as f64)
}

/// A `GDAL_CACHEMAX` value as GDAL reads it: a plain number below 100,000 is megabytes, another
/// plain number is bytes, a number with a unit has it. A percentage is not supported (`None`).
fn parse_gdal_cachemax(v: &str) -> Option<u64> {
    let (value, factor) = parse_number_and_unit(v)?;
    if factor == 1 && !v.trim().to_ascii_uppercase().ends_with('B') && value < GDAL_MEGABYTES_BELOW {
        return to_size(value * (1u64 << 20) as f64);
    }
    to_size(value * factor as f64)
}

/// A variable of the process environment, unset when empty. The thread scopes of
/// [`crate::config`] are not consulted: the size is process-wide.
fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// The size from the process environment, else the default.
fn default_max_bytes() -> u64 {
    process_env("TERRIO_CACHEMAX")
        .and_then(|v| parse_byte_size(&v))
        .or_else(|| process_env("GDAL_CACHEMAX").and_then(|v| parse_gdal_cachemax(&v)))
        .unwrap_or(DEFAULT_MAX_BYTES)
}

/// The most bytes of decoded samples the cache holds (GDAL's `GDALGetCacheMax64`): from
/// `TERRIO_CACHEMAX`, else `GDAL_CACHEMAX`, else 64 MiB, unless [`set_max_bytes`] changed it. 0
/// means that nothing is cached. The size is read from the process environment at first use;
/// options set for a thread (`config::push_scope`, Python's `terrio.Env`) do not change it, use
/// [`set_max_bytes`]. The size lives in the cache, under its lock, which a fork holds; the
/// environment is read outside the lock, and a size set meanwhile by [`set_max_bytes`] wins.
pub fn max_bytes() -> u64 {
    let cached = MAX_BYTES.load(Ordering::Acquire);
    if cached != MAX_UNSET {
        return cached;
    }
    {
        let guard = cache();
        if let Some(max) = guard.max {
            MAX_BYTES.store(max, Ordering::Release);
            return max;
        }
    }
    let value = default_max_bytes();
    let mut guard = cache();
    let max = *guard.max.get_or_insert(value);
    MAX_BYTES.store(max, Ordering::Release);
    max
}

/// Sets the most bytes of decoded samples the cache holds (GDAL's `GDALSetCacheMax64`). A smaller
/// size evicts the least recently used chunks down to it and gives back the memory of the readers'
/// emptied tables; 0 drops them all and turns the cache off.
pub fn set_max_bytes(bytes: u64) {
    let mut evicted = Vec::new();
    let released = {
        let mut guard = cache();
        let released = guard.set_max_evicting(bytes, &mut evicted);
        MAX_BYTES.store(bytes, Ordering::Release);
        released
    };
    drop(released);
    drop(evicted);
}

thread_local! {
    /// Whether the GeoTIFF reads of this thread keep the chunks they decode out of the cache
    /// ([`read_once`]).
    static READ_ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, the GeoTIFF reads it makes on this thread keeping the chunks they decode out of the
/// cache (they still take the chunks it holds): for a copy that reads each chunk of a file once
/// (strips of whole rows of blocks), whose chunks the cache would hold for no later read, in
/// memory the copy needs.
pub(crate) fn read_once<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            READ_ONCE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(READ_ONCE.with(|c| c.replace(true)));
    f()
}

/// Whether this thread's reads keep their chunks out of the cache ([`read_once`]).
pub(crate) fn reading_once() -> bool {
    READ_ONCE.with(std::cell::Cell::get)
}

/// Drops every cached chunk, giving their memory back. Readers decode the chunks they need again.
pub fn clear() {
    CLEAR_EPOCH.fetch_add(1, Ordering::AcqRel);
    let mut evicted = Vec::new();
    let released = { cache().clear_evicting(&mut evicted) };
    drop(released);
    drop(evicted);
}

/// A decoded chunk: its samples as decoded (a half-float chunk is converted when it is placed)
/// and the size `(width, height)` of the image data it holds. The part of a GRIB band a read
/// keeps is a chunk of the band's rows from `first_row` on, with the whole band's size.
pub(crate) struct CachedChunk {
    pub samples: DecodingResult,
    pub dims: (usize, usize),
    /// What identifies the file a Zarr chunk was decoded from as it was then (0: nothing does),
    /// and the open array that kept it.
    pub stamp: u64,
    pub owner: u64,
    /// The first of a GRIB band's rows the chunk holds: 0 for a band kept whole.
    #[cfg(feature = "grib")]
    pub first_row: usize,
}

impl CachedChunk {
    /// A chunk of image data of size `dims`.
    fn new(samples: DecodingResult, dims: (usize, usize)) -> Self {
        Self {
            samples,
            dims,
            stamp: 0,
            owner: 0,
            #[cfg(feature = "grib")]
            first_row: 0,
        }
    }

    /// The bytes the chunk takes in the cache.
    fn cost(&self) -> u64 {
        samples_bytes(&self.samples) as u64 + ENTRY_OVERHEAD
    }
}

/// Allocated byte size of a [`DecodingResult`] buffer.
pub(crate) fn samples_bytes(samples: &DecodingResult) -> usize {
    use std::mem::size_of;
    match samples {
        DecodingResult::U8(v) => v.capacity() * size_of::<u8>(),
        DecodingResult::I8(v) => v.capacity() * size_of::<i8>(),
        DecodingResult::U16(v) => v.capacity() * size_of::<u16>(),
        DecodingResult::I16(v) => v.capacity() * size_of::<i16>(),
        DecodingResult::F16(v) => v.capacity() * size_of::<half::f16>(),
        DecodingResult::U32(v) => v.capacity() * size_of::<u32>(),
        DecodingResult::I32(v) => v.capacity() * size_of::<i32>(),
        DecodingResult::F32(v) => v.capacity() * size_of::<f32>(),
        DecodingResult::U64(v) => v.capacity() * size_of::<u64>(),
        DecodingResult::I64(v) => v.capacity() * size_of::<i64>(),
        DecodingResult::F64(v) => v.capacity() * size_of::<f64>(),
    }
}

/// Sentinel index in the cache's intrusive doubly-linked LRU lists.
const NONE: u32 = u32::MAX;

/// One cached chunk node in [`Cache::nodes`], linked into both the global LRU list and its
/// reader's per-handle LRU list so lookups, inserts, and evictions are all O(1) without heap
/// allocations under the global lock.
struct Node {
    handle: u64,
    ifd: usize,
    chunk: u32,
    entry: Arc<CachedChunk>,
    cost: u64,
    /// Global LRU links (`head` = MRU, `tail` = LRU).
    prev: u32,
    next: u32,
    /// Per-handle LRU links (`head` = MRU, `tail` = LRU).
    h_prev: u32,
    h_next: u32,
}

/// The chunks of an open reader, by `(ifd, chunk)`, the bytes they count for and their intrusive
/// LRU list (`head` = MRU, `tail` = LRU).
struct HandleChunks {
    chunks: HashMap<(usize, u32), u32>,
    bytes: u64,
    head: u32,
    tail: u32,
}

impl Default for HandleChunks {
    fn default() -> Self {
        Self { chunks: HashMap::new(), bytes: 0, head: NONE, tail: NONE }
    }
}

/// The least recently used chunks, by `(handle, ifd, chunk)`.
struct Cache {
    handles: BTreeMap<u64, HandleChunks>,
    /// Slab of active LRU nodes, indexed by `u32`.
    nodes: Vec<Option<Node>>,
    /// Free node indices in [`Self::nodes`].
    free: Vec<u32>,
    /// Most recently used node in the global LRU list, or [`NONE`].
    head: u32,
    /// Least recently used node in the global LRU list, or [`NONE`].
    tail: u32,
    bytes: u64,
    /// The most bytes held; `None` until it is read from the environment.
    max: Option<u64>,
    /// The handles the open readers of a file version share (see [`Handle::of_file`] and
    /// [`Handle::of_remote`]), and how many readers hold each.
    #[cfg(feature = "grib")]
    shared: BTreeMap<SharedFile, (u64, usize)>,
    /// The chunks that readers are decoding now, by `(handle, ifd, chunk)`, and the thread
    /// decoding each (see [`claim`]), in the process `decoding_pid` (on Unix, where a process
    /// can fork).
    #[cfg(feature = "grib")]
    decoding: BTreeMap<(u64, usize, u32), std::thread::ThreadId>,
    #[cfg(all(feature = "grib", unix))]
    decoding_pid: u32,
}

impl Cache {
    /// An empty cache whose size is not read yet.
    const fn new() -> Self {
        Self {
            handles: BTreeMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NONE,
            tail: NONE,
            bytes: 0,
            max: None,
            #[cfg(feature = "grib")]
            shared: BTreeMap::new(),
            #[cfg(feature = "grib")]
            decoding: BTreeMap::new(),
            #[cfg(all(feature = "grib", unix))]
            decoding_pid: 0,
        }
    }

    #[inline]
    fn node(&self, id: u32) -> &Node {
        self.nodes[id as usize].as_ref().expect("live cache node")
    }

    fn alloc_node(&mut self, node: Node) -> u32 {
        if let Some(id) = self.free.pop() {
            self.nodes[id as usize] = Some(node);
            id
        } else {
            let id = u32::try_from(self.nodes.len()).expect("block cache node count exceeds u32::MAX");
            self.nodes.push(Some(node));
            id
        }
    }

    fn unlink_global(nodes: &mut [Option<Node>], head: &mut u32, tail: &mut u32, id: u32) {
        let (prev, next) = {
            let n = nodes[id as usize].as_mut().expect("live cache node");
            let p = n.prev;
            let nx = n.next;
            n.prev = NONE;
            n.next = NONE;
            (p, nx)
        };
        if prev != NONE {
            nodes[prev as usize].as_mut().expect("live cache node").next = next;
        } else {
            *head = next;
        }
        if next != NONE {
            nodes[next as usize].as_mut().expect("live cache node").prev = prev;
        } else {
            *tail = prev;
        }
    }

    fn push_front_global(nodes: &mut [Option<Node>], head: &mut u32, tail: &mut u32, id: u32) {
        let old_head = *head;
        {
            let n = nodes[id as usize].as_mut().expect("live cache node");
            n.prev = NONE;
            n.next = old_head;
        }
        if old_head != NONE {
            nodes[old_head as usize].as_mut().expect("live cache node").prev = id;
        } else {
            *tail = id;
        }
        *head = id;
    }

    fn unlink_handle(nodes: &mut [Option<Node>], held: &mut HandleChunks, id: u32) {
        let (prev, next) = {
            let n = nodes[id as usize].as_mut().expect("live cache node");
            let p = n.h_prev;
            let nx = n.h_next;
            n.h_prev = NONE;
            n.h_next = NONE;
            (p, nx)
        };
        if prev != NONE {
            nodes[prev as usize].as_mut().expect("live cache node").h_next = next;
        } else {
            held.head = next;
        }
        if next != NONE {
            nodes[next as usize].as_mut().expect("live cache node").h_prev = prev;
        } else {
            held.tail = prev;
        }
    }

    fn push_front_handle(nodes: &mut [Option<Node>], held: &mut HandleChunks, id: u32) {
        let old_head = held.head;
        {
            let n = nodes[id as usize].as_mut().expect("live cache node");
            n.h_prev = NONE;
            n.h_next = old_head;
        }
        if old_head != NONE {
            nodes[old_head as usize].as_mut().expect("live cache node").h_prev = id;
        } else {
            held.tail = id;
        }
        held.head = id;
    }

    fn touch_node(&mut self, held_handle: u64, id: u32) {
        if self.head != id {
            Self::unlink_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
            Self::push_front_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
        }
        if let Some(held) = self.handles.get_mut(&held_handle)
            && held.head != id
        {
            Self::unlink_handle(&mut self.nodes, held, id);
            Self::push_front_handle(&mut self.nodes, held, id);
        }
    }

    /// Sets the size, evicts down to it and gives back the spare memory of the tables that survive.
    #[cfg(test)]
    fn set_max(&mut self, bytes: u64) {
        let mut evicted = Vec::new();
        let _ = self.set_max_evicting(bytes, &mut evicted);
    }

    fn set_max_evicting(&mut self, bytes: u64, evicted: &mut Vec<Arc<CachedChunk>>) -> (Vec<Option<Node>>, Vec<u32>) {
        self.max = Some(bytes);
        self.shrink(bytes, evicted);
        for held in self.handles.values_mut() {
            held.chunks.shrink_to_fit();
        }
        if self.handles.is_empty() {
            self.head = NONE;
            self.tail = NONE;
            return (std::mem::take(&mut self.nodes), std::mem::take(&mut self.free));
        }
        // Compact the node slab when eviction leaves it mostly empty so lowering the limit
        // releases unused LRU metadata while preserving exact global and per-handle order.
        let live = self.nodes.len().saturating_sub(self.free.len());
        if self.nodes.capacity() > 64 && live.saturating_mul(4) <= self.nodes.capacity() {
            return self.compact_slab(live);
        }
        (Vec::new(), Vec::new())
    }

    fn compact_slab(&mut self, live: usize) -> (Vec<Option<Node>>, Vec<u32>) {
        let mut old_nodes = std::mem::take(&mut self.nodes);
        let old_free = std::mem::take(&mut self.free);
        let old_tail = self.tail;
        self.head = NONE;
        self.tail = NONE;
        self.nodes = Vec::with_capacity(live);
        for held in self.handles.values_mut() {
            held.head = NONE;
            held.tail = NONE;
            held.chunks.clear();
        }
        // Walk from tail (LRU) to head (MRU) and push each node to the front of both lists so
        // the relative global and per-handle eviction orders are preserved identically.
        let mut cur = old_tail;
        while cur != NONE {
            let mut node = old_nodes[cur as usize].take().expect("live cache node");
            cur = node.prev;
            node.prev = NONE;
            node.next = NONE;
            node.h_prev = NONE;
            node.h_next = NONE;
            let (handle, ifd, chunk) = (node.handle, node.ifd, node.chunk);
            let new_id = u32::try_from(self.nodes.len()).expect("block cache node count exceeds u32::MAX");
            self.nodes.push(Some(node));
            Self::push_front_global(&mut self.nodes, &mut self.head, &mut self.tail, new_id);
            let held = self.handles.get_mut(&handle).expect("live handle");
            held.chunks.insert((ifd, chunk), new_id);
            Self::push_front_handle(&mut self.nodes, held, new_id);
        }
        for held in self.handles.values_mut() {
            held.chunks.shrink_to_fit();
        }
        (old_nodes, old_free)
    }

    /// A chunk, marked as the most recently used.
    fn get(&mut self, handle: u64, ifd: usize, chunk: u32) -> Option<Arc<CachedChunk>> {
        let id = *self.handles.get(&handle)?.chunks.get(&(ifd, chunk))?;
        let found = self.node(id).entry.clone();
        self.touch_node(handle, id);
        Some(found)
    }

    /// Look up a batch of chunks for one handle and IFD under a single lock, returning hits
    /// `(index, chunk)` and filling `misses` with uncached chunk indices.
    fn get_many(&mut self, handle: u64, ifd: usize, indices: &[u32], hits: &mut Vec<(u32, Arc<CachedChunk>)>, misses: &mut Vec<u32>) {
        let Some(held) = self.handles.get_mut(&handle) else {
            misses.extend_from_slice(indices);
            return;
        };
        for &idx in indices {
            if let Some(&id) = held.chunks.get(&(ifd, idx)) {
                let found = self.nodes[id as usize].as_ref().expect("live cache node").entry.clone();
                if held.head != id {
                    Self::unlink_handle(&mut self.nodes, held, id);
                    Self::push_front_handle(&mut self.nodes, held, id);
                }
                if self.head != id {
                    Self::unlink_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
                    Self::push_front_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
                }
                hits.push((idx, found));
            } else {
                misses.push(idx);
            }
        }
    }

    /// Drops a chunk, if it is cached, and its reader's table once it is empty.
    fn remove(&mut self, handle: u64, ifd: usize, chunk: u32, evicted: &mut Vec<Arc<CachedChunk>>) {
        let Some(held) = self.handles.get_mut(&handle) else { return };
        let Some(id) = held.chunks.remove(&(ifd, chunk)) else { return };
        Self::unlink_handle(&mut self.nodes, held, id);
        let cost = self.nodes[id as usize].as_ref().expect("live cache node").cost;
        held.bytes -= cost;
        let empty = held.chunks.is_empty();
        if empty {
            self.handles.remove(&handle);
        }
        Self::unlink_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
        self.bytes -= cost;
        let node = self.nodes[id as usize].take().expect("live cache node");
        self.free.push(id);
        evicted.push(node.entry);
    }

    /// Drops the least recently used chunks until the cache holds at most `limit` bytes.
    fn shrink(&mut self, limit: u64, evicted: &mut Vec<Arc<CachedChunk>>) {
        while self.bytes > limit {
            let id = self.tail;
            if id == NONE {
                self.bytes = 0;
                break;
            }
            let (handle, ifd, chunk) = {
                let n = self.node(id);
                (n.handle, n.ifd, n.chunk)
            };
            self.remove(handle, ifd, chunk, evicted);
        }
    }

    /// Stores a chunk within the size held by the cache; nothing when the size is not set yet.
    #[cfg(test)]
    fn insert(&mut self, handle: u64, ifd: usize, chunk: u32, value: CachedChunk) {
        let mut evicted = Vec::new();
        self.insert_within_evicting(handle, ifd, chunk, value, u64::MAX, &mut evicted);
    }

    /// [`Cache::insert`], the reader's chunks then taking at most `most` bytes: its least recently
    /// used ones are dropped first.
    #[cfg(test)]
    fn insert_within(&mut self, handle: u64, ifd: usize, chunk: u32, value: CachedChunk, most: u64) {
        let mut evicted = Vec::new();
        self.insert_within_evicting(handle, ifd, chunk, value, most, &mut evicted);
    }

    fn insert_within_evicting(
        &mut self,
        handle: u64,
        ifd: usize,
        chunk: u32,
        value: impl Into<Arc<CachedChunk>>,
        most: u64,
        evicted: &mut Vec<Arc<CachedChunk>>,
    ) {
        let value = value.into();
        let Some(max) = self.max else { return };
        let cost = value.cost();
        if cost > max.min(most) {
            return;
        }
        self.remove(handle, ifd, chunk, evicted);
        // The reader's own least recently used chunks first, then, if still needed, the cache's.
        while let Some(oldest_id) =
            self.handles.get(&handle).filter(|held| held.bytes + cost > most && held.tail != NONE).map(|held| held.tail)
        {
            let (old_ifd, old_chunk) = {
                let n = self.node(oldest_id);
                (n.ifd, n.chunk)
            };
            self.remove(handle, old_ifd, old_chunk, evicted);
        }
        self.shrink(max - cost, evicted);
        let id = self.alloc_node(Node { handle, ifd, chunk, entry: value, cost, prev: NONE, next: NONE, h_prev: NONE, h_next: NONE });
        self.bytes += cost;
        Self::push_front_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
        let held = self.handles.entry(handle).or_default();
        held.bytes += cost;
        held.chunks.insert((ifd, chunk), id);
        Self::push_front_handle(&mut self.nodes, held, id);
    }

    /// Drops every chunk of a reader.
    #[cfg(test)]
    fn remove_handle(&mut self, handle: u64) {
        let mut evicted = Vec::new();
        self.remove_handle_evicting(handle, &mut evicted);
    }

    fn remove_handle_evicting(&mut self, handle: u64, evicted: &mut Vec<Arc<CachedChunk>>) {
        if let Some(held) = self.handles.remove(&handle) {
            for id in held.chunks.into_values() {
                Self::unlink_global(&mut self.nodes, &mut self.head, &mut self.tail, id);
                let node = self.nodes[id as usize].take().expect("live cache node");
                self.bytes -= node.cost;
                self.free.push(id);
                evicted.push(node.entry);
            }
        }
    }

    /// Drops every chunk.
    #[cfg(test)]
    fn clear(&mut self) {
        let mut evicted = Vec::new();
        let _ = self.clear_evicting(&mut evicted);
    }

    fn clear_evicting(&mut self, evicted: &mut Vec<Arc<CachedChunk>>) -> (Vec<Option<Node>>, Vec<u32>) {
        self.handles.clear();
        let mut nodes = std::mem::take(&mut self.nodes);
        for node in nodes.iter_mut().filter_map(Option::take) {
            evicted.push(node.entry);
        }
        let free = std::mem::take(&mut self.free);
        self.head = NONE;
        self.tail = NONE;
        self.bytes = 0;
        (nodes, free)
    }

    /// The handle of a file version's readers, which one more reader holds now.
    #[cfg(feature = "grib")]
    fn share(&mut self, version: SharedFile) -> u64 {
        let (handle, readers) = self.shared.entry(version).or_insert_with(|| (new_handle(), 0));
        *readers += 1;
        *handle
    }

    /// The chunks readers are decoding, emptied first in a process that did not fill it (a forked
    /// child, which has none of the threads decoding them).
    #[cfg(feature = "grib")]
    fn live_claims(&mut self) -> &mut BTreeMap<(u64, usize, u32), std::thread::ThreadId> {
        #[cfg(unix)]
        if self.decoding_pid != std::process::id() {
            self.decoding_pid = std::process::id();
            self.decoding.clear();
        }
        &mut self.decoding
    }

    /// Gives back a reader's hold on a file version's handle: the last one drops its chunks.
    #[cfg(feature = "grib")]
    fn unshare(&mut self, version: &SharedFile, evicted: &mut Vec<Arc<CachedChunk>>) {
        let Some((handle, readers)) = self.shared.get_mut(version) else { return };
        *readers -= 1;
        if *readers == 0 {
            let handle = *handle;
            self.shared.remove(version);
            self.remove_handle_evicting(handle, evicted);
        }
    }
}

static CACHE: Mutex<Cache> = Mutex::new(Cache::new());

/// [`CACHE`], also after a panic elsewhere poisoned its lock.
fn cache() -> MutexGuard<'static, Cache> {
    crate::par::fork_safe();
    CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Holds the cache's lock across a fork, for [`crate::par`]: the forking thread takes it before the
/// process is copied and lets it go after, so that the child never starts with it held by a thread
/// it does not have.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(cache()));
}

/// A new identity for a reader's chunks (see [`remove_handle`]).
pub(crate) fn new_handle() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The cached chunk `chunk` of image `ifd` of the reader `handle`, marked as the most recently
/// used.
pub(crate) fn get(handle: u64, ifd: usize, chunk: u32) -> Option<Arc<CachedChunk>> {
    let found = cache().get(handle, ifd, chunk);
    #[cfg(test)]
    tests::count_lookup(found.is_some());
    found
}

/// Look up every chunk in `indices` for image `ifd` of reader `handle` under a single lock,
/// pushing `(chunk, cached)` to `hits` and uncached chunk indices to `misses`.
pub(crate) fn get_many(handle: u64, ifd: usize, indices: &[u32], hits: &mut Vec<(u32, Arc<CachedChunk>)>, misses: &mut Vec<u32>) {
    if indices.is_empty() {
        return;
    }
    #[cfg(test)]
    let (before_hits, before_misses) = (hits.len(), misses.len());
    cache().get_many(handle, ifd, indices, hits, misses);
    #[cfg(test)]
    tests::count_lookups(hits.len() - before_hits, misses.len() - before_misses);
}

/// Whether a chunk is decoded already, without changing its recency or lookup statistics.
pub(crate) fn contains(handle: u64, ifd: usize, chunk: u32) -> bool {
    cache().handles.get(&handle).is_some_and(|held| held.chunks.contains_key(&(ifd, chunk)))
}

/// Caches a decoded chunk, evicting the least recently used ones to stay within [`max_bytes`]. A
/// chunk larger than the cache is dropped. The size is read under the same lock that stores the
/// chunk, so no insert follows a completed [`set_max_bytes`] with a stale size.
pub(crate) fn insert(handle: u64, ifd: usize, chunk: u32, samples: DecodingResult, dims: (usize, usize)) {
    // Reads the environment, if it was not yet, outside the lock.
    if max_bytes() == 0 {
        return;
    }
    let mut evicted = Vec::new();
    {
        cache().insert_within_evicting(handle, ifd, chunk, CachedChunk::new(samples, dims), u64::MAX, &mut evicted);
    }
    drop(evicted);
}

/// [`insert`], giving the chunk back too, for its reader to use without looking it up: it may be
/// too large to be kept.
#[cfg(feature = "hdf4")]
pub(crate) fn insert_kept(handle: u64, ifd: usize, chunk: u32, samples: DecodingResult, dims: (usize, usize)) -> Arc<CachedChunk> {
    let value = Arc::new(CachedChunk::new(samples, dims));
    // Reads the environment, if it was not yet, outside the lock.
    if max_bytes() > 0 {
        let mut evicted = Vec::new();
        cache().insert_within_evicting(handle, ifd, chunk, Arc::clone(&value), u64::MAX, &mut evicted);
        drop(evicted);
    }
    value
}

/// Caches a batch of decoded chunks for one handle and IFD under a single lock, dropping any
/// evicted chunks after releasing the lock.
pub(crate) fn insert_many(handle: u64, ifd: usize, entries: &mut Vec<(u32, DecodingResult, (usize, usize))>) {
    if entries.is_empty() {
        return;
    }
    if max_bytes() == 0 {
        entries.clear();
        return;
    }
    let mut evicted = Vec::new();
    {
        let mut guard = cache();
        for (idx, samples, dims) in entries.drain(..) {
            guard.insert_within_evicting(handle, ifd, idx, CachedChunk::new(samples, dims), u64::MAX, &mut evicted);
        }
    }
    drop(evicted);
}

/// [`insert`], the reader's chunks then taking at most `most` bytes of the cache: its least
/// recently used ones are dropped first, and a chunk larger than that is not kept.
pub(crate) fn insert_within(handle: u64, ifd: usize, chunk: u32, samples: DecodingResult, dims: (usize, usize), most: u64) {
    if max_bytes() == 0 {
        return;
    }
    let mut evicted = Vec::new();
    {
        cache().insert_within_evicting(handle, ifd, chunk, CachedChunk::new(samples, dims), most, &mut evicted);
    }
    drop(evicted);
}

/// [`insert_within`] for a Zarr chunk decoded from a file with `stamp` by the array `owner`. The byte
/// buffers of the chunks it evicts that no reader holds any longer are handed to `reuse` (after the
/// lock is released) rather than freed, so that the caller's next chunk fills pages already mapped;
/// evicted chunks of other sample types are dropped, as before.
pub(crate) fn insert_stamped(
    handle: u64,
    ifd: usize,
    chunk: u32,
    samples: DecodingResult,
    (owner, stamp): (u64, u64),
    most: u64,
    mut reuse: impl FnMut(Vec<u8>),
) {
    if max_bytes() == 0 {
        return;
    }
    let len = samples_bytes(&samples);
    let mut evicted = Vec::new();
    {
        let value = CachedChunk { stamp, owner, ..CachedChunk::new(samples, (len, 1)) };
        cache().insert_within_evicting(handle, ifd, chunk, value, most, &mut evicted);
    }
    for c in evicted {
        if let Ok(CachedChunk { samples: DecodingResult::U8(bytes), .. }) = Arc::try_unwrap(c) {
            reuse(bytes);
        }
    }
}

/// Caches the rows from `first_row` on of a decoded image of size `dims`, as [`insert`] caches a
/// chunk.
#[cfg(feature = "grib")]
pub(crate) fn insert_part(handle: u64, ifd: usize, chunk: u32, samples: DecodingResult, dims: (usize, usize), first_row: usize) {
    if max_bytes() == 0 {
        return;
    }
    let mut evicted = Vec::new();
    {
        cache().insert_within_evicting(
            handle,
            ifd,
            chunk,
            CachedChunk { first_row, ..CachedChunk::new(samples, dims) },
            u64::MAX,
            &mut evicted,
        );
    }
    drop(evicted);
}

/// Drops the chunks of a reader that is closed.
pub(crate) fn remove_handle(handle: u64) {
    drop(take_handle(handle));
}

/// Takes the chunks of a reader that is closed out of the cache, for the caller to drop.
pub(crate) fn take_handle(handle: u64) -> Vec<Arc<CachedChunk>> {
    let mut evicted = Vec::new();
    cache().remove_handle_evicting(handle, &mut evicted);
    evicted
}

/// How long a reader waits at most for the chunks another reader is decoding ([`wait_decoded`])
/// before it decodes them itself, as it would have without that reader.
#[cfg(feature = "grib")]
const WAIT_DECODED: std::time::Duration = std::time::Duration::from_secs(30);

/// How often a reader waiting for chunks looks whether a fork waits for it to stop.
#[cfg(feature = "grib")]
const WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Signalled when a reader is done decoding a chunk ([`Decoding`] dropped).
#[cfg(feature = "grib")]
static DECODED: std::sync::Condvar = std::sync::Condvar::new();

/// A chunk a reader of a shared handle decodes, so that the other readers that miss it meanwhile
/// wait for it ([`wait_decoded`]) rather than decode it too. Dropped when its decode ends, whether
/// or not the chunk was cached (an error, a panic, or a read that keeps no rows): the readers
/// waiting then go on, and decode it themselves if the cache does not hold it.
#[cfg(feature = "grib")]
pub(crate) struct Decoding {
    key: (u64, usize, u32),
}

#[cfg(feature = "grib")]
impl Drop for Decoding {
    fn drop(&mut self) {
        let mut cache = cache();
        let me = std::thread::current().id();
        if cache.live_claims().get(&self.key) == Some(&me) {
            cache.live_claims().remove(&self.key);
        }
        drop(cache);
        DECODED.notify_all();
    }
}

/// Claims chunk `chunk` of image `ifd` of the handle `handle`, which the calling reader missed,
/// for the reader to decode: `None` when another reader is decoding it (or the calling thread
/// itself, further up its stack), or when a chunk that `covers` what the reader needs was cached
/// since it was missed. A cached chunk that does not cover it (part of a band another read kept)
/// does not stop the claim. The reader then waits for it ([`wait_decoded`]) and looks it up
/// again, decoding it after all if the cache does not hold what it needs.
#[cfg(feature = "grib")]
pub(crate) fn claim(handle: u64, ifd: usize, chunk: u32, covers: impl FnOnce(&CachedChunk) -> bool) -> Option<Decoding> {
    let key = (handle, ifd, chunk);
    let mut cache = cache();
    if cache.handles.get(&handle).and_then(|held| held.chunks.get(&(ifd, chunk))).is_some_and(|&id| covers(&cache.node(id).entry)) {
        return None;
    }
    match cache.live_claims().entry(key) {
        std::collections::btree_map::Entry::Vacant(v) => {
            v.insert(std::thread::current().id());
            Some(Decoding { key })
        }
        std::collections::btree_map::Entry::Occupied(_) => None,
    }
}

/// Waits until no other thread decodes the chunks `chunk` of the images `ifds` of the handle
/// `handle` ([`claim`]): until [`WAIT_DECODED`] after `started` at most, until a fork begins, and
/// not at all on a thread that must not block ([`crate::par::may_wait_for_others`]). `started` is
/// set when the first wait begins: a read that waits more than once passes the same one, so that
/// it waits [`WAIT_DECODED`] in all. The clock is read only on a thread that may wait, as reading
/// it panics where threads cannot wait (WebAssembly without threads). A reader must not hold a claim
/// of its own as it waits.
#[cfg(feature = "grib")]
pub(crate) fn wait_decoded(handle: u64, ifds: &[usize], chunk: u32, started: &mut Option<std::time::Instant>) {
    if ifds.is_empty() || !crate::par::may_wait_for_others() {
        return;
    }
    let started = *started.get_or_insert_with(std::time::Instant::now);
    let me = std::thread::current().id();
    let mut cache = cache();
    while ifds.iter().any(|&ifd| cache.live_claims().get(&(handle, ifd, chunk)).is_some_and(|t| *t != me)) {
        let Some(left) = WAIT_DECODED.checked_sub(started.elapsed()).filter(|left| !left.is_zero()) else { break };
        if crate::par::fork_pending() {
            break;
        }
        cache = DECODED.wait_timeout(cache, left.min(WAIT_POLL)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
    }
}

/// The bytes a chunk of `bytes` bytes of samples counts for in the cache, its entry included.
#[cfg(feature = "grib")]
pub(crate) fn entry_cost(bytes: u64) -> u64 {
    bytes.saturating_add(ENTRY_OVERHEAD)
}

/// How long a local file must have gone unchanged for its readers to share its chunks
/// ([`Handle::of_file`]): two changes in place within one tick of a file system's timestamps (a
/// clock tick, one or two seconds on some file systems, such as FAT's 2 s) leave the file's size
/// and times, and so its version, as they were.
#[cfg(feature = "grib")]
const SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// What the readers that share a [`Handle`] have in common: a version of a local file, or a remote
/// file as the process-wide cache of remote files keys it, and how they decode it (`variant`).
#[cfg(feature = "grib")]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SharedFile {
    File(FileVersion),
    /// A remote file's [`crate::http::RangeReader::sharing_key`] and length.
    #[cfg(remote)]
    Remote {
        key: String,
        len: u64,
        variant: u64,
    },
}

/// A version of a local file, and how a reader decodes it (`variant`).
#[cfg(feature = "grib")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(not(unix), allow(dead_code))]
struct FileVersion {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    variant: u64,
}

#[cfg(feature = "grib")]
impl FileVersion {
    /// The version of the file whose metadata is `m` (of the file a reader opened), on Unix.
    #[cfg(unix)]
    fn of(m: &std::fs::Metadata, variant: u64) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: m.dev(),
            inode: m.ino(),
            len: m.size(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
            variant,
        })
    }

    /// Unknown elsewhere: the identity of a file is not in its metadata.
    #[cfg(not(unix))]
    fn of(_m: &std::fs::Metadata, _variant: u64) -> Option<Self> {
        None
    }

    /// Whether the file's modification and change times are [`SETTLE`] or more before `now`, so
    /// that any change to it from `now` on shows in its times: a later change in place keeps its
    /// version only within one tick of the change that gave it.
    fn settled(&self, now: std::time::SystemTime) -> bool {
        let ns = |(s, n): (i64, i64)| i128::from(s) * 1_000_000_000 + i128::from(n);
        let now = match now.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        now - ns(self.modified).max(ns(self.changed)) >= SETTLE.as_nanos() as i128
    }
}

/// The identity of an open reader's chunks in the cache, given back when the reader drops it: its
/// chunks are dropped then, unless other open readers share them ([`Handle::of_file`]).
#[cfg(feature = "grib")]
pub(crate) struct Handle {
    id: u64,
    shared: Option<SharedFile>,
}

#[cfg(feature = "grib")]
impl Handle {
    /// A handle of the reader's own.
    pub(crate) fn new() -> Self {
        Self { id: new_handle(), shared: None }
    }

    /// The handle the open readers of a version of a local file share, given the metadata of the
    /// file a reader opened (so that the version is that of the file it reads) and how it decodes
    /// it (`variant`): a version is the file's device, inode, size, and modification and change
    /// times. A file replaced since is another version, and so is a file changed in place whose
    /// size or times show the change (see the module's documentation). A handle of the reader's
    /// own where the identity of a file is not known (other systems than Unix), and for a file
    /// changed less than [`SETTLE`] before the reader is opened: a second change within the same
    /// tick of its timestamps would keep its version, and a reader opened after it would be given
    /// the bands its readers decoded before it. `opened` is captured before reading metadata,
    /// so time spent indexing cannot make a recently changed file eligible for sharing.
    pub(crate) fn of_file(metadata: &std::fs::Metadata, variant: u64, opened: std::time::SystemTime) -> Self {
        Self::of_shared_file(FileVersion::of(metadata, variant).filter(|v| v.settled(opened)).map(SharedFile::File))
    }

    /// The handle the open readers of a remote file share, given the key of the file a reader
    /// opened ([`crate::http::RangeReader::sharing_key`]: `None` keeps the reader's own), its
    /// length and how the reader decodes it (`variant`). The key names the file's URL and the
    /// settings of its requests, as the process-wide cache of remote files does, the file's
    /// validator as the reader's open saw it (its `ETag`, else its `Last-Modified` date), and
    /// changes with [`crate::http::clear_cache`]: a reader whose open received the file as replaced
    /// on its server shares nothing with the readers of the original, and a band of the original's
    /// readers fetched after the replacement fails rather than being shared. An open that takes all
    /// that it reads from the cache of remote files sees the cached version's validator, and shares
    /// with its readers until a band request finds the change. A server that sends neither
    /// validator leaves only the file's length and the cache's generation to tell versions apart.
    #[cfg(remote)]
    pub(crate) fn of_remote(key: Option<String>, len: u64, variant: u64) -> Self {
        Self::of_shared_file(key.map(|key| SharedFile::Remote { key, len, variant }))
    }

    /// The handle the open readers of `version` share, or one of the reader's own without one.
    fn of_shared_file(version: Option<SharedFile>) -> Self {
        match version {
            Some(version) => Self { id: cache().share(version.clone()), shared: Some(version) },
            None => Self::new(),
        }
    }

    /// The handle's chunks are keyed by this.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether other readers share it.
    #[cfg(remote)]
    pub(crate) fn is_shared(&self) -> bool {
        self.shared.is_some()
    }
}

#[cfg(feature = "grib")]
impl Drop for Handle {
    fn drop(&mut self) {
        let mut evicted = Vec::new();
        {
            let mut cache = cache();
            match &self.shared {
                Some(version) => cache.unshare(version, &mut evicted),
                None => cache.remove_handle_evicting(self.id, &mut evicted),
            }
        }
        drop(evicted);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static LOOKUPS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub(super) fn count_lookup(hit: bool) {
        LOOKUPS.with(|c| {
            let (hits, misses) = c.get();
            c.set(if hit { (hits + 1, misses) } else { (hits, misses + 1) });
        });
    }

    pub(super) fn count_lookups(add_hits: usize, add_misses: usize) {
        LOOKUPS.with(|c| {
            let (hits, misses) = c.get();
            c.set((hits + add_hits, misses + add_misses));
        });
    }

    /// The `(hits, misses)` of the lookups the calling thread made since it last asked.
    pub(crate) fn take_lookups() -> (usize, usize) {
        LOOKUPS.with(|c| c.replace((0, 0)))
    }

    /// The guard of the tests that change the cache's size or rely on what it holds: it serializes
    /// them, empties the cache and gives it a size of `size` bytes; the default size is back when
    /// it drops.
    pub(crate) fn cache_test_guard(size: u64) -> CacheTestGuard {
        static SERIAL: Mutex<()> = Mutex::new(());
        let serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        clear();
        set_max_bytes(size);
        take_lookups();
        CacheTestGuard { _serial: serial }
    }

    /// Catches a chunk decoded by two readers that miss it at once, or a reader that waits when it
    /// must not: a chunk is claimed once until its claim drops, a chunk cached since it was missed
    /// is not claimed, a thread waits for a chunk another one claimed until that claim drops, and a
    /// worker of the pool does not wait at all.
    #[cfg(feature = "grib")]
    #[test]
    fn a_chunk_being_decoded_is_claimed_once_and_waited_for() {
        use std::time::{Duration, Instant};
        // In a process of its own: a fork elsewhere in the test process (other tests fork) would
        // end a wait early, which the timings below must not depend on.
        crate::par::alone(60, || {
            let _serial = cache_test_guard(1 << 20);
            let handle = new_handle();
            let decoding = claim(handle, 1, 0, |_| true).expect("nobody decodes it");
            assert!(claim(handle, 1, 0, |_| true).is_none(), "claimed already");
            let started = Instant::now();
            crate::par::install(|| wait_decoded(handle, &[1], 0, &mut None));
            assert!(started.elapsed() < Duration::from_secs(5), "a worker of the pool waited");
            drop(decoding);
            // Each try waits until the claim drops, and not for long after it.
            for _ in 0..3 {
                let decoding = claim(handle, 1, 0, |_| true).expect("nobody decodes it");
                let started = Instant::now();
                std::thread::scope(|s| {
                    let waiter = s.spawn(|| wait_decoded(handle, &[1], 0, &mut None));
                    std::thread::sleep(Duration::from_millis(200));
                    drop(decoding);
                    waiter.join().unwrap();
                });
                let waited = started.elapsed();
                assert!(waited >= Duration::from_millis(200) && waited < Duration::from_secs(5), "{waited:?}");
            }
            // A read that already waited its time in an earlier group does not wait again.
            let decoding = claim(handle, 1, 0, |_| true).expect("nobody decodes it");
            let begun = Instant::now().checked_sub(WAIT_DECODED).expect("a clock past the bound");
            let started = Instant::now();
            wait_decoded(handle, &[1], 0, &mut Some(begun));
            assert!(started.elapsed() < Duration::from_secs(1), "waited again: {:?}", started.elapsed());
            drop(decoding);
            insert(handle, 1, 0, DecodingResult::F64(vec![1.0]), (1, 1));
            assert!(claim(handle, 1, 0, |_| true).is_none(), "cached since it was missed");
            // Part of a band another read kept does not hold what this reader needs: it claims the
            // band, so that the other readers missing the rest of it wait rather than decode it
            // too.
            let partial = claim(handle, 1, 0, |_| false).expect("a cached chunk that does not cover the rows");
            assert!(claim(handle, 1, 0, |_| false).is_none(), "claimed already");
            drop(partial);
            assert!(claim(handle, 2, 0, |_| true).is_some(), "another chunk");
            remove_handle(handle);
            true
        });
    }

    /// See [`cache_test_guard`].
    pub(crate) struct CacheTestGuard {
        _serial: MutexGuard<'static, ()>,
    }

    impl Drop for CacheTestGuard {
        fn drop(&mut self) {
            clear();
            set_max_bytes(DEFAULT_MAX_BYTES);
        }
    }

    /// A chunk of `n` bytes, each `fill`.
    fn chunk(n: usize, fill: u8) -> DecodingResult {
        DecodingResult::U8(vec![fill; n])
    }

    /// What a chunk of `n` bytes costs.
    const fn cost(n: u64) -> u64 {
        n + ENTRY_OVERHEAD
    }

    /// The first sample of a chunk of bytes.
    fn first_byte(c: &CachedChunk) -> u8 {
        let DecodingResult::U8(v) = &c.samples else { panic!("not bytes") };
        v[0]
    }

    /// A private cache of `max` bytes, apart from the process-wide one that other tests use.
    fn private_cache(max: u64) -> Cache {
        let mut c = Cache::new();
        c.set_max(max);
        c
    }

    /// Stores a chunk of `n` bytes, each `fill`, in a private cache.
    fn put(c: &mut Cache, handle: u64, ifd: usize, index: u32, n: usize, fill: u8, dims: (usize, usize)) {
        c.insert(handle, ifd, index, CachedChunk::new(chunk(n, fill), dims));
    }

    #[test]
    fn eviction_drops_the_least_recently_used_chunk_first() {
        let mut c = private_cache(3 * cost(100));
        let h = new_handle();
        for i in 0..3u32 {
            put(&mut c, h, 0, i, 100, i as u8, (10, 10));
        }
        assert_eq!(c.bytes, 3 * cost(100));
        // Chunk 0 is the oldest, until it is used.
        assert!(c.get(h, 0, 0).is_some());
        put(&mut c, h, 0, 3, 100, 3, (10, 10));
        assert!(c.bytes <= 3 * cost(100));
        assert!(c.get(h, 0, 1).is_none(), "chunk 1 was the least recently used");
        assert!(c.get(h, 0, 0).is_some());
        assert!(c.get(h, 0, 2).is_some());
        assert!(c.get(h, 0, 3).is_some());
        assert_eq!(first_byte(&c.get(h, 0, 2).unwrap()), 2);
        assert_eq!(c.get(h, 0, 2).unwrap().dims, (10, 10));
    }

    #[test]
    fn a_reader_held_within_its_share_drops_its_own_oldest_chunks() {
        // A full cache: the reader makes room by dropping its own chunks, not the other reader's.
        let mut c = private_cache(3 * cost(100));
        let (h, other) = (new_handle(), new_handle());
        put(&mut c, other, 0, 0, 100, 9, (1, 1));
        for i in 0..4u32 {
            c.insert_within(h, 0, i, CachedChunk::new(chunk(100, i as u8), (1, 1)), 2 * cost(100));
        }
        // The reader keeps its two most recent chunks; the other reader's older chunk stays.
        assert_eq!(c.handles[&h].bytes, 2 * cost(100));
        assert!(c.get(h, 0, 0).is_none() && c.get(h, 0, 1).is_none());
        assert!(c.get(h, 0, 2).is_some() && c.get(h, 0, 3).is_some());
        assert!(c.get(other, 0, 0).is_some());
        assert_eq!(c.bytes, 3 * cost(100));
        // A chunk larger than the reader's share is not kept.
        c.insert_within(h, 0, 9, CachedChunk::new(chunk(300, 1), (1, 1)), 2 * cost(100));
        assert!(c.get(h, 0, 9).is_none());
        c.remove_handle(h);
        assert_eq!(c.bytes, cost(100));
    }

    #[test]
    fn the_total_never_passes_the_maximum() {
        let mut c = private_cache(1000);
        let h = new_handle();
        for i in 0..200u32 {
            put(&mut c, h, 0, i, 37 + (i as usize % 5) * 20, 0, (1, 1));
            assert!(c.bytes <= 1000);
        }
        assert!(c.bytes > 0);
    }

    #[test]
    fn a_chunk_larger_than_the_maximum_is_not_stored() {
        let mut c = private_cache(cost(100));
        let h = new_handle();
        put(&mut c, h, 0, 0, 100, 1, (1, 1));
        put(&mut c, h, 0, 1, 101, 2, (1, 1));
        assert!(c.get(h, 0, 1).is_none());
        assert!(c.get(h, 0, 0).is_some(), "an oversized chunk evicts nothing");
    }

    #[test]
    fn a_maximum_of_zero_empties_and_disables_the_cache() {
        let _serial = cache_test_guard(10_000);
        let h = new_handle();
        insert(h, 0, 0, chunk(100, 1), (1, 1));
        assert!(cache().bytes > 0);
        set_max_bytes(0);
        assert_eq!(cache().bytes, 0);
        assert_eq!(max_bytes(), 0);
        insert(h, 0, 0, chunk(0, 1), (1, 1));
        assert_eq!(cache().bytes, 0);
        assert!(get(h, 0, 0).is_none());
    }

    #[test]
    fn lowering_the_maximum_evicts_down_to_it() {
        let mut c = private_cache(100 * cost(100));
        let h = new_handle();
        for i in 0..100u32 {
            put(&mut c, h, 0, i, 100, 0, (1, 1));
        }
        let before = c.handles[&h].chunks.capacity();
        c.set_max(2 * cost(100));
        assert_eq!(c.bytes, 2 * cost(100));
        // The most recent two are kept.
        assert!(c.get(h, 0, 99).is_some() && c.get(h, 0, 98).is_some());
        assert!(c.handles[&h].chunks.capacity() < before, "the reader's table gave memory back");
    }

    #[test]
    fn removing_a_handle_removes_only_its_chunks() {
        let mut c = private_cache(10_000);
        let (a, b) = (new_handle(), new_handle());
        put(&mut c, a, 0, 0, 100, 1, (1, 1));
        put(&mut c, a, 1, 0, 100, 1, (1, 1));
        put(&mut c, b, 0, 0, 100, 2, (1, 1));
        c.remove_handle(a);
        assert!(c.get(a, 0, 0).is_none() && c.get(a, 1, 0).is_none());
        assert_eq!(first_byte(&c.get(b, 0, 0).unwrap()), 2);
        assert_eq!(c.bytes, cost(100));
    }

    #[test]
    fn clearing_drops_every_chunk() {
        let mut c = private_cache(10_000);
        let h = new_handle();
        put(&mut c, h, 0, 0, 100, 1, (1, 1));
        c.clear();
        assert_eq!(c.bytes, 0);
        assert!(c.get(h, 0, 0).is_none());
    }

    #[test]
    fn inserting_a_chunk_again_replaces_it_without_double_counting() {
        let mut c = private_cache(10_000);
        let h = new_handle();
        put(&mut c, h, 0, 0, 100, 1, (1, 1));
        put(&mut c, h, 0, 0, 50, 2, (1, 1));
        assert_eq!(c.bytes, cost(50));
        assert_eq!(first_byte(&c.get(h, 0, 0).unwrap()), 2);
    }

    /// Catches the chunks of a file's readers kept apart, dropped while another reader of the file
    /// is open, or kept once none is: the open readers of one version of a file share a handle
    /// until the last is dropped; the file decoded otherwise, or changed to another size, is
    /// another version. A reader's own handle takes its chunks with it when it is dropped. (The
    /// versions are shared here as they would be once settled; see the next test.)
    #[cfg(all(unix, feature = "grib"))]
    #[test]
    fn the_readers_of_a_file_version_share_its_chunks_until_the_last_is_dropped() {
        let _serial = cache_test_guard(10_000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"one").unwrap();
        let version = |variant| FileVersion::of(&std::fs::File::open(&path).unwrap().metadata().unwrap(), variant).map(SharedFile::File);
        let (a, b) = (Handle::of_shared_file(version(0)), Handle::of_shared_file(version(0)));
        assert_eq!(a.id(), b.id());
        assert_ne!(Handle::of_shared_file(version(1)).id(), a.id());
        insert(a.id(), 0, 0, chunk(100, 1), (1, 1));
        drop(a);
        assert!(contains(b.id(), 0, 0), "a reader is left");
        let id = b.id();
        drop(b);
        assert!(!contains(id, 0, 0), "no reader is left");
        let c = Handle::of_shared_file(version(0));
        std::fs::write(&path, b"other").unwrap();
        assert_ne!(Handle::of_shared_file(version(0)).id(), c.id());
        let own = Handle::new();
        insert(own.id(), 0, 0, chunk(100, 1), (1, 1));
        let id = own.id();
        drop(own);
        assert!(!contains(id, 0, 0), "a reader's own handle");
    }

    /// Catches a file changed in place within one tick of its timestamps giving a reader opened
    /// after the change the bands decoded before it: the readers of a file changed less than
    /// `SETTLE` (2 s) before they are opened keep their own handles, and a version is settled
    /// only once both its modification and change times are that far back, so a file whose
    /// modification time is set an hour back, which changes it now, is not.
    #[cfg(all(unix, feature = "grib"))]
    #[test]
    fn a_file_changed_less_than_two_seconds_ago_keeps_its_readers_apart() {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let _serial = cache_test_guard(10_000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"one").unwrap();
        let metadata = || std::fs::metadata(&path).unwrap();
        let m = metadata();
        let now = UNIX_EPOCH + Duration::new(m.ctime() as u64, m.ctime_nsec() as u32);
        let (a, b) = (Handle::of_file(&m, 0, now), Handle::of_file(&m, 0, now));
        assert_ne!(a.id(), b.id(), "written just now");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        let m = metadata();
        let changed = UNIX_EPOCH + Duration::new(m.ctime() as u64, m.ctime_nsec() as u32);
        let version = FileVersion::of(&m, 0).unwrap();
        assert!(!version.settled(changed + SETTLE - Duration::from_nanos(1)), "modified an hour back, changed now");
        assert!(version.settled(changed + SETTLE));
        let (a, b) = (Handle::of_file(&m, 0, changed + SETTLE), Handle::of_file(&m, 0, changed + SETTLE));
        assert_eq!(a.id(), b.id(), "settled exactly at the boundary");
        assert_ne!(Handle::of_file(&m, 0, changed + SETTLE - Duration::from_nanos(1)).id(), a.id());
    }

    #[test]
    fn a_thread_scope_does_not_set_the_cache_size() {
        let without = default_max_bytes();
        let scope = ["TERRIO_CACHEMAX", "GDAL_CACHEMAX"].into_iter().map(|k| (k.to_string(), Some("1".to_string()))).collect();
        crate::config::push_scope(scope);
        let with = default_max_bytes();
        crate::config::pop_scope();
        assert_eq!(with, without);
        assert_eq!(default_max_bytes(), without);
    }

    #[test]
    fn terrio_cachemax_reads_bytes_and_suffixes() {
        assert_eq!(parse_byte_size("1000"), Some(1000));
        assert_eq!(parse_byte_size("512K"), Some(512 << 10));
        assert_eq!(parse_byte_size("64M"), Some(64 << 20));
        assert_eq!(parse_byte_size("2g"), Some(2 << 30));
        assert_eq!(parse_byte_size("2GB"), Some(2 << 30));
        assert_eq!(parse_byte_size("0"), Some(0));
        assert_eq!(parse_byte_size("lots"), None);
        assert_eq!(parse_byte_size("5%"), None);
    }

    #[test]
    fn gdal_cachemax_reads_small_numbers_as_megabytes() {
        assert_eq!(parse_gdal_cachemax("512"), Some(512 << 20));
        assert_eq!(parse_gdal_cachemax("99999"), Some(99_999 << 20));
        assert_eq!(parse_gdal_cachemax("100000"), Some(100_000));
        assert_eq!(parse_gdal_cachemax("200000000"), Some(200_000_000));
        assert_eq!(parse_gdal_cachemax("512MB"), Some(512 << 20));
        assert_eq!(parse_gdal_cachemax("1G"), Some(1 << 30));
        assert_eq!(parse_gdal_cachemax("5%"), None);
        assert_eq!(parse_gdal_cachemax("x"), None);
    }

    /// A kept Zarr chunk that evicts others hands their byte buffers back for reuse, except one a
    /// reader still holds, which is left to it.
    #[test]
    fn a_kept_zarr_chunk_hands_back_the_buffers_it_evicts() {
        let _serial = cache_test_guard(cost(3000));
        let handle = new_handle();
        let kept = |i: u32, n: usize, reused: &mut Vec<(usize, usize)>| {
            insert_stamped(handle, 0, i, chunk(n, i as u8), (handle, 0), u64::MAX, |b| reused.push((b.len(), b.capacity())));
        };
        let mut reused = Vec::new();
        kept(0, 1000, &mut reused);
        kept(1, 1000, &mut reused);
        assert!(reused.is_empty(), "nothing evicted yet: {reused:?}");
        // Chunk 0, the least recently used, goes: its buffer comes back whole.
        kept(2, 1500, &mut reused);
        assert_eq!(reused, [(1000, 1000)]);
        // Chunk 1 goes next (chunk 2 used after it), but a reader still holds it: it is not handed
        // back.
        let held = get(handle, 0, 1).expect("chunk 1 is kept");
        assert!(get(handle, 0, 2).is_some());
        reused.clear();
        kept(3, 1000, &mut reused);
        assert!(reused.is_empty(), "a held chunk was handed back: {reused:?}");
        assert!(matches!(&held.samples, DecodingResult::U8(b) if b.len() == 1000 && b[0] == 1));
        assert!(get(handle, 0, 1).is_none() && get(handle, 0, 2).is_some() && get(handle, 0, 3).is_some());
        remove_handle(handle);
    }

    fn assert_lru_integrity(c: &Cache) {
        // Walk the global list forward and backward and verify identical reverse order.
        let mut fwd = Vec::new();
        let mut cur = c.head;
        let mut prev = NONE;
        while cur != NONE {
            let n = c.node(cur);
            assert_eq!(n.prev, prev);
            fwd.push(cur);
            prev = cur;
            cur = n.next;
            assert!(fwd.len() <= c.nodes.len(), "cycle in global LRU list");
        }
        assert_eq!(prev, c.tail);
        let mut bwd = Vec::new();
        let mut cur = c.tail;
        let mut next = NONE;
        while cur != NONE {
            let n = c.node(cur);
            assert_eq!(n.next, next);
            bwd.push(cur);
            next = cur;
            cur = n.prev;
            assert!(bwd.len() <= c.nodes.len(), "cycle in global reverse LRU list");
        }
        assert_eq!(next, c.head);
        bwd.reverse();
        assert_eq!(fwd, bwd);

        // Walk each handle's per-handle list forward and backward.
        let mut handle_total = 0usize;
        for (&handle, held) in &c.handles {
            let mut h_fwd = Vec::new();
            let mut cur = held.head;
            let mut prev = NONE;
            while cur != NONE {
                let n = c.node(cur);
                assert_eq!(n.handle, handle);
                assert_eq!(n.h_prev, prev);
                h_fwd.push(cur);
                prev = cur;
                cur = n.h_next;
                assert!(h_fwd.len() <= held.chunks.len(), "cycle in handle LRU list");
            }
            assert_eq!(prev, held.tail);
            assert_eq!(h_fwd.len(), held.chunks.len());
            let mut h_bwd = Vec::new();
            let mut cur = held.tail;
            let mut next = NONE;
            while cur != NONE {
                let n = c.node(cur);
                assert_eq!(n.h_next, next);
                h_bwd.push(cur);
                next = cur;
                cur = n.h_prev;
                assert!(h_bwd.len() <= held.chunks.len(), "cycle in handle reverse LRU list");
            }
            assert_eq!(next, held.head);
            h_bwd.reverse();
            assert_eq!(h_fwd, h_bwd);
            handle_total += held.chunks.len();
        }
        assert_eq!(fwd.len(), handle_total);
    }

    #[test]
    fn batched_lookups_and_inserts_preserve_lru_and_counts() {
        // Use a private Cache so concurrent TIFF tests touching the global cache cannot evict
        // entries between assertions.
        let mut private = Cache::new();
        private.set_max(3 * cost(100));
        let h = 1u64;
        let mut evicted = Vec::new();
        for (idx, fill) in [(0u32, 10u8), (1, 11), (2, 12)] {
            private.insert_within_evicting(h, 0, idx, CachedChunk::new(chunk(100, fill), (10, 10)), u64::MAX, &mut evicted);
        }
        assert!(evicted.is_empty());
        assert_lru_integrity(&private);

        // Touch chunk 0 via get_many alongside an uncached chunk 9.
        let mut hits = Vec::new();
        let mut misses = Vec::new();
        private.get_many(h, 0, &[0, 9], &mut hits, &mut misses);
        assert_lru_integrity(&private);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, 0);
        assert_eq!(first_byte(&hits[0].1), 10);
        assert_eq!(misses, vec![9]);

        // Inserting chunk 3 evicts chunk 1 (the least recently used), keeping 0, 2, 3.
        private.insert_within_evicting(h, 0, 3, CachedChunk::new(chunk(100, 13), (10, 10)), u64::MAX, &mut evicted);
        assert_eq!(evicted.len(), 1);
        assert_lru_integrity(&private);
        hits.clear();
        misses.clear();
        private.get_many(h, 0, &[0, 1, 2, 3], &mut hits, &mut misses);
        assert_lru_integrity(&private);
        assert_eq!(misses, vec![1]);
        assert_eq!(hits.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![0, 2, 3]);

        // Clearing releases the slab and free-list allocations rather than retaining capacity.
        let (released_nodes, released_free) = private.clear_evicting(&mut evicted);
        assert_eq!(private.nodes.capacity(), 0);
        assert_eq!(private.free.capacity(), 0);
        assert_eq!(private.bytes, 0);
        assert_lru_integrity(&private);
        drop((released_nodes, released_free));

        // Lowering the limit after caching many chunks compacts the slab and preserves order.
        private.set_max(128 * cost(100));
        for i in 0..100u32 {
            private.insert_within_evicting(h, 0, i, CachedChunk::new(chunk(100, (i & 0xff) as u8), (10, 10)), u64::MAX, &mut evicted);
        }
        assert!(private.nodes.capacity() >= 100);
        let (old_nodes, old_free) = private.set_max_evicting(2 * cost(100), &mut evicted);
        assert!(private.nodes.capacity() <= 8, "expected compacted slab, got capacity {}", private.nodes.capacity());
        assert_eq!(private.free.capacity(), 0);
        assert_lru_integrity(&private);
        hits.clear();
        misses.clear();
        private.get_many(h, 0, &[98, 99, 0], &mut hits, &mut misses);
        assert_eq!(hits.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![98, 99]);
        assert_eq!(misses, vec![0]);
        assert_lru_integrity(&private);
        drop((old_nodes, old_free));
    }

    #[test]
    fn concurrent_batched_cache_access_preserves_values_and_bound() {
        let limit = 32 * cost(256);
        let _serial = cache_test_guard(limit);
        std::thread::scope(|scope| {
            for t in 0..4u8 {
                scope.spawn(move || {
                    let h = new_handle();
                    for round in 0..4u32 {
                        let indices: Vec<u32> = (0..16u32).map(|i| round * 16 + i).collect();
                        let mut hits = Vec::new();
                        let mut misses = Vec::new();
                        get_many(h, 0, &indices, &mut hits, &mut misses);
                        let mut to_insert: Vec<_> =
                            misses.iter().map(|&idx| (idx, chunk(256, t.wrapping_add(idx as u8)), (16, 16))).collect();
                        insert_many(h, 0, &mut to_insert);
                        hits.clear();
                        misses.clear();
                        get_many(h, 0, &indices, &mut hits, &mut misses);
                        for (idx, cached) in &hits {
                            assert_eq!(first_byte(cached), t.wrapping_add(*idx as u8));
                        }
                    }
                    remove_handle(h);
                });
            }
        });
        assert!(cache().bytes <= limit);
    }
}
